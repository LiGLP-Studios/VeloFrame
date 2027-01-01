//! Aufnahme von `record-start` bis `record-stop`, beliebig lang.
//!
//! Sie kodiert nichts selbst: Ein eigener Thread holt alle 0,5 s die neuen Pakete aus dem Clip-Puffer
//! (Bild und Ton) und hängt sie an eine wachsende MP4-Datei an (`veloframe_core::growing`). Clips und
//! Screenshots gehen währenddessen weiter, und der Aufnahme-Thread merkt davon nichts.

use crate::audio::AudioReader;
use crate::record::Shared;
use std::fs::File;
use std::io::{self, BufWriter};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use veloframe_core::audio::{AudioPlan, aac_lc_config};
use veloframe_core::clip::{EncoderPlan, RecordRequest, RecordingResult, RecordingStatus};
use veloframe_core::growing::{AudioFormat, GrowingMp4, PART, publish};
use veloframe_core::mp4::PacketInfo;
use veloframe_core::replay::Packets;
use veloframe_core::screenshot::create_unique_file;
use veloframe_core::{Desktop, Error, Result};

/// So oft werden neue Pakete geholt. Der Puffer hält mindestens 5 s, es bleibt viel Reserve.
const PULL: Duration = Duration::from_millis(500);

/// Ab wie vielen Sekunden der erste Sicherungspunkt kommt; danach alle 30 s, bei langen Aufnahmen alle
/// 10 % der Länge, höchstens aber alle 2 Minuten: Mehr geht bei einem Absturz nie verloren.
const FIRST_CHECKPOINT: f64 = 5.0;

fn next_checkpoint(seconds: f64) -> f64 {
    (seconds * 1.1).clamp(seconds + 30.0, seconds + 120.0)
}

pub struct Recording {
    /// Schließt der Kanal, endet die Aufnahme.
    stop: mpsc::Sender<()>,
    status: Arc<Mutex<RecordingStatus>>,
    thread: JoinHandle<Result<RecordingResult>>,
}

/// Gelesene Pakete, unabhängig vom Puffer.
type Batch = (Vec<PacketInfo>, Vec<Vec<u8>>);

fn read(packets: &Packets) -> io::Result<Batch> {
    let mut data = Vec::with_capacity(packets.infos.len());
    for i in 0..packets.infos.len() {
        let mut buf = Vec::new();
        packets.packet(i, &mut buf)?;
        data.push(buf);
    }
    Ok((packets.infos.clone(), data))
}

struct Writer {
    file: GrowingMp4<BufWriter<File>>,
    shared: Arc<Mutex<Shared>>,
    audio: Option<(AudioReader, AudioPlan)>,
    /// Nächste Paketnummer: Bild, dann je Tonspur.
    next: Vec<u64>,
    /// Zeit des ersten angezeigten Bildes; Ton davor gehört nicht dazu.
    start: Option<i64>,
    video_end: i64,
    /// Ende des Tons je Spur. `None`: noch keiner da.
    audio_end: Vec<Option<i64>>,
    checkpoint_at: f64,
}

impl Writer {
    fn pull_video(&mut self) -> io::Result<()> {
        let since = {
            let guard = self.shared.lock().unwrap();
            let Some(buffer) = guard.buffer.as_ref() else { return Ok(()) };
            buffer.since(self.next[0])?
        };
        let (infos, data) = read(&since.packets)?;
        let written = self.shared.lock().unwrap().buffer.as_ref().map_or(0, |b| b.written());
        if !since.packets.still_valid(written) {
            return Ok(()); // beim Lesen überschrieben (Rechner stand still): nächste Runde ab dem ältesten Keyframe
        }
        self.next[0] = since.next;
        if self.start.is_none() {
            self.start = infos.iter().map(|i| i.pts).min();
        }
        self.video_end = infos.iter().map(|i| i.pts + i.duration).max().unwrap_or(0).max(self.video_end);
        self.file.append(0, &infos, |i, buf| {
            buf.extend_from_slice(&data[i]);
            Ok(())
        })
    }

    fn pull_audio(&mut self) -> io::Result<()> {
        let (Some((audio, _)), Some(start)) = (&self.audio, self.start) else { return Ok(()) };
        for (track, since) in audio.since(&self.next[1..])?.into_iter().enumerate() {
            self.next[track + 1] = since.next;
            let (mut infos, mut data) = read(&since.packets)?;
            let skip = infos.partition_point(|i| i.pts < start);
            infos.drain(..skip);
            data.drain(..skip);
            // Eine Tonspur muss lückenlos sein (sonst verschiebt sich alles danach): Fehlt etwas, endet sie dort.
            let end = &mut self.audio_end[track];
            let whole = infos.iter().take_while(|i| {
                let fits = end.is_none_or(|end| (i.pts - end).abs() <= i.duration / 2);
                if fits {
                    *end = Some(i.pts + i.duration);
                }
                fits
            });
            let count = whole.count();
            self.file.append(track + 1, &infos[..count], |i, buf| {
                buf.extend_from_slice(&data[i]);
                Ok(())
            })?;
        }
        Ok(())
    }

    fn step(&mut self) -> io::Result<()> {
        self.pull_video()?;
        self.pull_audio()?;
        let seconds = self.file.seconds();
        if seconds >= self.checkpoint_at {
            self.file.checkpoint()?;
            self.checkpoint_at = next_checkpoint(seconds);
        }
        Ok(())
    }

    /// Letzte Pakete holen (der Ton läuft dem Bild etwas nach, siehe `Recorder::save`) und abschließen.
    fn finish(&mut self) -> io::Result<()> {
        self.pull_video()?;
        if let Some((audio, _)) = &self.audio {
            let deadline = Instant::now() + Duration::from_millis(250);
            while audio.end_time().is_some_and(|end| end < self.video_end) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        self.pull_audio()?;
        self.file.checkpoint().map(|_| ())
    }
}

fn run(mut writer: Writer, plan: EncoderPlan, part: PathBuf, stop: mpsc::Receiver<()>, status: Arc<Mutex<RecordingStatus>>) -> Result<RecordingResult> {
    let mut error = None;
    loop {
        let stopping = !matches!(stop.recv_timeout(PULL), Err(RecvTimeoutError::Timeout));
        if error.is_none() {
            let step = if stopping { writer.finish() } else { writer.step() };
            let mut status = status.lock().unwrap();
            status.seconds = writer.file.seconds();
            status.bytes = writer.file.bytes();
            if let Err(e) = step {
                error = Some(e.to_string());
                status.error = error.clone();
            }
        }
        if stopping {
            break;
        }
    }
    let saved = writer.file.saved().cloned();
    let kinds = writer.audio.as_ref().map(|(_, plan)| plan.tracks.clone()).unwrap_or_default();
    drop(writer);
    let Some(info) = saved else {
        let _ = std::fs::remove_file(&part);
        return Err(Error::Save(format!("Aufnahme konnte nicht gespeichert werden: {}", error.unwrap_or_else(|| "kein Bild aufgenommen".into()))));
    };
    if error.is_some() {
        // Alles nach dem letzten Sicherungspunkt ist unvollständig: abschneiden (gibt auch Platz frei).
        let _ = File::options().write(true).open(&part).and_then(|f| f.set_len(info.bytes));
    }
    let path = publish(&part).map_err(|e| Error::Save(format!("Aufnahme liegt noch als {} vor: {e}", part.display())))?;
    Ok(RecordingResult {
        path: path.to_string_lossy().into_owned(),
        bytes: info.bytes,
        duration_seconds: info.duration_seconds,
        frames: info.frames,
        codec: plan.codec,
        width: plan.width,
        height: plan.height,
        audio_tracks: kinds.into_iter().take(info.audio_tracks).collect(),
        audio_seconds: info.audio_seconds,
        error,
    })
}

impl Recording {
    /// Beginnt am letzten Keyframe vor jetzt, also bis zu einem GOP (2 s) früher: Es fehlt nichts.
    pub(crate) fn start(request: &RecordRequest, plan: &EncoderPlan, shared: &Arc<Mutex<Shared>>, audio: Option<(AudioReader, AudioPlan)>, desktop: &impl Desktop) -> Result<Self> {
        if !request.folder.is_absolute() {
            return Err(Error::InvalidRequest("Der Speicherort muss ein vollständiger Pfad sein.".into()));
        }
        let (first, sets) = {
            let guard = shared.lock().unwrap();
            let buffer = guard.buffer.as_ref().ok_or_else(|| Error::InvalidRequest("Der Clip-Puffer läuft nicht.".into()))?;
            (buffer.last_key().ok_or_else(|| Error::Capture("Der Clip-Puffer hat noch kein Bild.".into()))?, buffer.parameter_sets().clone())
        };
        let formats: Vec<AudioFormat> = audio
            .iter()
            .flat_map(|(_, a)| {
                a.tracks.iter().map(|kind| AudioFormat {
                    name: kind.label(),
                    sample_rate: a.sample_rate,
                    channels: a.channels,
                    bitrate: a.bitrate,
                    config: aac_lc_config(a.sample_rate, a.channels).to_vec(),
                    priming: crate::aac::PRIMING,
                })
            })
            .collect();
        let tracks = formats.len();
        let (part, file) = create_unique_file(&request.folder, "Recording", &desktop.timestamp(), PART)?;
        let file = GrowingMp4::new(BufWriter::with_capacity(1 << 20, file), plan.codec, plan.width, plan.height, sets, formats).map_err(|e| {
            let _ = std::fs::remove_file(&part);
            Error::Save(format!("Aufnahme konnte nicht angelegt werden: {e}"))
        })?;
        let status = Arc::new(Mutex::new(RecordingStatus { path: part.to_string_lossy().into_owned(), ..Default::default() }));
        let mut next = vec![0; tracks + 1];
        next[0] = first;
        let writer = Writer { file, shared: shared.clone(), audio, next, start: None, video_end: 0, audio_end: vec![None; tracks], checkpoint_at: FIRST_CHECKPOINT };
        let (stop, stopped) = mpsc::channel();
        let thread = {
            let (plan, status) = (plan.clone(), status.clone());
            std::thread::Builder::new()
                .name("veloframe-aufnahme".into())
                .spawn(move || run(writer, plan, part, stopped, status))
                .map_err(|e| Error::Save(format!("Aufnahme-Thread: {e}")))?
        };
        Ok(Self { stop, status, thread })
    }

    pub fn status(&self) -> RecordingStatus {
        self.status.lock().unwrap().clone()
    }

    pub fn finish(self) -> Result<RecordingResult> {
        drop(self.stop);
        self.thread.join().map_err(|_| Error::Save("Aufnahme-Thread ist abgestürzt.".into()))?
    }
}

/// Rettet unterbrochene Aufnahmen in `folder` (siehe `growing::recover`).
pub fn recover(folder: &Path) -> Vec<String> {
    veloframe_core::growing::recover(folder).iter().map(|p| p.to_string_lossy().into_owned()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_crash_never_costs_more_than_two_minutes() {
        assert_eq!(next_checkpoint(5.0), 35.0);
        assert_eq!(next_checkpoint(600.0), 660.0);
        for hour in 1..=12 {
            let seconds = hour as f64 * 3600.0;
            assert_eq!(next_checkpoint(seconds), seconds + 120.0);
        }
    }
}

//! Wachsende MP4-Datei für Aufnahmen beliebiger Länge.
//!
//! Anders als bei einem Clip (`mp4::write_mp4`) steht am Anfang nicht fest, was in die Datei kommt.
//! Die Pakete werden deshalb laufend angehängt, das Inhaltsverzeichnis (`moov`) folgt am Ende. So
//! ist auch eine lange Aufnahme beim Stoppen sofort fertig, und im Arbeitsspeicher liegt nur das
//! Verzeichnis (rund 50 Bytes pro Bild, 10 MB pro Stunde bei 60 fps).
//!
//! **Absturzsicher:** Zwischendurch wird immer wieder ein vollständiges Verzeichnis angehängt und das
//! vorige danach in eine leere Box (`free`) umbenannt. Endet das Programm plötzlich, ist
//! die Datei bis zum letzten Sicherungspunkt abspielbar. Die Abstände wachsen mit der Aufnahme mit
//! (10 %), die alten Verzeichnisse kosten zusammen deshalb nur etwa das Zehnfache eines einzelnen.
//!
//! Aufbau: `ftyp`, `mdat` (Daten), `free` (altes Verzeichnis), `mdat`, …, `moov`. Die letzte `mdat`-Box
//! hat bis zum Sicherungspunkt die Größe 0 („bis zum Dateiende“), die Datei ist also jederzeit gültig.

use crate::clip::VideoCodec;
use crate::mp4::{self, AudioTrack, Mp4Info, PacketInfo, ParameterSets, TICKS_PER_SECOND, Timing, TrackLayout, VideoTrack};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// Endung einer Datei, in die gerade aufgenommen wird.
pub const PART: &str = "mp4.part";

/// Feste Angaben zu einer Tonspur.
pub struct AudioFormat {
    pub name: &'static str,
    pub sample_rate: u32,
    pub channels: u16,
    pub bitrate: u32,
    pub config: Vec<u8>,
    pub priming: u32,
}

#[derive(Default)]
struct Track {
    infos: Vec<PacketInfo>,
    sizes: Vec<u32>,
    chunks: Vec<(usize, usize)>,
    offsets: Vec<u64>,
}

pub struct GrowingMp4<W: Write + Seek> {
    out: W,
    codec: VideoCodec,
    width: u32,
    height: u32,
    sets: ParameterSets,
    formats: Vec<AudioFormat>,
    /// Zuerst das Video, dann die Tonspuren.
    tracks: Vec<Track>,
    /// Ende der Datei.
    at: u64,
    /// Anfang der offenen `mdat`-Box.
    mdat: Option<u64>,
    /// Anfang des letzten Verzeichnisses.
    moov: Option<u64>,
    /// Länge und Ende der Datei beim letzten Sicherungspunkt.
    saved: Option<Mp4Info>,
}

impl<W: Write + Seek> GrowingMp4<W> {
    pub fn new(mut out: W, codec: VideoCodec, width: u32, height: u32, sets: ParameterSets, formats: Vec<AudioFormat>) -> io::Result<Self> {
        if !sets.is_complete(codec) {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "Parametersätze des Videos fehlen."));
        }
        let head = mp4::ftyp(codec);
        out.write_all(&head)?;
        let tracks = (0..=formats.len()).map(|_| Track::default()).collect();
        Ok(Self { out, codec, width, height, sets, formats, tracks, at: head.len() as u64, mdat: None, moov: None, saved: None })
    }

    pub fn bytes(&self) -> u64 {
        self.at
    }

    pub fn seconds(&self) -> f64 {
        match (self.tracks[0].infos.first(), self.tracks[0].infos.last()) {
            (Some(a), Some(b)) => (b.dts + b.duration - a.dts) as f64 / TICKS_PER_SECOND as f64,
            _ => 0.0,
        }
    }

    /// Hängt einen Block an eine Spur an: 0 ist das Video (Annex-B), ab 1 die Tonspuren. Sinnvoll sind
    /// Blöcke von rund 0,5 s, abwechselnd je Spur.
    pub fn append(&mut self, track: usize, infos: &[PacketInfo], mut packet: impl FnMut(usize, &mut Vec<u8>) -> io::Result<()>) -> io::Result<()> {
        if infos.is_empty() {
            return Ok(());
        }
        // Erst alles lesen, dann schreiben: Schlägt das Lesen fehl, bleibt die Datei unverändert.
        let (mut data, mut sizes, mut buf) = (Vec::new(), Vec::with_capacity(infos.len()), Vec::new());
        for i in 0..infos.len() {
            buf.clear();
            packet(i, &mut buf)?;
            let before = data.len();
            if track == 0 {
                mp4::convert_packet(self.codec, &buf, Some(&mut data));
            } else {
                data.extend_from_slice(&buf);
            }
            sizes.push((data.len() - before) as u32);
        }
        if self.mdat.is_none() {
            self.mdat = Some(self.at);
            let mut head = [0u8; 16]; // Größe 0: bis zum Dateiende
            head[4..8].copy_from_slice(b"mdat");
            self.out.write_all(&head)?;
            self.at += 16;
        }
        self.out.write_all(&data)?;
        let t = &mut self.tracks[track];
        t.chunks.push((t.infos.len(), infos.len()));
        t.offsets.push(self.at);
        t.infos.extend_from_slice(infos);
        t.sizes.extend_from_slice(&sizes);
        self.at += data.len() as u64;
        Ok(())
    }

    fn patch(&mut self, position: u64, data: &[u8]) -> io::Result<()> {
        self.out.seek(SeekFrom::Start(position))?;
        self.out.write_all(data)?;
        self.out.seek(SeekFrom::Start(self.at))?;
        Ok(())
    }

    /// Macht die Datei bis hierher vollständig. Danach darf es weitergehen.
    pub fn checkpoint(&mut self) -> io::Result<Mp4Info> {
        let Some(mdat) = self.mdat else {
            return self.saved.clone().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Die Aufnahme ist noch leer."));
        };
        if self.tracks[0].infos.is_empty() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "Die Aufnahme ist noch leer."));
        }
        let (moov, mut info) = self.index();
        // `mdat` abschließen, neues Verzeichnis anhängen, erst danach das alte ungültig machen.
        let size = self.at - mdat;
        let mut head = [0u8; 16];
        head[..4].copy_from_slice(&1u32.to_be_bytes());
        head[4..8].copy_from_slice(b"mdat");
        head[8..].copy_from_slice(&size.to_be_bytes());
        self.patch(mdat, &head)?;
        let position = self.at;
        self.out.write_all(&moov)?;
        self.at += moov.len() as u64;
        self.mdat = None;
        self.out.flush()?;
        if let Some(old) = self.moov.replace(position) {
            self.patch(old + 4, b"free")?;
            self.out.flush()?;
        }
        info.bytes = self.at;
        self.saved = Some(info.clone());
        Ok(info)
    }

    /// Stand beim letzten Sicherungspunkt.
    pub fn saved(&self) -> Option<&Mp4Info> {
        self.saved.as_ref()
    }

    fn index(&self) -> (Vec<u8>, Mp4Info) {
        let video = VideoTrack {
            codec: self.codec,
            width: self.width,
            height: self.height,
            sets: &self.sets,
            infos: &self.tracks[0].infos,
            lead: None,
            skip: 0,
        };
        let audio: Vec<AudioTrack> = self
            .formats
            .iter()
            .zip(&self.tracks[1..])
            .map(|(f, t)| AudioTrack { name: f.name, sample_rate: f.sample_rate, channels: f.channels, bitrate: f.bitrate, config: &f.config, priming: f.priming, infos: &t.infos })
            .collect();
        let timing = Timing::new(video.infos, 0);
        let layout = |t: &Track| TrackLayout { sizes: t.sizes.clone(), times: Vec::new(), chunks: t.chunks.clone() };
        let mut layouts = vec![layout(&self.tracks[0])];
        let mut offsets = vec![self.tracks[0].offsets.clone()];
        let mut placed = Vec::new();
        for (i, (track, data)) in audio.iter().zip(&self.tracks[1..]).enumerate() {
            if let Some(place) = mp4::place_audio(track, &data.sizes, timing.video_start, timing.video_length) {
                layouts.push(layout(data));
                offsets.push(data.offsets.clone());
                placed.push((i, place));
            }
        }
        let info = Mp4Info {
            bytes: 0,
            frames: video.infos.len() as u64,
            duration_seconds: timing.seconds,
            audio_tracks: placed.len(),
            audio_seconds: placed.first().map_or(0.0, |(_, p)| mp4::audio_seconds(p)),
        };
        (mp4::moov(&video, &audio, &timing, &layouts, &placed, &offsets), info)
    }
}

/// `Aufnahme.mp4.part` → `Aufnahme.mp4`, ohne eine vorhandene Datei zu überschreiben.
pub fn publish(part: &Path) -> io::Result<PathBuf> {
    let name = part.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let stem = name.strip_suffix(&format!(".{PART}")).unwrap_or(&name);
    for n in 0..1000 {
        let target = part.with_file_name(if n == 0 { format!("{stem}.mp4") } else { format!("{stem} ({n}).mp4") });
        if !target.exists() {
            std::fs::rename(part, &target)?;
            return Ok(target);
        }
    }
    Err(io::Error::new(io::ErrorKind::AlreadyExists, "Kein freier Dateiname gefunden."))
}

/// Ob die Datei ein Inhaltsverzeichnis hat, also abspielbar ist.
fn has_index(file: &mut File) -> io::Result<bool> {
    let length = file.metadata()?.len();
    let mut at = 0;
    while at + 16 <= length {
        let mut head = [0u8; 16];
        file.seek(SeekFrom::Start(at))?;
        file.read_exact(&mut head)?;
        let size = match u32::from_be_bytes(head[..4].try_into().unwrap()) {
            0 => return Ok(false), // letzte Box, bis zum Dateiende
            1 => u64::from_be_bytes(head[8..].try_into().unwrap()),
            size => size as u64,
        };
        if &head[4..8] == b"moov" {
            return Ok(at + size <= length);
        }
        if size < 8 {
            return Ok(false);
        }
        at += size;
    }
    Ok(false)
}

/// Öffnet die Datei nur, wenn sie sonst niemand offen hat.
fn open_unused(path: &Path) -> io::Result<File> {
    let mut options = File::options();
    options.read(true);
    #[cfg(windows)]
    std::os::windows::fs::OpenOptionsExt::share_mode(&mut options, 0);
    options.open(path)
}

/// Rettet Aufnahmen, die ein Absturz unterbrochen hat: Was abspielbar ist, bekommt seinen endgültigen
/// Namen; Reste ohne einen Sicherungspunkt (nur die ersten Sekunden) bleiben unangetastet liegen.
/// Dateien, in die gerade geschrieben wird (andere laufende Engine), bleiben ebenso.
pub fn recover(folder: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(folder) else { return Vec::new() };
    entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("Recording ") && n.to_string_lossy().ends_with(&format!(".{PART}"))))
        .filter(|p| open_unused(p).and_then(|mut f| has_index(&mut f)).unwrap_or(false))
        .filter_map(|p| publish(&p).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    const FRAME: i64 = TICKS_PER_SECOND / 30;

    fn video(i: i64) -> Vec<u8> {
        let mut p = Vec::new();
        if i % 30 == 0 {
            p.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x64, 0, 0x28, 0, 0, 0, 1, 0x68, 0xEE]);
        }
        p.extend_from_slice(&[0, 0, 0, 1, if i % 30 == 0 { 0x65 } else { 0x41 }, i as u8, 9]);
        p
    }

    fn sets() -> ParameterSets {
        ParameterSets::from_packet(VideoCodec::H264, &video(0))
    }

    fn format() -> AudioFormat {
        AudioFormat { name: "Ton", sample_rate: 48_000, channels: 2, bitrate: 128_000, config: crate::audio::aac_lc_config(48_000, 2).to_vec(), priming: 1024 }
    }

    fn second(file: &mut GrowingMp4<impl Write + Seek>, s: i64) {
        let infos: Vec<PacketInfo> = (s * 30..s * 30 + 30).map(|i| PacketInfo { pts: i * FRAME, dts: i * FRAME, duration: FRAME, key: i % 30 == 0 }).collect();
        file.append(0, &infos, |i, buf| {
            buf.extend(video(s * 30 + i as i64));
            Ok(())
        })
        .unwrap();
        let d = crate::audio::ticks_of(1024);
        let infos: Vec<PacketInfo> = (s * 47..s * 47 + 47).map(|i| PacketInfo { pts: i * d, dts: i * d, duration: d, key: true }).collect();
        file.append(1, &infos, |i, buf| {
            buf.extend([0xA0, i as u8]);
            Ok(())
        })
        .unwrap();
    }

    fn boxes(data: &[u8]) -> Vec<(String, usize, usize)> {
        let (mut out, mut at) = (Vec::new(), 0);
        while at < data.len() {
            let size = match u32::from_be_bytes(data[at..at + 4].try_into().unwrap()) {
                0 => data.len() - at,
                1 => u64::from_be_bytes(data[at + 8..at + 16].try_into().unwrap()) as usize,
                n => n as usize,
            };
            out.push((String::from_utf8_lossy(&data[at + 4..at + 8]).into_owned(), at, size));
            at += size;
        }
        assert_eq!(at, data.len());
        out
    }

    fn names(data: &[u8]) -> Vec<String> {
        boxes(data).into_iter().map(|b| b.0).collect()
    }

    #[test]
    fn every_moment_leaves_a_valid_file() {
        let mut file = GrowingMp4::new(Cursor::new(Vec::new()), VideoCodec::H264, 1280, 720, sets(), vec![format()]).unwrap();
        assert!(file.checkpoint().is_err(), "leer");
        second(&mut file, 0);
        assert_eq!(names(file.out.get_ref()), ["ftyp", "mdat"]);
        let info = file.checkpoint().unwrap();
        assert_eq!((info.frames, info.audio_tracks, info.duration_seconds.round()), (30, 1, 1.0));
        assert_eq!(info.bytes as usize, file.out.get_ref().len());
        second(&mut file, 1);
        assert_eq!(names(file.out.get_ref()), ["ftyp", "mdat", "moov", "mdat"], "abspielbar, während geschrieben wird");
        second(&mut file, 2);
        let info = file.checkpoint().unwrap();
        assert_eq!(names(file.out.get_ref()), ["ftyp", "mdat", "free", "mdat", "moov"]);
        assert_eq!((info.frames, info.duration_seconds.round()), (90, 3.0));
        assert!((info.audio_seconds - 3.0).abs() < 0.05, "{}", info.audio_seconds);
        // Ohne neue Daten ändert sich nichts.
        assert_eq!(file.checkpoint().unwrap(), info);
    }

    #[test]
    fn the_index_points_at_the_packets() {
        let mut file = GrowingMp4::new(Cursor::new(Vec::new()), VideoCodec::H264, 1280, 720, sets(), vec![]).unwrap();
        for s in 0..2 {
            let infos: Vec<PacketInfo> = (s * 30..s * 30 + 30).map(|i| PacketInfo { pts: i * FRAME, dts: i * FRAME, duration: FRAME, key: i % 30 == 0 }).collect();
            file.append(0, &infos, |i, buf| {
                buf.extend(video(s * 30 + i as i64));
                Ok(())
            })
            .unwrap();
            file.checkpoint().unwrap();
        }
        let data = file.out.get_ref();
        for (chunk, first) in file.tracks[0].offsets.iter().zip([0u8, 30]) {
            // 4 Byte Länge, dann das Bild ohne Parametersätze.
            assert_eq!(&data[*chunk as usize..*chunk as usize + 7], &[0, 0, 0, 3, 0x65, first, 9]);
        }
        let at = data.windows(4).rposition(|w| w == b"co64").unwrap() + 4 + 4;
        assert_eq!(&data[at..at + 4], &[0, 0, 0, 2]);
        assert_eq!(u64::from_be_bytes(data[at + 12..at + 20].try_into().unwrap()), file.tracks[0].offsets[1]);
    }

    #[test]
    fn recovers_only_playable_leftovers() {
        let folder = std::env::temp_dir().join(format!("veloframe-recover-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let write = |name: &str, save: bool| {
            let mut file = GrowingMp4::new(File::create(folder.join(name)).unwrap(), VideoCodec::H264, 1280, 720, sets(), vec![format()]).unwrap();
            second(&mut file, 0);
            if save {
                file.checkpoint().unwrap();
                second(&mut file, 1); // danach „Absturz“
            }
        };
        write("Recording a.mp4.part", true);
        write("Recording b.mp4.part", false);
        write("Anderes.mp4.part", true);
        write("Recording c.mp4.part", true);
        let _in_use = File::options().append(true).open(folder.join("Recording c.mp4.part")).unwrap();
        std::fs::write(folder.join("Recording a.mp4"), "schon da").unwrap();
        assert_eq!(recover(&folder), vec![folder.join("Recording a (1).mp4")]);
        assert!(folder.join("Recording b.mp4.part").exists() && folder.join("Anderes.mp4.part").exists());
        assert_eq!(std::fs::read(folder.join("Recording a.mp4")).unwrap(), b"schon da");
        #[cfg(windows)]
        assert!(folder.join("Recording c.mp4.part").exists(), "wird noch geschrieben");
        drop(_in_use);
        std::fs::remove_dir_all(&folder).unwrap();
    }
}

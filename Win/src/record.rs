//! Clip-Puffer: ein eigener Thread nimmt laufend auf, kodiert in Hardware und hält die letzten
//! Sekunden im Replay-Puffer. Speichern schreibt daraus eine MP4-Datei, ohne neu zu kodieren.
//!
//! Pro Bild (bei 60 fps alle 16,7 ms):
//! 1. neuestes Bild per Desktop Duplication holen (nur wenn sich etwas geändert hat, GPU → GPU)
//! 2. fertige Pakete des Encoders in den Puffer legen
//! 3. freies Bild aus dem Encoder-Pool nehmen, auf der GPU nach NV12 umrechnen und in die
//!    Warteschlange stellen (bis zu 4 Bilder); der Encoder holt sie ab, sobald er bereit ist
//!
//! Die CPU fasst dabei kein einziges Pixel an. Der Mauszeiger kommt im selben Schritt als zweiter
//! Eingang des Video-Prozessors dazu (abschaltbar, auch während der Aufnahme). Screenshots desselben
//! Bildschirms während der Aufnahme kommen aus diesem Bild (`RecorderTap`, ohne Zeiger: Screenshots
//! zeichnen ihn nach eigener Einstellung), ohne zweite Aufnahme.
//!
//! Ton läuft in einem eigenen Thread (`audio.rs`) auf derselben Uhr: Beide zählen ab demselben
//! QPC-Ursprung. Beim Speichern kommen die Tonpakete dazu, die genau die Zeit des Videos abdecken.

use crate::audio::{AudioRecorder, Clock, qpc_now, qpc_to_ticks};
use crate::duplication::FrameTap;
use crate::encode::{HardwareEncoder, hardware_available};
use crate::recording::Recording;
use crate::smartstart;
use crate::video::{Converter, Gpu, ScreenGrabber, adapter_by_luid, find_output};
use std::collections::VecDeque;
use std::io::{BufWriter, Write};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use veloframe_core::audio::{AudioSetRequest, AudioStatus, aac_lc_config, clip_range};
use veloframe_core::clip::{self, BufferRequest, BufferStatus, ClipResult, ClipStart, CursorSetRequest, EncoderPlan, RecordRequest, RecordingResult, RecordingStatus, SaveClipRequest, Storage, VideoCodec};
use veloframe_core::growing::{PART, publish};
use veloframe_core::mp4::{AudioTrack, Packet, PacketInfo, TICKS_PER_SECOND, VideoTrack, write_mp4};
use veloframe_core::replay::{FileStore, RamStore, ReplayBuffer, Store};
use veloframe_core::screenshot::create_unique_file;
use veloframe_core::frame::{BgraView, Rotation, bgra_to_rgb};
use veloframe_core::{Desktop, Error, Rect, Result, RgbImage};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, ID3D11Device,
    ID3D11DeviceContext, ID3D11Texture2D,
};

/// Bitte um einen Ausschnitt des aktuellen Bildes (Desktop-Koordinaten).
struct FrameRequest {
    region: Rect,
    image: RgbImage,
    reply: mpsc::Sender<Result<RgbImage>>,
}

/// Screenshots aus dem laufenden Clip-Puffer.
pub struct RecorderTap {
    screen: Rect,
    requests: mpsc::Sender<FrameRequest>,
    /// Der Aufnahme-Thread ist zu Ende (er nimmt keine Wünsche mehr an).
    ended: AtomicBool,
}

impl FrameTap for RecorderTap {
    fn screen(&self) -> Rect {
        self.screen
    }

    fn grab(&self, region: Rect, out: &mut RgbImage) -> Result<()> {
        let (reply, answer) = mpsc::channel();
        let image = std::mem::take(out);
        let gone = || {
            self.ended.store(true, Ordering::Relaxed);
            Error::Capture("Der Clip-Puffer läuft nicht mehr.".into())
        };
        self.requests.send(FrameRequest { region, image, reply }).map_err(|_| gone())?;
        *out = answer.recv_timeout(Duration::from_secs(2)).map_err(|e| match e {
            mpsc::RecvTimeoutError::Disconnected => gone(),
            mpsc::RecvTimeoutError::Timeout => Error::Capture("Der Clip-Puffer hat kein Bild geliefert.".into()),
        })??;
        Ok(())
    }

    fn ended(&self) -> bool {
        self.ended.load(Ordering::Relaxed)
    }
}

pub(crate) struct Shared {
    pub(crate) buffer: Option<ReplayBuffer>,
    status: BufferStatus,
    /// Wann `status.error` zuletzt gesetzt wurde.
    error_at: Option<Instant>,
    /// Das Grafikgerät ist verloren: Die Aufnahme ist zu Ende, der Puffer bleibt speicherbar.
    device_lost: bool,
}

/// So lange bleiben GPU-Gerät und Encoder für den bildgenauen Clip-Anfang nach einem Clip bereit.
/// Warm kosten sie gemessen rund 70 MB Arbeitsspeicher (zweites Gerät, zweiter Encoder, Decoder):
/// kurz halten, damit mehrere Clips hintereinander schnell sind, dann freigeben.
const SMART_START_KEEP: Duration = Duration::from_secs(30);

/// So lange darf das Neu-Kodieren des Clip-Anfangs das Speichern aufhalten. Normal reichen 0,3–0,8 s;
/// belegt ein Spiel GPU und CPU, waren es bis zu 5,7 s. Dann beginnt der Clip lieber am Keyframe
/// davor (höchstens einen GOP früher, es fehlt nichts) und ist sofort da.
const SMART_START_BUDGET: Duration = Duration::from_millis(1000);

/// So lange bleibt ein Fehler im Status stehen, nachdem er zuletzt auftrat. Kurze Störungen (UAC,
/// Vollbildwechsel) sieht die Anwendung so noch, ein behobener Fehler verschwindet danach wieder.
pub(crate) const ERROR_HOLD: Duration = Duration::from_secs(5);

impl Shared {
    /// Fehler der Aufnahme-Schleife seit der letzten Meldung (oder keiner): neuen setzen, einen alten
    /// nach `ERROR_HOLD` ohne Wiederholung löschen.
    fn report_error(&mut self, error: Option<String>, now: Instant) {
        match error {
            Some(error) => {
                self.status.error = Some(error);
                self.error_at = Some(now);
            }
            None if self.error_at.is_some_and(|at| now.duration_since(at) >= ERROR_HOLD) => {
                self.status.error = None;
                self.error_at = None;
            }
            None => {}
        }
    }
}

/// Was ein Clip enthält, festgehalten in dem Moment, in dem er verlangt wurde (`Recorder::snapshot`).
pub struct ClipSnapshot {
    request: SaveClipRequest,
    seconds: u32,
    packets: veloframe_core::replay::Snapshot,
    requested_at: Instant,
}

pub struct Recorder {
    stop: Arc<AtomicBool>,
    shared: Arc<Mutex<Shared>>,
    thread: Option<JoinHandle<()>>,
    plan: EncoderPlan,
    screen: Rect,
    /// Grafikkarte der Aufnahme (dort wird auch der bildgenaue Anfang neu kodiert).
    luid: u64,
    frames: mpsc::Sender<FrameRequest>,
    /// GPU und Encoder für den bildgenauen Anfang, nach dem ersten Clip bereitgehalten, mit der Zeit
    /// der letzten Benutzung (siehe `release_idle`).
    /// Gesperrt, solange ein Clip-Anfang kodiert wird.
    smart_start: Arc<Mutex<Option<(smartstart::SmartStart, Instant)>>>,
    /// Mauszeiger ins Video zeichnen (gilt ab dem nächsten Bild).
    cursor: Arc<AtomicBool>,
    audio: Option<AudioRecorder>,
    /// Warum der Ton nicht läuft, obwohl er geplant war (das Video läuft trotzdem).
    audio_error: Option<String>,
    /// Laufende Aufnahme (`record-start`).
    recording: Mutex<Option<Recording>>,
}

/// Alles, was der Aufnahme-Thread besitzt (D3D und Media Foundation bleiben auf diesem Thread).
struct Pipeline {
    gpu: Gpu,
    grabber: ScreenGrabber,
    converter: Converter,
    encoder: HardwareEncoder,
}

fn setup(request: &BufferRequest) -> Result<(Pipeline, EncoderPlan, ReplayBuffer, Rect)> {
    let (adapter, output, rect) = find_output(request.screen)?;
    // Vorab prüfen, ob HEVC geht: entscheidet im Performance-Modus über den Codec.
    let luid = crate::encode::luid_u64(unsafe { adapter.GetDesc() }.map_err(|e| Error::Capture(format!("Grafikkarte: {e}")))?.AdapterLuid);
    let wants_hevc = request.codec == Some(VideoCodec::Hevc) || (request.codec.is_none() && request.mode == clip::ClipMode::Performance);
    let hevc = wants_hevc && hardware_available(VideoCodec::Hevc, luid);
    let mut request = request.clone();
    request.screen = rect; // aufgenommen wird immer der ganze Bildschirm
    let plan = clip::plan(&request, hevc)?;

    let gpu = Gpu::new(&adapter)?;
    let grabber = ScreenGrabber::new(output, rect, &gpu)?;
    let encoder = HardwareEncoder::create(&gpu.device, gpu.luid, &plan)?;
    let converter = Converter::new(&gpu, (grabber.width, grabber.height), grabber.rotation, (plan.width, plan.height), plan.fps)?;
    let store: Box<dyn Store> = match plan.storage {
        Storage::File => Box::new(
            FileStore::create(&std::env::temp_dir(), plan.buffer_capacity())
                .map_err(|e| Error::Capture(format!("Puffer-Datei konnte nicht angelegt werden: {e}")))?,
        ),
        Storage::Ram => Box::new(RamStore::new(plan.buffer_capacity())),
    };
    let buffer = ReplayBuffer::new(plan.codec, plan.seconds, store);
    Ok((Pipeline { gpu, grabber, converter, encoder }, plan, buffer, rect))
}

/// Wo `region` (Desktop-Koordinaten relativ zum Bildschirm) in einem gedrehten Bild liegt.
fn image_box(region: Rect, screen: (usize, usize), rotation: Rotation) -> Rect {
    let corners = [(region.x, region.y), (region.right() - 1, region.bottom() - 1)]
        .map(|(x, y)| rotation.image_position(x as usize, y as usize, screen.0, screen.1));
    let (x0, x1) = (corners[0].0.min(corners[1].0), corners[0].0.max(corners[1].0));
    let (y0, y1) = (corners[0].1.min(corners[1].1), corners[0].1.max(corners[1].1));
    Rect::new(x0 as i32, y0 as i32, (x1 - x0 + 1) as i32, (y1 - y0 + 1) as i32)
}

/// So viel liest ein Screenshot höchstens auf einmal von der GPU (Bytes). Die lesbare Textur dafür
/// liegt im Arbeitsspeicher, und der Grafiktreiber behält ihn nach dem Freigeben: Ein ganzer
/// Bildschirm auf einmal ließ 8 MB (1080p) dauerhaft liegen, gemessen auf der RTX 3050.
const STRIP_BYTES: usize = 1 << 20;

/// Kopiert `region` (relativ zum Bildschirm, `screen` groß wie der Desktop ihn zeigt) aus dem
/// aktuellen GPU-Bild und liest es als RGB, aufrecht gedreht. Nur dieser Ausschnitt wandert zur CPU,
/// in Streifen von höchstens `STRIP_BYTES` (gedrehte Bildschirme: am Stück, ihre Zeilen laufen quer).
pub(crate) fn read_region(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    latest: &ID3D11Texture2D,
    region: Rect,
    screen: (usize, usize),
    rotation: Rotation,
    out: &mut RgbImage,
) -> Result<()> {
    let failed = |e: windows::core::Error| {
        let message = format!("Bild lesen: {e}");
        if crate::duplication::device_gone(e.code()) { Error::CaptureLost(message) } else { Error::Capture(message) }
    };
    let source = image_box(region, screen, rotation);
    let (width, height) = (region.width as usize, region.height as usize);
    let strips = rotation == Rotation::Identity;
    let rows = if strips { (STRIP_BYTES / (width.max(1) * 4)).clamp(1, height.max(1)) } else { source.height as usize };
    unsafe {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        latest.GetDesc(&mut desc);
        if source.right() as u32 > desc.Width || source.bottom() as u32 > desc.Height {
            return Err(Error::CaptureLost("Das Bild passt nicht zur Größe des Bildschirms.".into()));
        }
        desc.Width = source.width as u32;
        desc.Height = rows as u32;
        desc.Usage = D3D11_USAGE_STAGING;
        desc.BindFlags = 0;
        desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        desc.MiscFlags = 0;
        let mut staging = None;
        device.CreateTexture2D(&desc, None, Some(&mut staging)).map_err(failed)?;
        let staging = staging.unwrap();
        if strips {
            out.reset(width, height);
        }
        let mut done = 0;
        while done < source.height as usize {
            let count = rows.min(source.height as usize - done);
            let top = source.y as u32 + done as u32;
            let area = D3D11_BOX { left: source.x as u32, top, front: 0, right: source.right() as u32, bottom: top + count as u32, back: 1 };
            context.CopySubresourceRegion(&staging, 0, 0, 0, 0, latest, 0, Some(&area));
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)).map_err(failed)?;
            let pitch = mapped.RowPitch as usize;
            // SAFETY: Map liefert mindestens pitch × (Zeilen − 1) + Breite × 4 lesbare Bytes bis Unmap.
            let pixels = std::slice::from_raw_parts(mapped.pData as *const u8, pitch * (count - 1) + source.width as usize * 4);
            if strips {
                let target = out.data[done * width * 3..(done + count) * width * 3].chunks_exact_mut(width * 3);
                for (row, target) in target.enumerate() {
                    bgra_to_rgb(&pixels[row * pitch..row * pitch + width * 4], target);
                }
            } else {
                BgraView { pixels, pitch, width, height, rotation }.crop_to_rgb(Rect::new(0, 0, region.width, region.height), out);
            }
            context.Unmap(&staging, 0);
            done += count;
        }
    }
    Ok(())
}

/// Meldet den Takt-Thread beim Multimedia-Klassendienst (MMCSS) als Aufnahme an: Windows weckt ihn
/// pünktlich, auch wenn die CPU ausgelastet ist. Er braucht selbst kaum Rechenzeit (unter 1 %).
struct MmcssCapture(Option<windows::Win32::Foundation::HANDLE>);

impl MmcssCapture {
    fn join() -> Self {
        let mut index = 0u32;
        let handle = unsafe { windows::Win32::System::Threading::AvSetMmThreadCharacteristicsW(windows::core::w!("Capture"), &mut index) }.ok();
        Self(handle)
    }
}

impl Drop for MmcssCapture {
    fn drop(&mut self) {
        if let Some(handle) = self.0 {
            let _ = unsafe { windows::Win32::System::Threading::AvRevertMmThreadCharacteristics(handle) };
        }
    }
}

/// Erhöht die Timer-Auflösung von Windows auf 1 ms, solange aufgenommen wird (genauer Bildtakt).
struct TimerResolution;

impl TimerResolution {
    fn begin() -> Self {
        unsafe { windows::Win32::Media::timeBeginPeriod(1) };
        Self
    }
}

impl Drop for TimerResolution {
    fn drop(&mut self) {
        unsafe { windows::Win32::Media::timeEndPeriod(1) };
    }
}

fn pts(frame: u64, fps: u32) -> i64 {
    (frame as i128 * TICKS_PER_SECOND as i128 / fps as i128) as i64
}

/// Legt fertige Pakete des Encoders in den Puffer.
fn drain(encoder: &mut HardwareEncoder, shared: &Mutex<Shared>) -> Result<()> {
    let mut guard = shared.lock().unwrap();
    let shared = &mut *guard;
    let Some(buffer) = shared.buffer.as_mut() else { return Ok(()) };
    encoder.poll(|data, info, header| {
        if let Some(sets) = header {
            buffer.set_parameter_sets(sets.clone());
        }
        if let Err(e) = buffer.push(data, info) {
            shared.status.error = Some(match e.kind() {
                std::io::ErrorKind::StorageFull => "Auf dem Laufwerk des Clip-Puffers ist kein Platz mehr. Sobald wieder Platz ist, geht es von selbst weiter.".into(),
                _ => format!("Puffer: {e}"),
            });
            shared.error_at = Some(Instant::now());
        }
    })
}

/// So viele umgerechnete Bilder dürfen auf den Encoder warten. Fängt kurze Verzögerungen (GPU belegt,
/// Encoder-Thread kurz ausgebremst) ab, ohne dass ein Bild verloren geht.
const MAX_PENDING: usize = 4;

/// Gibt wartende Bilder an den Encoder, solange er welche annimmt.
fn feed(encoder: &mut HardwareEncoder, pending: &mut VecDeque<(windows::Win32::Media::MediaFoundation::IMFSample, i64, i64)>, encoded: &mut u64) -> Result<()> {
    while encoder.wants_input() {
        let Some((sample, time, duration)) = pending.pop_front() else { break };
        encoder.submit(&sample, time, duration)?;
        *encoded += 1;
    }
    Ok(())
}

/// Längste Dauer je Schritt des Aufnahme-Threads seit `since` (nur zum Messen, `VELOFRAME_TRACE`).
struct Slowest {
    since: Instant,
    /// Wie viel zu spät der Thread nach dem Warten dran war.
    wake: Duration,
    serve: Duration,
    grab: Duration,
    convert: Duration,
    submit: Duration,
    drain: Duration,
    /// Schritte, die länger als eine Bilddauer brauchten.
    over: u32,
}

impl Default for Slowest {
    fn default() -> Self {
        let zero = Duration::ZERO;
        Self { since: Instant::now(), wake: zero, serve: zero, grab: zero, convert: zero, submit: zero, drain: zero, over: 0 }
    }
}

#[allow(clippy::too_many_arguments)]
fn run(
    mut p: Pipeline,
    plan: EncoderPlan,
    screen: Rect,
    frames: mpsc::Receiver<FrameRequest>,
    stop: Arc<AtomicBool>,
    cursor: Arc<AtomicBool>,
    shared: Arc<Mutex<Shared>>,
    origin: i64,
    lag: Arc<AtomicI64>,
    raised: Vec<u32>,
) {
    let _timer = TimerResolution::begin();
    let _mmcss = MmcssCapture::join();
    let period = Duration::from_secs_f64(1.0 / plan.fps as f64);
    let start = Instant::now();
    // Bildzeiten auf der gemeinsamen Uhr mit dem Ton (Instant misst unter Windows ebenfalls mit QPC).
    let offset = qpc_now() - origin;
    let mut frame: u64 = 0;
    let mut encoded = 0u64;
    let (mut busy, mut pool_full, mut late) = (0u64, 0u64, 0u64);
    let mut last_status = Instant::now();
    // Regler für den Encoder-Aufwand: alle 2 s die Verlustquote prüfen.
    let mut effort = plan.quality_vs_speed;
    let mut effort_changes = 0u32;
    let (mut window_start, mut window_encoded, mut window_busy) = (Instant::now(), 0u64, 0u64);
    let mut calm_windows = 0u32;
    let mut error: Option<String> = None;
    let mut pending = VecDeque::with_capacity(MAX_PENDING + 1);
    let mut lag_samples = 0u32;
    let trace = crate::trace();
    let mut slow = Slowest::default();

    while !stop.load(Ordering::Relaxed) {
        // Bis zum nächsten Bildzeitpunkt in kleinen Schritten den Encoder bedienen: Pakete abholen,
        // wartende Bilder nachreichen, sobald er bereit ist.
        let deadline = start + period * frame as u32;
        loop {
            let t = Instant::now();
            if let Err(e) = drain(&mut p.encoder, &shared).and_then(|()| feed(&mut p.encoder, &mut pending, &mut encoded)) {
                error = Some(e.to_string());
            }
            slow.serve = slow.serve.max(t.elapsed());
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            std::thread::sleep((deadline - now).min(Duration::from_millis(2)));
        }
        let now = Instant::now();
        slow.wake = slow.wake.max(now - deadline);
        if now - deadline > period * 2 {
            let behind = ((now - start).as_secs_f64() * plan.fps as f64) as u64;
            if encoded > 0 {
                late += behind.saturating_sub(frame);
            }
            frame = behind;
        }

        let step_start = Instant::now();
        let step = (|| -> Result<()> {
            let t = Instant::now();
            // Aufnahme verloren (UAC, gesperrter Bildschirm): Der Fehler wird gemeldet, das letzte Bild
            // läuft weiter. Sonst fehlten dem Clip alle Bilder dieser Zeit.
            let lost = p.grabber.grab().map_err(|e| error = Some(e.to_string())).is_err();
            slow.grab = slow.grab.max(t.elapsed());
            if p.grabber.fresh {
                // Wie alt das Bild beim Abholen ist (sein Zeitstempel minus Anzeigezeit). Gleitend
                // gemittelt über etwa 2 s bei 60 fps: Der Ton liegt um so viel später, damit beide
                // zusammenpassen, und verschiebt sich dabei nie sprunghaft (höchstens ~2 ms/s, was
                // die Drift-Korrektur unhörbar nachführt).
                let age = origin + offset + pts(frame, plan.fps) - qpc_to_ticks(p.grabber.last_present);
                if (0..4 * TICKS_PER_SECOND / plan.fps as i64).contains(&age) {
                    // Die ersten 32 Bilder rasten schnell ein, danach nur noch langsam nachführen.
                    let current = lag.load(Ordering::Relaxed);
                    let weight = if lag_samples < 32 { 8 } else { 128 };
                    lag.store(current + (age - current) / weight, Ordering::Relaxed);
                    lag_samples += 1;
                }
            }
            // Auflösung oder Drehung hat sich geändert (Desktop Duplication neu geöffnet): Umrechnung
            // neu einrichten. Das Video behält seine Größe, der neue Inhalt wird hineinskaliert.
            if p.grabber.latest.is_some() && ((p.grabber.width, p.grabber.height) != p.converter.input_size || p.grabber.rotation != p.converter.rotation) {
                p.converter = Converter::new(&p.gpu, (p.grabber.width, p.grabber.height), p.grabber.rotation, (plan.width, plan.height), plan.fps)?;
            }
            // Screenshot-Wünsche bedienen, bevor das Bild weiterläuft. Ist die Aufnahme verloren, warten
            // sie auf ein aktuelles Bild, statt das alte zu bekommen.
            let desktop = p.grabber.rotation.image_size(p.grabber.width as usize, p.grabber.height as usize);
            if !lost {
                while let Ok(request) = frames.try_recv() {
                    let FrameRequest { region, mut image, reply } = request;
                    let answer = match (&p.grabber.latest, region.intersect(&screen)) {
                        (Some(_), Some(_)) if desktop != (screen.width as usize, screen.height as usize) => {
                            Err(Error::CaptureLost("Der Bildschirm hat seine Größe geändert.".into()))
                        }
                        (Some(latest), Some(part)) => {
                            read_region(&p.gpu.device, &p.gpu.context, latest, part.relative_to(&screen), desktop, p.grabber.rotation, &mut image).map(|()| image)
                        }
                        (None, _) => Err(Error::Capture("Der Clip-Puffer hat noch kein Bild.".into())),
                        (_, None) => Err(Error::NoScreen("Der Bereich liegt nicht auf dem aufgenommenen Bildschirm.".into())),
                    };
                    let _ = reply.send(answer);
                }
            }
            let Some(latest) = p.grabber.latest.clone() else { return Ok(()) };
            // Pünktlich umrechnen und einreihen; abgeholt wird, sobald der Encoder bereit ist.
            let t = Instant::now();
            match p.encoder.free_frame()? {
                Some((sample, texture, slice)) => {
                    let pointer = cursor.load(Ordering::Relaxed).then_some(&p.grabber.pointer);
                    p.converter.convert(&latest, &texture, slice, pointer)?;
                    let time = pts(frame, plan.fps);
                    pending.push_back((sample, offset + time, pts(frame + 1, plan.fps) - time));
                    if pending.len() > MAX_PENDING {
                        // Der Encoder kommt dauerhaft nicht hinterher: ältestes wartendes Bild verwerfen.
                        pending.pop_front();
                        // Solange er noch hochfährt, ist nichts verloren: der Puffer beginnt nur später.
                        if encoded > 0 {
                            busy += 1;
                        }
                    }
                }
                None => {
                    if encoded > 0 {
                        pool_full += 1;
                    }
                }
            }
            slow.convert = slow.convert.max(t.elapsed());
            let t = Instant::now();
            feed(&mut p.encoder, &mut pending, &mut encoded)?;
            slow.submit = slow.submit.max(t.elapsed());
            let t = Instant::now();
            let drained = drain(&mut p.encoder, &shared);
            slow.drain = slow.drain.max(t.elapsed());
            drained
        })();
        if let Err(e) = step {
            error = Some(e.to_string());
        }
        #[cfg(test)]
        if p.gpu.lost().is_some() {
            error = Some("Test".into());
        }
        // Grafiktreiber abgestürzt oder aktualisiert: Gerät, Encoder und Texturen sind endgültig tot.
        // Der Thread endet, `running` wird false, und die Anwendung startet den Puffer neu. Was er
        // schon enthält, bleibt bis dahin speicherbar.
        if error.is_some() {
            if let Some(reason) = p.gpu.lost() {
                let mut guard = shared.lock().unwrap();
                guard.status.error = Some(format!("Grafiktreiber neu gestartet, die Aufnahme ist beendet ({reason}). Der Clip-Puffer muss neu starten."));
                guard.device_lost = true;
                break;
            }
        }
        if step_start.elapsed() > period {
            slow.over += 1;
        }
        frame += 1;
        if trace && slow.since.elapsed() >= Duration::from_secs(2) {
            let ms = |d: Duration| d.as_secs_f64() * 1000.0;
            eprintln!(
                "trace: wach {:5.1} | bedienen {:5.1} | holen {:5.1} | umrechnen {:5.1} | abgeben {:5.1} | abholen {:5.1} ms | {} Schritte > Bild | belegt {busy} voll {pool_full} spät {late} | wartend {}",
                ms(slow.wake), ms(slow.serve), ms(slow.grab), ms(slow.convert), ms(slow.submit), ms(slow.drain), slow.over, pending.len()
            );
            slow = Slowest::default();
            if (20..22).contains(&start.elapsed().as_secs()) {
                for (id, ms, priority) in crate::threads::usage().into_iter().take(14) {
                    eprintln!("trace: Thread {id:>6}: {ms:>8.0} ms CPU, Priorität {priority:>2}{}", if raised.contains(&id) { ", angehoben" } else { "" });
                }
            }
        }

        if encoded > 0 && window_start.elapsed() >= Duration::from_secs(2) {
            let (frames, lost) = (encoded - window_encoded + busy - window_busy, busy - window_busy);
            let rate = if frames > 0 { lost as f64 / frames as f64 } else { 0.0 };
            // Mehr als 1 % verloren: Aufwand senken. Viermal in Folge ohne Verlust: vorsichtig erhöhen.
            let target = if rate > 0.01 && effort > 0 {
                calm_windows = 0;
                Some(effort.saturating_sub(15))
            } else if lost == 0 && effort < plan.quality_vs_speed {
                calm_windows += 1;
                (calm_windows >= 4).then(|| (effort + 5).min(plan.quality_vs_speed))
            } else {
                None
            };
            if let Some(target) = target {
                if p.encoder.set_effort(target) {
                    effort = target;
                    effort_changes += 1;
                    calm_windows = 0;
                }
            }
            (window_start, window_encoded, window_busy) = (Instant::now(), encoded, busy);
        }

        if last_status.elapsed() >= Duration::from_millis(250) {
            last_status = Instant::now();
            let mut guard = shared.lock().unwrap();
            let shared = &mut *guard;
            if let Some(buffer) = shared.buffer.as_ref() {
                let status = &mut shared.status;
                status.buffered_seconds = buffer.buffered_seconds();
                status.buffered_bytes = buffer.buffered_bytes();
                status.ram_bytes = buffer.ram_bytes();
                status.actual_bitrate = if status.buffered_seconds > 0.0 { (status.buffered_bytes as f64 * 8.0 / status.buffered_seconds) as u64 } else { 0 };
            }
            shared.status.frames_encoded = encoded;
            shared.status.encoder_effort = effort;
            shared.status.effort_changes = effort_changes;
            shared.status.frames_dropped = busy + pool_full + late;
            shared.status.dropped_encoder_busy = busy;
            shared.status.dropped_pool_full = pool_full;
            shared.status.dropped_late = late;
            shared.status.cursor_error = p.converter.cursor_error.clone();
            shared.status.screen_updates = p.grabber.updates;
            shared.status.capture_restarts = p.grabber.restarts;
            shared.report_error(error.take(), Instant::now());
        }
    }
    // Abbau in fester Reihenfolge: wartende Bilder zurück in den Pool, dann Encoder (fährt seine
    // Threads herunter), dann Umrechnung und Aufnahme, zuletzt das D3D-Gerät.
    drop(pending);
    let Pipeline { gpu, grabber, converter, encoder } = p;
    drop(encoder);
    drop(converter);
    drop(grabber);
    drop(gpu);
    // Erst jetzt: Wartende Screenshots öffnen den Bildschirm danach selbst, er muss dafür frei sein.
    drop(frames);
    drop(_mmcss);
    drop(_timer);
}

impl Recorder {
    pub fn start(request: &BufferRequest) -> Result<Self> {
        let origin = qpc_now();
        // Bis gemessen ist, wie alt ein Bild beim Abholen ist: eine halbe Bilddauer.
        let lag = Arc::new(AtomicI64::new(TICKS_PER_SECOND / (2 * request.fps.max(1) as i64)));
        let stop = Arc::new(AtomicBool::new(false));
        let cursor = Arc::new(AtomicBool::new(request.cursor));
        let shared = Arc::new(Mutex::new(Shared { buffer: None, status: BufferStatus::default(), error_at: None, device_lost: false }));
        let (ready_tx, ready_rx) = mpsc::channel::<Result<(EncoderPlan, Rect, u64)>>();
        let (frames_tx, frames_rx) = mpsc::channel::<FrameRequest>();
        let request = request.clone();
        let thread = {
            let (stop, cursor, shared, lag) = (stop.clone(), cursor.clone(), shared.clone(), lag.clone());
            std::thread::Builder::new()
                .name("veloframe-video".into())
                .spawn(move || {
                    // Threads, die beim Einrichten entstehen, gehören zu Encoder, Treiber und Media
                    // Foundation: Sie bekommen eine höhere Priorität (siehe `threads`).
                    let before = crate::threads::of_process();
                    match setup(&request) {
                        Ok((pipeline, plan, buffer, screen)) => {
                            let raised = crate::threads::raise_new(&before);
                            let mut applied = pipeline.encoder.applied.clone();
                            applied.push(format!("{} Encoder-Threads höher priorisiert", raised.len()));
                            {
                                let mut s = shared.lock().unwrap();
                                s.buffer = Some(buffer);
                                s.status = BufferStatus {
                                    running: true,
                                    plan: Some(plan.clone()),
                                    encoder: Some(pipeline.encoder.name.clone()),
                                    applied,
                                    cursor_error: pipeline.converter.cursor_error.clone(),
                                    ..Default::default()
                                };
                            }
                            let _ = ready_tx.send(Ok((plan.clone(), screen, pipeline.gpu.luid)));
                            run(pipeline, plan, screen, frames_rx, stop, cursor, shared, origin, lag, raised);
                        }
                        Err(e) => {
                            let _ = ready_tx.send(Err(e));
                        }
                    }
                })
                .map_err(|e| Error::Capture(format!("Aufnahme-Thread: {e}")))?
        };
        let (plan, screen, luid) = ready_rx.recv().map_err(|_| Error::Capture("Aufnahme-Thread ist beim Start abgestürzt.".into()))??;
        // Ton: Fehlt er (z. B. kein AAC-Encoder unter Windows N), läuft das Video trotzdem.
        let (audio, audio_error) = match &plan.audio {
            Some(audio_plan) => {
                // So weit zurück wie das Video: Fenster + ein GOP (Clips beginnen am Keyframe davor).
                // Dazu Reserve, falls ein Clip kurz auf den vorigen warten muss (128 kbit/s: 16 KB je Sekunde).
                let seconds = plan.seconds + plan.gop_frames.div_ceil(plan.fps) + 6;
                match AudioRecorder::start(audio_plan, Clock { origin, lag }, seconds) {
                    Ok(audio) => (Some(audio), None),
                    Err(e) => (None, Some(e.to_string())),
                }
            }
            None => (None, None),
        };
        Ok(Self { stop, shared, thread: Some(thread), plan, screen, luid, frames: frames_tx, smart_start: Arc::new(Mutex::new(None)), cursor, audio, audio_error, recording: Mutex::new(None) })
    }

    /// Mauszeiger im Video ein- oder ausschalten, während der Puffer läuft (ab dem nächsten Bild).
    /// Kostet nichts: Encoder und Puffer laufen weiter, nur der zweite Eingang des Video-Prozessors
    /// wird zu- oder abgeschaltet.
    pub fn set_cursor(&self, request: &CursorSetRequest) -> BufferStatus {
        self.cursor.store(request.visible, Ordering::Relaxed);
        self.status()
    }

    /// Lautstärke oder Stummschaltung des Tons ändern, während der Puffer läuft.
    pub fn set_audio(&self, request: &AudioSetRequest) -> Result<AudioStatus> {
        let audio = self.audio.as_ref().ok_or_else(|| Error::InvalidRequest("Der Clip-Puffer nimmt keinen Ton auf.".into()))?;
        audio.set(request)?;
        Ok(audio.status())
    }

    /// Zugang für Screenshots aus dem laufenden Bild (für `DesktopDuplication::set_tap`).
    pub fn tap(&self) -> Box<dyn FrameTap> {
        Box::new(RecorderTap { screen: self.screen, requests: self.frames.clone(), ended: AtomicBool::new(false) })
    }

    pub fn status(&self) -> BufferStatus {
        let (mut status, device_lost) = {
            let shared = self.shared.lock().unwrap();
            (shared.status.clone(), shared.device_lost)
        };
        status.running = !device_lost && self.thread.as_ref().is_some_and(|t| !t.is_finished());
        status.cursor = self.cursor.load(Ordering::Relaxed);
        status.audio = match (&self.audio, &self.audio_error) {
            (Some(audio), _) => Some(audio.status()),
            (None, Some(error)) => Some(AudioStatus { error: Some(error.clone()), ..Default::default() }),
            (None, None) => None,
        };
        status.recording = self.recording.lock().unwrap().as_ref().map(Recording::status);
        status
    }

    /// Kodiert den Anfang neu: Bilder mit Anzeigezeit in `start..end` aus den Paketen `0..until` des
    /// Schnappschusses (Keyframe bis vor den nächsten Keyframe). Läuft in einem eigenen Thread und
    /// wartet höchstens [`SMART_START_BUDGET`]; dauert es länger, macht der Thread GPU und Encoder
    /// noch für den nächsten Clip bereit, und dieser hier kommt ohne ihn aus.
    fn reencode_lead(&self, snapshot: &veloframe_core::replay::Snapshot, until: usize, start: i64, end: i64) -> Result<smartstart::Lead> {
        let begun = Instant::now();
        let mut gop = Vec::with_capacity(until);
        for i in 0..until {
            let mut data = Vec::new();
            snapshot.packets.packet(i, &mut data).map_err(|e| Error::Save(e.to_string()))?;
            gop.push((data, snapshot.packets.infos[i]));
        }
        let (smart_start, stop, plan, luid, sets) = (self.smart_start.clone(), self.stop.clone(), self.plan.clone(), self.luid, snapshot.sets.clone());
        let (reply, answer) = mpsc::channel();
        std::thread::Builder::new()
            .name("veloframe-anfang".into())
            .spawn(move || {
                let _raised = crate::threads::Raised::current();
                // Belegt: Der Anfang des vorigen Clips ist noch nicht fertig. Nicht anstellen.
                let Ok(mut smart) = smart_start.try_lock() else {
                    let _ = reply.send(Err(Error::Save("Bildgenauer Anfang: noch mit dem vorigen Clip beschäftigt.".into())));
                    return;
                };
                let lead = (|| {
                    if smart.is_none() {
                        let t = Instant::now();
                        *smart = Some((smartstart::SmartStart::new(Gpu::new(&adapter_by_luid(luid)?)?, &plan), t));
                        if crate::trace() {
                            eprintln!("trace: Speichern: GPU-Gerät nach {:.0} ms", t.elapsed().as_secs_f64() * 1000.0);
                        }
                    }
                    let (smart, used) = smart.as_mut().unwrap();
                    let lead = smart.reencode(&sets, &gop, start, end);
                    *used = Instant::now();
                    lead
                })();
                // Nach einem Treiber-Reset ist auch dieses Gerät tot: Der nächste Clip nimmt ein neues.
                if lead.is_err() && smart.as_ref().is_some_and(|(s, _)| s.device_lost()) {
                    *smart = None;
                }
                // Der Puffer wurde inzwischen beendet und konnte hier nicht aufräumen.
                if stop.load(Ordering::Relaxed) {
                    *smart = None;
                }
                drop(smart);
                let _ = reply.send(lead);
            })
            .map_err(|e| Error::Save(format!("Bildgenauer Anfang: {e}")))?;
        answer
            .recv_timeout(SMART_START_BUDGET.saturating_sub(begun.elapsed()))
            .map_err(|_| Error::Save("Bildgenauer Anfang: dauert zu lange.".into()))?
    }

    /// Gibt GPU-Gerät und Encoder für den bildgenauen Anfang frei, wenn seit [`SMART_START_KEEP`] kein
    /// Clip sie gebraucht hat. Der nächste Clip richtet sie neu ein (das kostet ihn 0,2–0,35 s, unter
    /// Spiellast gemessen bis 1,7 s); wer in kurzen Abständen speichert, merkt davon nichts.
    pub fn release_idle(&self) {
        // Belegt: Ein Clip-Anfang wird gerade kodiert, also nichts freizugeben.
        let Ok(mut smart) = self.smart_start.try_lock() else { return };
        if smart.as_ref().is_some_and(|(_, used)| used.elapsed() >= SMART_START_KEEP) {
            *smart = None;
        }
    }

    /// Schreibt den Puffer (oder die letzten `seconds`) als MP4. Die Aufnahme läuft dabei weiter:
    /// Gesperrt wird nur für den Schnappschuss des Inhaltsverzeichnisses.
    ///
    /// Der Clip beginnt genau zur gewünschten Zeit (auf das Bild genau): Der Anfang bis zum nächsten
    /// Keyframe wird neu kodiert, der Rest unverändert kopiert. Fehlt Windows ein Decoder für den
    /// Codec, setzt stattdessen die Bearbeitungsliste den Anfang (kein Player mit Media Foundation
    /// kann den Clip dann abspielen, alle anderen wenden sie richtig an).
    pub fn save(&self, request: &SaveClipRequest, desktop: &impl Desktop) -> Result<ClipResult> {
        self.write(self.snapshot(request)?, desktop)
    }

    /// Erster Teil von `save`: hält fest, was in den Clip kommt (wenige ms). Der Clip endet jetzt, auch
    /// wenn `write` erst später an die Reihe kommt.
    pub fn snapshot(&self, request: &SaveClipRequest) -> Result<ClipSnapshot> {
        let requested_at = Instant::now();
        if !request.folder.is_absolute() {
            return Err(Error::InvalidRequest("Der Speicherort muss ein vollständiger Pfad sein.".into()));
        }
        // Ohne Angabe: so lang wie der Puffer eingestellt ist (er hält bis zu einen GOP mehr).
        let seconds = request.seconds.unwrap_or(self.plan.seconds);
        let packets = self.packets(seconds)?;
        Ok(ClipSnapshot { request: request.clone(), seconds, packets, requested_at })
    }

    fn packets(&self, seconds: u32) -> Result<veloframe_core::replay::Snapshot> {
        let guard = self.shared.lock().unwrap();
        let buffer = guard.buffer.as_ref().ok_or_else(|| Error::InvalidRequest("Der Clip-Puffer läuft nicht.".into()))?;
        buffer.snapshot(Some(seconds)).map_err(|e| Error::Save(e.to_string()))
    }

    /// Ob der Ring den Schnappschuss noch nicht überschrieben hat.
    fn still_valid(&self, packets: &veloframe_core::replay::Packets) -> bool {
        packets.still_valid(self.shared.lock().unwrap().buffer.as_ref().map_or(0, |b| b.written()))
    }

    /// Zweiter Teil von `save`: schreibt den Clip. Darf auf einem anderen Thread laufen, während
    /// Screenshots und Aufnahme weitergehen.
    pub fn write(&self, shot: ClipSnapshot, desktop: &impl Desktop) -> Result<ClipResult> {
        let _raised = crate::threads::Raised::current();
        let ClipSnapshot { request, seconds, packets: mut snapshot, requested_at } = shot;
        // So lange angestanden, dass der Ring schon weiter ist: lieber ein etwas späterer Clip als keiner.
        if !self.still_valid(&snapshot.packets) {
            snapshot = self.packets(seconds)?;
        }
        let all = &snapshot.packets.infos;
        let video_end = all.iter().map(|i| i.pts + i.duration).max().unwrap_or(0);
        let keyframe_start = all.iter().map(|i| i.pts).min().unwrap_or(0);
        let requested = video_end - seconds as i64 * TICKS_PER_SECOND;
        // Erstes Bild (in Anzeigereihenfolge) ab der gewünschten Zeit.
        let first_shown = all.iter().map(|i| i.pts).filter(|&p| p >= requested).min().unwrap_or(keyframe_start);

        let mut lead: Option<(smartstart::Lead, usize)> = None;
        let mut skip = 0;
        let mut method = ClipStart::Keyframe;
        let mut lead_ms = 0.0;
        if first_shown > keyframe_start {
            let until = all.iter().skip(1).position(|i| i.key).map_or(all.len(), |p| p + 1);
            let lead_end = all[until..].iter().map(|i| i.pts).min().unwrap_or(video_end);
            if smartstart::decoder_available(snapshot.codec) {
                let begun = Instant::now();
                // Klappt das Neu-Kodieren nicht (rechtzeitig), beginnt der Clip am Keyframe.
                if let Ok(mut reencoded) = self.reencode_lead(&snapshot, until, first_shown, lead_end) {
                    // Dekodierzeiten vor den kopierten Teil legen: Das letzte neue Bild wird vor dem
                    // nächsten Keyframe dekodiert, auch wenn dessen Dekodierzeit vor seiner Anzeige liegt.
                    if let Some(next) = all.get(until) {
                        let frame = next.duration.max(1);
                        let last = reencoded.packets.iter().map(|(_, i)| i.dts).max().unwrap_or(0);
                        let shift = (last + frame - next.dts).max(0);
                        for (_, info) in &mut reencoded.packets {
                            info.dts -= shift;
                        }
                    }
                    lead = Some((reencoded, until));
                    method = ClipStart::Reencoded;
                }
                lead_ms = begun.elapsed().as_secs_f64() * 1000.0;
            } else {
                skip = first_shown - keyframe_start;
                method = ClipStart::EditList;
            }
        }
        // Pakete des Clips: neu kodierter Anfang, dann ab dem nächsten Keyframe unverändert.
        let (infos, copied_from): (Vec<PacketInfo>, usize) = match &lead {
            Some((reencoded, until)) => (reencoded.packets.iter().map(|(_, i)| *i).chain(all[*until..].iter().copied()).collect(), *until),
            None => (all.clone(), 0),
        };
        let lead_count = lead.as_ref().map_or(0, |(r, _)| r.packets.len());
        let video_start = if method == ClipStart::Keyframe { keyframe_start } else { first_shown };
        // Ton: Der Mischer läuft bewusst etwas hinter der Echtzeit (60 ms + 2 Frames im Encoder).
        // Kurz warten, bis er das Ende des Videos erreicht hat, damit der Clip bis zum Schluss Ton
        // hat (höchstens 250 ms). Dann eine Kopie der (kleinen) Tonpuffer.
        let audio = match &self.audio {
            Some(audio) => {
                let deadline = Instant::now() + Duration::from_millis(250);
                while audio.end_time().is_some_and(|end| end < video_end) && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(5));
                }
                audio.snapshot().map_err(|e| Error::Save(e.to_string()))?
            }
            None => Vec::new(),
        };
        let ranges: Vec<std::ops::Range<usize>> = audio.iter().map(|a| clip_range(&a.infos, video_start, video_end)).collect();
        let config = self.audio.as_ref().map(|a| aac_lc_config(a.plan.sample_rate, a.plan.channels)).unwrap_or_default();
        let tracks: Vec<AudioTrack> = match &self.audio {
            Some(a) => a
                .plan
                .tracks
                .iter()
                .zip(audio.iter().zip(&ranges))
                .map(|(kind, (packets, range))| AudioTrack {
                    name: kind.label(),
                    sample_rate: a.plan.sample_rate,
                    channels: a.plan.channels,
                    bitrate: a.plan.bitrate,
                    config: &config,
                    priming: crate::aac::PRIMING,
                    infos: &packets.infos[range.clone()],
                })
                .collect(),
            None => Vec::new(),
        };
        // Erst fertig bekommt der Clip seinen Namen: Nach einem Absturz liegt so keine kaputte MP4 im
        // Ordner, und Cloud-Programme laden nichts Halbes hoch.
        let (part, file) = create_unique_file(&request.folder, "Clip", &desktop.timestamp(), PART)?;
        let written = (|| -> std::io::Result<veloframe_core::mp4::Mp4Info> {
            let mut out = BufWriter::with_capacity(1 << 20, file);
            // Eigene Sample-Beschreibung für den neuen Anfang nur, wenn seine Parametersätze abweichen.
            let lead_sets = lead.as_ref().map(|(r, _)| &r.sets).filter(|sets| **sets != snapshot.sets).map(|sets| (sets, lead_count));
            let video = VideoTrack {
                codec: snapshot.codec,
                width: self.plan.width,
                height: self.plan.height,
                sets: &snapshot.sets,
                infos: &infos,
                lead: lead_sets,
                skip,
            };
            let info = write_mp4(&mut out, &video, &tracks, |p, buf| match p {
                Packet::Video(i) if i < lead_count => {
                    buf.clear();
                    buf.extend_from_slice(&lead.as_ref().unwrap().0.packets[i].0);
                    Ok(())
                }
                Packet::Video(i) => snapshot.packets.packet(copied_from + i - lead_count, buf),
                Packet::Audio { track, index } => audio[track].packet(ranges[track].start + index, buf),
            })?;
            out.flush()?;
            Ok(info)
        })();
        let still_valid = self.still_valid(&snapshot.packets);
        let info = match (written, still_valid) {
            (Ok(info), true) => info,
            (Ok(_), false) => {
                let _ = std::fs::remove_file(&part);
                return Err(Error::Save("Der Puffer wurde während des Speicherns überschrieben. Bitte erneut versuchen.".into()));
            }
            (Err(e), _) => {
                let _ = std::fs::remove_file(&part);
                return Err(Error::Save(format!("Clip konnte nicht gespeichert werden: {e}")));
            }
        };
        let path = publish(&part).map_err(|e| Error::Save(format!("Clip liegt noch als {} vor: {e}", part.display())))?;
        Ok(ClipResult {
            path: path.to_string_lossy().into_owned(),
            bytes: info.bytes,
            duration_seconds: info.duration_seconds,
            frames: info.frames,
            codec: snapshot.codec,
            width: self.plan.width,
            height: self.plan.height,
            save_ms: requested_at.elapsed().as_secs_f64() * 1000.0,
            audio_tracks: self.audio.as_ref().map(|a| a.plan.tracks[..info.audio_tracks].to_vec()).unwrap_or_default(),
            audio_seconds: info.audio_seconds,
            start_offset_ms: (video_start - requested) as f64 / 1e4,
            start: method,
            start_encode_ms: lead_ms,
        })
    }

    /// Beginnt eine Aufnahme, die bis [`Recorder::stop_recording`] läuft. Der Puffer läuft normal weiter.
    pub fn start_recording(&self, request: &RecordRequest, desktop: &impl Desktop) -> Result<RecordingStatus> {
        let mut recording = self.recording.lock().unwrap();
        if recording.is_some() {
            return Err(Error::InvalidRequest("Es läuft schon eine Aufnahme.".into()));
        }
        if self.shared.lock().unwrap().device_lost {
            return Err(Error::Capture("Der Grafiktreiber wurde neu gestartet. Der Clip-Puffer muss neu starten.".into()));
        }
        let audio = self.audio.as_ref().map(|a| (a.reader(), a.plan.clone()));
        let started = Recording::start(request, &self.plan, &self.shared, audio, desktop)?;
        let status = started.status();
        *recording = Some(started);
        Ok(status)
    }

    pub fn stop_recording(&self) -> Result<RecordingResult> {
        let recording = self.recording.lock().unwrap().take();
        recording.ok_or_else(|| Error::InvalidRequest("Es läuft keine Aufnahme.".into()))?.finish()
    }

    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        // Eine laufende Aufnahme zuerst abschließen: Sie braucht Puffer und Ton noch.
        if let Some(recording) = self.recording.lock().unwrap().take() {
            let _ = recording.finish();
        }
        self.stop.store(true, Ordering::Relaxed);
        // Wird gerade noch ein Clip-Anfang kodiert, räumt dessen Thread selbst auf (er sieht `stop`).
        if let Ok(mut smart) = self.smart_start.try_lock() {
            smart.take();
        }
        self.audio = None;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        self.shared.lock().unwrap().buffer = None;
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Clips werden auf einem eigenen Thread geschrieben, während der Haupt-Thread weiterarbeitet.
    #[test]
    fn a_recorder_can_be_shared_between_threads() {
        fn shared<T: Send + Sync>() {}
        fn sent<T: Send>() {}
        shared::<Recorder>();
        sent::<ClipSnapshot>();
    }

    #[test]
    fn errors_disappear_some_seconds_after_the_last_one() {
        let mut shared = Shared { buffer: None, status: BufferStatus::default(), error_at: None, device_lost: false };
        let t = Instant::now();
        let s = Duration::from_secs;
        shared.report_error(Some("Zugriff verweigert".into()), t);
        shared.report_error(None, t + s(4));
        assert_eq!(shared.status.error.as_deref(), Some("Zugriff verweigert"));
        // Ein neuer Fehler verlängert die Anzeige.
        shared.report_error(Some("Bild holen".into()), t + s(4));
        shared.report_error(None, t + s(8));
        assert_eq!(shared.status.error.as_deref(), Some("Bild holen"));
        shared.report_error(None, t + s(9));
        assert_eq!(shared.status.error, None);
        assert_eq!(shared.error_at, None);
    }

    /// Treiber-Reset, vorgespielt (ein echter ließe den ganzen Bildschirm flackern): Die Aufnahme endet
    /// gemeldet, der Clip von vorher geht, Screenshots auch, und ein neuer Puffer nimmt wieder auf.
    /// `cargo test -p veloframe-win --release -- --ignored driver_reset --nocapture`
    #[test]
    #[ignore]
    fn driver_reset() {
        use crate::video::FAKE_LOSS;
        use veloframe_core::ScreenSource;
        crate::init_process();
        let folder = std::env::temp_dir().join(format!("veloframe-reset-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let request: BufferRequest = serde_json::from_str(r#"{"seconds":5,"screen":{"x":0,"y":0,"width":1920,"height":1080}}"#).unwrap();
        let clip: SaveClipRequest = serde_json::from_value(serde_json::json!({ "folder": folder, "seconds": 3 })).unwrap();
        let record: RecordRequest = serde_json::from_value(serde_json::json!({ "folder": folder })).unwrap();
        let recorder = Recorder::start(&request).unwrap();
        let mut screenshots = crate::DesktopDuplication::new();
        screenshots.set_tap(Some(recorder.tap()));
        std::thread::sleep(Duration::from_secs(4));
        recorder.start_recording(&record, &crate::WinDesktop).unwrap();
        std::thread::sleep(Duration::from_secs(1));
        let area = Rect::new(0, 0, 400, 300);
        let mut image = RgbImage::default();
        assert_eq!(screenshots.capture(area, &mut image).unwrap().source, "clip-buffer");

        FAKE_LOSS.store(true, Ordering::Relaxed);
        let lost = Instant::now();
        while recorder.status().running {
            assert!(lost.elapsed() < Duration::from_secs(1), "meldet das Ende nicht");
            std::thread::sleep(Duration::from_millis(5));
        }
        println!("Ende gemeldet nach {:.0} ms: {:?}", lost.elapsed().as_secs_f64() * 1e3, recorder.status().error);
        let shot = screenshots.capture(area, &mut image).unwrap();
        println!("Screenshot nach {:.0} ms aus {}", lost.elapsed().as_secs_f64() * 1e3, shot.source);
        assert_eq!((shot.source, image.width, image.height), ("desktop-duplication", 400, 300));
        FAKE_LOSS.store(false, Ordering::Relaxed);
        let old = recorder.save(&clip, &crate::WinDesktop).unwrap();
        println!("Clip von vorher: {:.2} s, {} Bilder", old.duration_seconds, old.frames);
        assert!(old.duration_seconds > 2.9);
        let recording = recorder.stop_recording().unwrap();
        println!("Aufnahme bis zum Reset: {:.2} s", recording.duration_seconds);
        assert!(recording.duration_seconds > 0.5);
        assert!(recorder.start_recording(&record, &crate::WinDesktop).is_err());

        screenshots.release_all();
        let t = Instant::now();
        recorder.stop();
        let recorder = Recorder::start(&request).unwrap();
        println!("Neu gestartet in {:.0} ms", t.elapsed().as_secs_f64() * 1e3);
        std::thread::sleep(Duration::from_secs(4));
        let status = recorder.status();
        assert!(status.running && status.error.is_none() && status.frames_encoded > 100, "{status:?}");
        assert!(recorder.save(&clip, &crate::WinDesktop).unwrap().duration_seconds > 2.9);
        recorder.stop();
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn regions_of_rotated_screens_map_into_the_image() {
        // Hochformat 1080 × 1920 (Desktop), geliefert quer als 1920 × 1080.
        let screen = (1080, 1920);
        let region = Rect::new(100, 200, 300, 400);
        assert_eq!(image_box(region, screen, Rotation::Identity), region);
        // Rotate90: Desktop (x, y) liegt im Bild bei (y, Breite − 1 − x).
        assert_eq!(image_box(region, screen, Rotation::Rotate90), Rect::new(200, 1080 - 400, 400, 300));
        assert_eq!(image_box(region, screen, Rotation::Rotate270), Rect::new(1920 - 600, 100, 400, 300));
        assert_eq!(image_box(region, (1920, 1080), Rotation::Rotate180), Rect::new(1920 - 400, 1080 - 600, 300, 400));
    }
}

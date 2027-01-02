//! Das Programm `veloframe`: die Engine als eigener Prozess neben dem einbettenden Programm.
//! Aufnahmen blockieren so nie dessen Oberfläche, und ein Absturz hier reißt es nicht mit.
//!
//! Eine JSON-Anfrage pro Zeile auf stdin, eine Antwort pro Zeile auf stdout (Protokoll in
//! `veloframe_core::ipc`). Beim Start kommt `{"event": "ready", ...}`. Kommt danach kurz keine Anfrage,
//! wärmt die Engine die Aufnahme vor. Endet stdin, beendet sich die Engine.
//!
//! Clips schreibt ein eigener Thread, einen nach dem anderen: Screenshots und alle anderen Anfragen
//! warten nicht darauf. Die Antwort auf `save-clip` kann deshalb nach der auf spätere Anfragen kommen.
//!
//! Die Zeilen liest ein eigener Thread: So kann die Engine zwischen zwei Anfragen Speicher freigeben,
//! der eine Weile nicht gebraucht wurde (`Engine::release_idle`).

use std::io::{self, BufRead, Write};
use std::process::ExitCode;
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender};
use std::thread::JoinHandle;
use std::time::Duration;
use veloframe::Engine;
use veloframe_core::ipc;

/// So oft prüft die Engine ohne Anfragen, ob sie Speicher freigeben kann.
const IDLE_CHECK: Duration = Duration::from_secs(10);

/// So lange nach dem Start (oder dem Ende des Clip-Puffers) wartet die Engine auf eine Anfrage, bevor
/// sie die Aufnahme vorwärmt. Programme starten meist gleich den Clip-Puffer, der dafür alles wieder
/// schließt; und schläft der Bildschirm, dauert das Öffnen mehrere Sekunden.
const WARM_UP_AFTER: Duration = Duration::from_millis(500);

/// So viele Clips dürfen auf den Clip-Thread warten, bevor die nächste Anfrage selbst wartet. Liegt der
/// Puffer im Arbeitsspeicher, hält jeder wartende Clip eine Kopie davon.
const WAITING_CLIPS: usize = 2;

/// Schreibt Clips der Reihe nach auf einem eigenen Thread.
struct ClipWriter {
    jobs: SyncSender<Box<dyn FnOnce() + Send>>,
    thread: JoinHandle<()>,
}

impl ClipWriter {
    fn start() -> io::Result<Self> {
        let (jobs, queue) = mpsc::sync_channel::<Box<dyn FnOnce() + Send>>(WAITING_CLIPS);
        let thread = std::thread::Builder::new().name("veloframe-clip".into()).spawn(move || {
            for job in queue {
                // Nach einem Absturz ist der Zustand der Aufnahme ungewiss: Der Prozess endet wie bei
                // einem Absturz im Haupt-Thread, und das einbettende Programm startet ihn neu.
                if std::panic::catch_unwind(std::panic::AssertUnwindSafe(job)).is_err() {
                    std::process::exit(101);
                }
            }
        })?;
        Ok(Self { jobs, thread })
    }

    fn add(&self, job: impl FnOnce() + Send + 'static) {
        let _ = self.jobs.send(Box::new(job));
    }

    /// Wartet, bis alle Clips geschrieben sind.
    fn wait(&self) {
        let (done, finished) = mpsc::channel();
        self.add(move || {
            let _ = done.send(());
        });
        let _ = finished.recv();
    }

    fn finish(self) {
        drop(self.jobs);
        let _ = self.thread.join();
    }
}

fn send(value: &serde_json::Value) {
    let mut out = io::stdout().lock();
    let _ = writeln!(out, "{value}");
    let _ = out.flush();
}

fn main() -> ExitCode {
    let mut engine = match Engine::new() {
        Ok(engine) => engine,
        Err(error) => {
            send(&serde_json::json!({ "event": "error", "error": error.to_string(), "code": error.code() }));
            return ExitCode::FAILURE;
        }
    };
    // Der Ton des Programms, das die Engine gestartet hat (z. B. ClipHub), gehört nie in einen Clip.
    #[cfg(windows)]
    engine.set_host_process(veloframe_win::system::parent_process_id());
    send(&ipc::ready(veloframe::VERSION));
    let (lines_tx, lines) = std::sync::mpsc::channel::<String>();
    let reader = std::thread::Builder::new().name("veloframe-stdin".into()).spawn(move || {
        for line in io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            if lines_tx.send(line).is_err() {
                break;
            }
        }
    });
    if reader.is_err() {
        return ExitCode::FAILURE;
    }
    let Ok(clips) = ClipWriter::start() else { return ExitCode::FAILURE };
    let mut cold = true;
    loop {
        let line = match lines.recv_timeout(if cold { WARM_UP_AFTER } else { IDLE_CHECK }) {
            Ok(line) => line,
            Err(RecvTimeoutError::Timeout) => {
                if std::mem::take(&mut cold) {
                    // Die Aufnahme öffnen: Der erste Screenshot ist dann so schnell wie jeder weitere.
                    // Klappt es nicht, meldet er den eigentlichen Fehler.
                    if !engine.buffer_status().running {
                        let _ = engine.warm_up();
                    }
                } else {
                    engine.release_idle();
                }
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => break,
        };
        if line.trim().is_empty() {
            continue;
        }
        let answer = match ipc::parse(&line) {
            Ok(request) if request.cmd == "save-clip" => match veloframe::commands::save_clip_later(&engine, &request) {
                Ok(job) => {
                    clips.add(move || send(&job()));
                    continue;
                }
                Err(answer) => answer,
            },
            Ok(request) => {
                // Verlangte Clips brauchen den Puffer noch.
                if matches!(request.cmd.as_str(), "buffer-start" | "buffer-stop") {
                    clips.wait();
                }
                let answer = veloframe::commands::dispatch(&mut engine, &request);
                // Der Puffer schließt die Aufnahmen für Screenshots: danach wieder vorwärmen.
                cold |= matches!(request.cmd.as_str(), "buffer-start" | "buffer-stop");
                answer
            }
            Err(answer) => answer,
        };
        send(&answer);
    }
    clips.finish();
    ExitCode::SUCCESS
}

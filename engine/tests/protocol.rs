//! `veloframe.exe` über das Leitungsprotokoll, mit echter Aufnahme:
//! `cargo test -p veloframe --release --test protocol -- --ignored --nocapture`
#![cfg(windows)]

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

struct Process {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    folder: PathBuf,
}

impl Process {
    /// Startet die Engine mit laufendem Puffer.
    fn with_buffer(name: &str) -> Self {
        let folder = std::env::temp_dir().join(format!("veloframe-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_veloframe")).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        let (stdin, stdout) = (child.stdin.take(), BufReader::new(child.stdout.take().unwrap()));
        let mut process = Self { child, stdin, stdout, folder };
        assert_eq!(process.answer()["event"], "ready");
        process.send(1, "buffer-start", json!({ "seconds": 8, "screen": { "x": 0, "y": 0, "width": 1920, "height": 1080 } }));
        assert_eq!(process.answer()["ok"], true);
        std::thread::sleep(Duration::from_secs(7));
        process
    }

    fn send(&mut self, id: u64, cmd: &str, args: Value) {
        writeln!(self.stdin.as_mut().unwrap(), "{}", json!({ "id": id, "cmd": cmd, "args": args })).unwrap();
    }

    fn save_clip(&mut self, id: u64) {
        let folder = self.folder.clone();
        self.send(id, "save-clip", json!({ "folder": folder, "seconds": 5 }));
    }

    fn answer(&mut self) -> Value {
        let mut line = String::new();
        self.stdout.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }

    fn end(mut self) {
        self.stdin = None;
        assert!(self.child.wait().unwrap().success());
        let left: Vec<_> = std::fs::read_dir(&self.folder).unwrap().filter_map(|e| e.unwrap().file_name().into_string().ok()).filter(|n| n.ends_with(".part")).collect();
        assert!(left.is_empty(), "unfertig: {left:?}");
        let _ = std::fs::remove_dir_all(&self.folder);
    }
}

fn check_clip(answer: &Value) {
    assert_eq!(answer["ok"], true, "{answer}");
    let clip = &answer["result"];
    let seconds = clip["durationSeconds"].as_f64().unwrap();
    assert!((4.9..7.1).contains(&seconds), "{clip}");
    assert_eq!(std::fs::metadata(Path::new(clip["path"].as_str().unwrap())).unwrap().len(), clip["bytes"].as_u64().unwrap());
}

#[test]
#[ignore]
fn other_requests_do_not_wait_for_a_clip() {
    let mut engine = Process::with_buffer("gleichzeitig");
    let folder = engine.folder.clone();
    let t = Instant::now();
    engine.save_clip(2);
    engine.save_clip(3);
    engine.send(4, "ping", Value::Null);
    engine.send(5, "screenshot", json!({ "format": "jpeg", "area": "screen", "screen": { "x": 0, "y": 0, "width": 1920, "height": 1080 }, "folder": folder }));
    let answers: Vec<(Value, Duration)> = (0..4).map(|_| (engine.answer(), t.elapsed())).collect();
    for (answer, at) in &answers {
        println!("Antwort {} nach {:.0} ms", answer["id"], at.as_secs_f64() * 1e3);
    }
    let order: Vec<u64> = answers.iter().map(|(a, _)| a["id"].as_u64().unwrap()).collect();
    assert_eq!(order[0], 4, "ping wartet nicht");
    let place = |id| order.iter().position(|&i| i == id).unwrap();
    assert!(place(2) < place(3), "Clips der Reihe nach");
    for (answer, _) in &answers {
        assert_eq!(answer["ok"], true, "{answer}");
        if [2, 3].contains(&answer["id"].as_u64().unwrap()) {
            check_clip(answer);
        }
    }
    engine.end();
}

#[test]
#[ignore]
fn stopping_or_ending_finishes_the_clip_first() {
    let mut engine = Process::with_buffer("ende");
    engine.save_clip(2);
    engine.send(3, "buffer-stop", Value::Null);
    let clip = engine.answer();
    assert_eq!(clip["id"], 2);
    check_clip(&clip);
    assert_eq!(engine.answer()["id"], 3);
    engine.save_clip(4);
    assert_eq!(engine.answer()["code"], "invalid-request");

    // stdin schließt, während gespeichert wird.
    engine.send(5, "buffer-start", json!({ "seconds": 8, "screen": { "x": 0, "y": 0, "width": 1920, "height": 1080 } }));
    assert_eq!(engine.answer()["ok"], true);
    std::thread::sleep(Duration::from_secs(7));
    engine.save_clip(6);
    engine.stdin = None;
    check_clip(&engine.answer());
    engine.end();
}

//! Commands from the operator: one JSON object per line on stdin, or from `<run-dir>/control.jsonl` in detached mode.
use serde_json::Value;
use std::fs::File;
use std::io::{BufRead, Read, Seek, SeekFrom};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::time::Duration;
use tokio::sync::mpsc::{channel, Receiver, Sender};

const MAX_LINE: u64 = 1 << 20;
const POLL_INTERVAL: Duration = Duration::from_millis(150);

#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    /// Deliver before the next model request.
    Steer(String),
    /// Deliver when the agent tries to finish.
    FollowUp(String),
    /// Stop the current work. With a message, continue from it. Without one, end the run.
    Abort(Option<String>),
    Answer(Value),
    GetState,
}

#[derive(Clone, Debug)]
pub struct Command {
    pub id: Value,
    pub name: String,
    pub action: Result<Action, String>,
}

pub fn parse(line: &str) -> Command {
    let value: Value = serde_json::from_str(line).unwrap_or(Value::Null);
    let name = value["type"].as_str().unwrap_or("unknown").to_string();
    let message = match &value["message"] {
        Value::Null => Ok(None),
        Value::String(text) if !text.trim().is_empty() => Ok(Some(text.clone())),
        _ => Err("\"message\" must be text".to_string()),
    };
    let required = message.clone().and_then(|text| text.ok_or("\"message\" is required".into()));
    let action = match name.as_str() {
        "steer" => required.map(Action::Steer),
        "follow_up" => required.map(Action::FollowUp),
        "abort" => message.map(Action::Abort),
        "answer" => Ok(Action::Answer(value.clone())),
        "get_state" => Ok(Action::GetState),
        _ => Err("Send a JSON object whose \"type\" is steer, follow_up, abort, answer or get_state".into()),
    };
    Command { id: value["id"].clone(), name, action }
}

/// Keep operator input private even when the shell user can traverse the run directory.
pub fn open_file(run_dir: &Path, resume: bool) -> Result<File, String> {
    let path = run_dir.join("control.jsonl");
    let text = |error: std::io::Error| format!("Cannot open {}: {error}", path.display());
    let mut file = File::options()
        .read(true)
        .append(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(&path)
        .map_err(text)?;
    let meta = file.metadata().map_err(text)?;
    if !meta.is_file() || meta.nlink() != 1 || meta.uid() != unsafe { libc::geteuid() } {
        return Err(format!("{} must be a private regular file owned by the harness user.", path.display()));
    }
    if meta.mode() & 0o7777 != 0o600 {
        file.set_permissions(std::fs::Permissions::from_mode(0o600)).map_err(text)?;
    }
    if resume {
        file.seek(SeekFrom::End(0)).map_err(text)?;
    }
    Ok(file)
}

/// Read stdin on its own thread. The channel closes when stdin does.
pub fn listen() -> Receiver<Command> {
    listen_with_file(None)
}

/// The file watcher keeps the channel open after stdin closes.
pub fn listen_with_file(control: Option<File>) -> Receiver<Command> {
    let (sender, receiver) = channel(64);
    let stdin_sender = sender.clone();
    std::thread::spawn(move || {
        let mut input = std::io::stdin().lock();
        loop {
            let mut line = Vec::new();
            match input.by_ref().take(MAX_LINE).read_until(b'\n', &mut line) {
                Ok(size) if size > 0 => {}
                _ => break,
            }
            let line = String::from_utf8_lossy(&line);
            if !line.trim().is_empty() && stdin_sender.blocking_send(parse(&line)).is_err() {
                break;
            }
        }
    });
    if let Some(file) = control {
        std::thread::spawn(move || watch_file(file, sender));
    }
    receiver
}

fn watch_file(mut file: File, sender: Sender<Command>) {
    let mut pending = Vec::new();
    let mut oversized = false;
    let mut chunk = [0; 8192];
    while !sender.is_closed() {
        if let (Ok(meta), Ok(offset)) = (file.metadata(), file.stream_position()) {
            if meta.len() < offset && file.rewind().is_ok() {
                pending.clear();
                oversized = false;
            }
        }
        while !sender.is_closed() {
            match file.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if !feed_control_bytes(&chunk[..n], &mut pending, &mut oversized, &sender) {
                        return;
                    }
                }
            }
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

fn feed_control_bytes(chunk: &[u8], pending: &mut Vec<u8>, oversized: &mut bool, sender: &Sender<Command>) -> bool {
    for &byte in chunk {
        if *oversized {
            if byte == b'\n' {
                *oversized = false;
            }
            continue;
        }
        if byte == b'\n' {
            let raw = std::mem::take(pending);
            let line = String::from_utf8_lossy(&raw);
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if serde_json::from_str::<Value>(trimmed).is_err() {
                crate::note("ignoring malformed JSON line in control.jsonl");
                continue;
            }
            if sender.blocking_send(parse(trimmed)).is_err() {
                return false;
            }
        } else {
            if pending.len() as u64 >= MAX_LINE {
                pending.clear();
                *oversized = true;
                crate::note("ignoring control.jsonl line larger than 1 MB");
                continue;
            }
            pending.push(byte);
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn control_file_buffers_partial_lines_and_ignores_malformed_json() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("control.jsonl");
        let (sender, mut receiver) = channel(16);
        let input = open_file(dir.path(), false).unwrap();
        std::thread::spawn(move || watch_file(input, sender));

        // Write a partial line first; nothing should be emitted until newline arrives.
        std::fs::write(&path, r#"{"type":"steer","#).unwrap();
        std::thread::sleep(Duration::from_millis(200));
        assert!(receiver.try_recv().is_err());

        // Complete the line, append a malformed line, then append a valid abort line.
        let mut file = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        writeln!(file, r#""message":"Keep going"}}"#).unwrap();
        writeln!(file, "not valid json {{").unwrap();
        // A valid but oversized command spans many reads. Skip it through the newline.
        writeln!(file, r#"{{"type":"steer","message":"{}"}}"#, "x".repeat(MAX_LINE as usize)).unwrap();
        writeln!(file, r#"{{"type":"abort"}}"#).unwrap();
        file.flush().unwrap();

        let first = receiver.blocking_recv().unwrap();
        assert_eq!(first.action, Ok(Action::Steer("Keep going".into())));
        let second = receiver.blocking_recv().unwrap();
        assert_eq!(second.action, Ok(Action::Abort(None)));
    }

    #[test]
    fn control_file_initial_offset_skips_earlier_commands() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("control.jsonl");
        std::fs::write(&path, "{\"type\":\"abort\"}\n").unwrap();
        let input = open_file(dir.path(), true).unwrap();

        let (sender, mut receiver) = channel(16);
        std::thread::spawn(move || watch_file(input, sender));

        std::thread::sleep(Duration::from_millis(200));
        assert!(receiver.try_recv().is_err());

        let mut file = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        writeln!(file, r#"{{"type":"steer","message":"Fresh after resume"}}"#).unwrap();
        file.flush().unwrap();

        let command = receiver.blocking_recv().unwrap();
        assert_eq!(command.action, Ok(Action::Steer("Fresh after resume".into())));
    }
}

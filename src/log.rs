//! The event log. `events.jsonl` is the record of the run, the checkpoint that
//! `resume` reads, and what listeners see. One process writes it at a time.
use serde_json::{json, Value};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Text that a slow listener may have waiting before it starts to miss some.
const MAX_WAITING_DELTAS: usize = 256;

pub struct Log {
    file: File,
    seq: u64,
    /// The size of the file.
    size: u64,
    listener: Option<Sender<Show>>,
    waiting: Arc<AtomicUsize>,
    finished: Receiver<()>,
}

enum Show {
    /// The log up to this size.
    Log(u64),
    Delta(String),
}

pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).expect("a clock after 1970").as_millis() as u64
}

impl Log {
    /// Open the log and return the events already in it.
    pub fn open(path: &Path) -> Result<(Self, Vec<Value>), String> {
        let text = |error: std::io::Error| format!("Cannot open {}: {error}", path.display());
        let mut file = OpenOptions::new().read(true).append(true).create(true).mode(0o600).open(path).map_err(text)?;
        // The lock ends with the process, also when it is killed.
        file.try_lock().map_err(|_| format!("Another harness is using {}.", path.display()))?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).map_err(text)?;
        // A killed process can leave half a line.
        let complete = bytes.iter().rposition(|byte| *byte == b'\n').map_or(0, |end| end + 1);
        file.set_len(complete as u64).map_err(text)?;
        let events = String::from_utf8_lossy(&bytes[..complete])
            .lines()
            .enumerate()
            .map(|(index, line)| {
                serde_json::from_str(line).map_err(|error| format!("Line {} of {} is damaged: {error}", index + 1, path.display()))
            })
            .collect::<Result<Vec<Value>, _>>()?;
        let seq = events.last().and_then(|event| event["seq"].as_u64()).unwrap_or(0);
        let mut source = File::open(path).map_err(text)?;
        source.seek(SeekFrom::Start(complete as u64)).map_err(text)?;
        let waiting = Arc::new(AtomicUsize::new(0));
        let (listener, finished) = listen(source, complete as u64, waiting.clone());
        Ok((Self { file, seq, size: complete as u64, listener: Some(listener), waiting, finished }, events))
    }

    /// Write one event. A log that cannot be written ends the run, because the
    /// run could not be resumed or explained.
    pub fn event(&mut self, kind: &str, fields: Value) -> Result<(), String> {
        self.seq += 1;
        let mut event = json!({ "seq": self.seq, "time": now_ms(), "type": kind });
        if let Value::Object(fields) = fields {
            event.as_object_mut().expect("an object").extend(fields);
        }
        let line = format!("{event}\n");
        self.file.write_all(line.as_bytes()).map_err(|error| format!("Cannot write the event log: {error}"))?;
        self.size += line.len() as u64;
        self.show(Show::Log(self.size));
        Ok(())
    }

    /// Make the log survive the loss of the machine, not only of the process.
    pub fn sync(&mut self) {
        let _ = self.file.sync_data();
    }

    /// Show text as the model writes it. It is not stored, and a slow listener misses some.
    pub fn delta(&self, kind: &str, text: &str) {
        if self.waiting.load(Ordering::Relaxed) >= MAX_WAITING_DELTAS {
            return;
        }
        self.waiting.fetch_add(1, Ordering::Relaxed);
        self.show(Show::Delta(json!({ "type": "delta", "kind": kind, "text": text }).to_string()));
    }

    fn show(&self, show: Show) {
        if let Some(listener) = &self.listener {
            let _ = listener.send(show);
        }
    }

    /// Give the listener a moment to receive the last events.
    pub fn close(mut self) {
        self.sync();
        self.listener = None;
        let _ = self.finished.recv_timeout(Duration::from_secs(2));
    }
}

/// Copy the log to stdout on its own thread, so a listener that stops reading
/// cannot stop the run. Events wait in the file, not in memory.
fn listen(mut source: File, mut shown: u64, waiting: Arc<AtomicUsize>) -> (Sender<Show>, Receiver<()>) {
    let (sender, queue) = channel();
    let (done, finished) = channel();
    std::thread::spawn(move || {
        let mut out = std::io::stdout();
        for show in queue {
            let written = match show {
                Show::Log(size) => {
                    let copied = std::io::copy(&mut (&mut source).take(size - shown), &mut out);
                    shown = size;
                    copied.map(|_| ())
                }
                Show::Delta(line) => {
                    waiting.fetch_sub(1, Ordering::Relaxed);
                    writeln!(out, "{line}")
                }
            };
            if written.and_then(|()| out.flush()).is_err() {
                break;
            }
        }
        let _ = done.send(());
    });
    (sender, finished)
}

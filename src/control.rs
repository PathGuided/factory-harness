//! Commands from the operator: one JSON object per line on stdin.
use serde_json::Value;
use std::io::{BufRead, Read};
use tokio::sync::mpsc::{channel, Receiver};

const MAX_LINE: u64 = 1 << 20;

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

/// Read stdin on its own thread. The channel closes when stdin does.
pub fn listen() -> Receiver<Command> {
    let (sender, receiver) = channel(64);
    std::thread::spawn(move || {
        let mut input = std::io::stdin().lock();
        loop {
            let mut line = Vec::new();
            match input.by_ref().take(MAX_LINE).read_until(b'\n', &mut line) {
                Ok(size) if size > 0 => {}
                _ => break,
            }
            let line = String::from_utf8_lossy(&line);
            if !line.trim().is_empty() && sender.blocking_send(parse(&line)).is_err() {
                break;
            }
        }
    });
    receiver
}

//! What an event log says about a run. `resume` continues from this.
use crate::checks::Results;
use crate::openrouter::Model;
use crate::workspace::Snapshot;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

pub const FORMAT: u64 = 1;

#[derive(Clone, Debug)]
pub struct Queued {
    pub id: Value,
    pub text: String,
    pub follow_up: bool,
}

#[derive(Clone, Debug)]
pub struct Pending {
    pub request_id: String,
    pub call_id: String,
    pub request: Value,
    pub asked: u64,
    pub answer: Option<Value>,
}

#[derive(Debug)]
pub struct Saved {
    pub run_id: String,
    /// The checkout in which the run started.
    pub cwd: PathBuf,
    pub task: String,
    pub model: Model,
    pub review_model: Model,
    /// Whether the work is reviewed. A witness can take the place of the review.
    pub self_review: bool,
    pub witness_model: Option<Model>,
    pub second_look_model: Option<Model>,
    /// The required checks of the plan, and what is known about them.
    pub checks: Vec<Value>,
    pub check_results: HashMap<String, Results>,
    pub test_command: Option<String>,
    /// The steps of the plan, the last event of each, and how many can run at once.
    pub steps: Vec<Value>,
    pub step_events: HashMap<u64, Value>,
    pub parallel: usize,
    /// Whether the main agent has the work of the steps.
    pub steps_over: bool,
    /// What the checkout had when the run stopped before it got the merged steps of `snapshot`.
    pub unmerged: Option<Snapshot>,
    pub stacks: Vec<String>,
    pub start_commit: String,
    /// Every message of the run. Modulator rebuilds its state from them.
    pub messages: Vec<Value>,
    /// The messages that the model still sees.
    pub conversation: Vec<Value>,
    /// What the operator added to the task, in order.
    pub instructions: Vec<String>,
    pub queue: Vec<Queued>,
    pub pending: Option<Pending>,
    pub decisions: usize,
    pub reviews: u64,
    /// How many subagents the run started.
    pub subagents: u64,
    /// How many subagents the run may use at once.
    pub max_subagents: usize,
    pub snapshot: Option<(Snapshot, String, String)>,
    pub started_calls: Vec<String>,
    pub turns: u64,
    /// Whether this run has already started a second look.
    pub second_look_used: bool,
    /// What all processes of the run have spent so far.
    pub total_cost: f64,
    /// When the last event was written, and how the last process ended.
    pub last: u64,
    pub outcome: Option<String>,
}

impl Saved {
    pub fn read(events: &[Value]) -> Result<Self, String> {
        let text = |value: &Value| value.as_str().unwrap_or_default().to_string();
        let texts = |value: &Value| value.as_array().into_iter().flatten().map(text).collect::<Vec<_>>();
        let start = events.first().filter(|event| event["type"] == "run_start").ok_or("The run folder has no saved run.")?;
        if start["format"] != FORMAT {
            return Err(format!("The run was saved in format {}. This harness reads format {FORMAT}.", start["format"]));
        }
        let model = |value: &Value| Model {
            id: text(&value["id"]),
            pins: texts(&value["providers"]),
            reasoning: value["reasoning"].as_str().map(String::from),
        };
        let mut saved = Self {
            run_id: text(&start["run_id"]),
            cwd: text(&start["cwd"]).into(),
            task: text(&start["task"]),
            stacks: texts(&start["stacks"]),
            start_commit: text(&start["start_commit"]),
            model: model(&start["model"]),
            // Runs from before there were reviews name no reviewer.
            review_model: model(if start["review_model"].is_object() { &start["review_model"] } else { &start["model"] }),
            self_review: start.get("review_model").is_none_or(Value::is_object),
            witness_model: start["witness_model"].is_object().then(|| model(&start["witness_model"])),
            second_look_model: start["second_look_model"].is_object().then(|| model(&start["second_look_model"])),
            checks: start["checks"].as_array().cloned().unwrap_or_default(),
            check_results: HashMap::new(),
            test_command: start["test_command"].as_str().map(String::from),
            steps: start["steps"].as_array().cloned().unwrap_or_default(),
            step_events: HashMap::new(),
            parallel: start["parallel"].as_u64().unwrap_or(1) as usize,
            steps_over: false,
            unmerged: None,
            messages: vec![],
            conversation: vec![],
            instructions: vec![],
            queue: vec![],
            pending: None,
            decisions: 0,
            reviews: 0,
            subagents: 0,
            max_subagents: start["max_subagents"].as_u64().unwrap_or(0) as usize,
            snapshot: None,
            started_calls: vec![],
            turns: 0,
            second_look_used: false,
            total_cost: 0.,
            last: 0,
            outcome: None,
        };
        // A killed review has no `review_end`. Keep its logged costs until one arrives.
        let mut review_costs: HashMap<u64, f64> = HashMap::new();
        for event in events {
            saved.last = event["time"].as_u64().unwrap_or(saved.last);
            match event["type"].as_str().unwrap_or("") {
                "resume" => {
                    saved.outcome = None;
                    if let Some(limit) = event["max_subagents"].as_u64() {
                        saved.max_subagents = limit as usize;
                    }
                    if let Some(parallel) = event["parallel"].as_u64() {
                        saved.parallel = parallel as usize;
                    }
                    saved.unmerged = None;
                }
                "message" => saved.add_message(event),
                "continued" => saved.conversation = event["messages"].as_array().cloned().unwrap_or_default(),
                "command" if event["queued"] == true => saved.queue.push(Queued {
                    id: event["id"].clone(),
                    text: text(&event["message"]),
                    follow_up: event["command"] == "follow_up",
                }),
                "compaction" => {
                    saved.total_cost += event["cost_usd"].as_f64().unwrap_or(0.);
                    if let Some(inserted) = event["inserted"].as_array() {
                        shorten(&mut saved.conversation, inserted.clone(), event["kept"].as_u64().unwrap_or(0) as usize);
                    }
                }
                "review" => {
                    let nested = &event["event"];
                    let cost = match nested["type"].as_str() {
                        Some("message") if nested["message"]["role"] == "assistant" => {
                            nested["message"]["usage"]["cost"]["total"].as_f64().unwrap_or(0.)
                        }
                        Some("compaction") => nested["cost_usd"].as_f64().unwrap_or(0.),
                        _ => 0.,
                    };
                    if cost > 0. {
                        *review_costs.entry(event["number"].as_u64().unwrap_or(0)).or_default() += cost;
                    }
                }
                "review_start" => saved.reviews += 1,
                "subagent_start" => saved.subagents += 1,
                "review_end" => {
                    saved.total_cost += event["cost_usd"].as_f64().unwrap_or(0.);
                    review_costs.remove(&event["number"].as_u64().unwrap_or(0));
                }
                "subagent_end" => saved.total_cost += event["cost_usd"].as_f64().unwrap_or(0.),
                "second_look" => {
                    saved.second_look_used = true;
                    saved.total_cost += event["cost_usd"].as_f64().unwrap_or(0.);
                }
                // Existing tests use file paths as IDs, which can also be gate IDs in the plan.
                "check" if matches!(event["when"].as_str(), Some("before" | "step" | "finish")) => {
                    let results = saved.check_results.entry(text(&event["id"])).or_default();
                    *(if event["when"] == "before" { &mut results.before } else { &mut results.last }) = Some(event.clone());
                }
                "step" => {
                    saved.step_events.insert(event["step"].as_u64().unwrap_or(0), event.clone());
                }
                "steps_applied" => saved.unmerged = None,
                "steps_end" => saved.steps_over = true,
                "tool_start" => saved.started_calls.push(text(&event["call_id"])),
                "snapshot" => {
                    let snapshot = Snapshot { head: text(&event["head"]), tree: text(&event["tree"]), commit: text(&event["commit"]) };
                    saved.unmerged = match event["in_checkout"] == false {
                        true => saved.unmerged.or(saved.snapshot.map(|(before, ..)| before)),
                        false => None,
                    };
                    saved.snapshot = Some((snapshot, text(&event["bundle"]), text(&event["sha256"])));
                }
                "decision_request" => {
                    saved.decisions += 1;
                    saved.pending = Some(Pending {
                        request_id: text(&event["request_id"]),
                        call_id: text(&event["call_id"]),
                        request: event["request"].clone(),
                        asked: saved.last,
                        answer: None,
                    });
                }
                "decision_answer" => {
                    if let Some(pending) = &mut saved.pending {
                        pending.answer = Some(event["answer"].clone());
                        saved.instructions.push(answer_text(&pending.request, &event["answer"]));
                    }
                }
                "run_end" => saved.outcome = event["result"]["outcome"].as_str().map(String::from),
                _ => {}
            }
        }
        saved.total_cost += review_costs.values().sum::<f64>();
        Ok(saved)
    }

    /// Add what the logs of killed subagents record. Their parent died before `subagent_end`,
    /// so those costs are not in this log yet.
    pub fn add_unsettled_subagents(&mut self, events: &[Value], run_dir: &Path) {
        let settled: HashSet<_> =
            events.iter().filter(|event| event["type"] == "subagent_end").filter_map(|event| event["number"].as_u64()).collect();
        for event in events.iter().filter(|event| event["type"] == "subagent_start") {
            let Some(number) = event["number"].as_u64() else { continue };
            if settled.contains(&number) {
                continue;
            }
            self.total_cost += logged_cost(run_dir, number);
        }
    }

    fn add_message(&mut self, event: &Value) {
        let message = &event["message"];
        match message["role"].as_str() {
            Some("assistant") => {
                self.turns += 1;
                self.total_cost += message["usage"]["cost"]["total"].as_f64().unwrap_or(0.);
            }
            Some("toolResult") if self.pending.as_ref().is_some_and(|pending| message["toolCallId"] == pending.call_id.as_str()) => {
                self.pending = None
            }
            _ => {}
        }
        if let Some(text) = event["operator"].as_str() {
            self.instructions.push(text.into());
        }
        if let Some(queued) = event["delivers"].as_u64() {
            if (queued as usize) < self.queue.len() {
                self.queue.remove(queued as usize);
            }
        }
        self.push(message.clone());
    }

    pub fn push(&mut self, message: Value) {
        self.conversation.push(message.clone());
        self.messages.push(message);
    }

    /// Tool calls of the last reply that have no result yet.
    pub fn open_calls(&self) -> Vec<Value> {
        let Some(last) = self.messages.iter().rposition(|message| message["role"] == "assistant") else { return vec![] };
        let answered: Vec<_> = self.messages[last + 1..].iter().map(|message| &message["toolCallId"]).collect();
        calls(&self.messages[last]).into_iter().filter(|call| !answered.contains(&&call["id"])).collect()
    }
}

/// What a subagent has spent, as far as its log knows it.
pub fn logged_cost(run_dir: &Path, number: u64) -> f64 {
    let log = std::fs::read(run_dir.join(format!("subagents/{number}/events.jsonl"))).unwrap_or_default();
    Saved::read(&complete_events(&log)).map_or(0., |saved| saved.total_cost)
}

/// Complete events from the bytes of a log. A kill can split its last line.
pub fn complete_events(log: &[u8]) -> Vec<Value> {
    log.split_inclusive(|&byte| byte == b'\n')
        .filter(|line| line.ends_with(b"\n"))
        .filter_map(|line| serde_json::from_slice(line).ok())
        .collect()
}

/// Keep the first message, which is the task, and the last `kept`. Put `inserted` between them.
pub fn shorten(conversation: &mut Vec<Value>, inserted: Vec<Value>, kept: usize) {
    let end = conversation.len().saturating_sub(kept).max(1);
    conversation.splice(1..end, inserted);
}

pub fn calls(message: &Value) -> Vec<Value> {
    message["content"].as_array().into_iter().flatten().filter(|block| block["type"] == "toolCall").cloned().collect()
}

/// Check an answer against the request it is for. Returns it without unknown fields.
pub fn check_answer(pending: &Pending, answer: &Value) -> Result<Value, String> {
    if answer["request_id"] != pending.request_id.as_str() {
        return Err(format!("The open request is {}, not {}", pending.request_id, answer["request_id"]));
    }
    if pending.answer.is_some() {
        return Err(format!("{} is already answered", pending.request_id));
    }
    let options = pending.request["alternatives"].as_array().map_or(0, Vec::len) as u64;
    match &answer["choice"] {
        Value::Null => {}
        choice if choice.as_u64().is_some_and(|choice| (1..=options).contains(&choice)) => {}
        _ => return Err(format!("\"choice\" must be a number from 1 to {options}")),
    }
    let text = answer["text"].as_str().map(str::trim).filter(|text| !text.is_empty());
    if answer["choice"].is_null() && text.is_none() {
        return Err("Give a \"choice\", a \"text\" or both".into());
    }
    Ok(json!({ "request_id": pending.request_id, "choice": answer["choice"], "text": text, "by": answer["by"].as_str() }))
}

pub fn answer_text(request: &Value, answer: &Value) -> String {
    let mut text = format!("Decision on \"{}\":", request["headline"].as_str().unwrap_or_default());
    if let Some(choice) = answer["choice"].as_u64() {
        let label = request["alternatives"][choice as usize - 1]["label"].as_str().unwrap_or_default();
        text += &format!(" choice {choice}, \"{label}\".");
    }
    if let Some(note) = answer["text"].as_str() {
        text += &format!(" {note}");
    }
    text
}

pub fn span(ms: u64) -> String {
    match ms / 60_000 {
        0 => "less than a minute".into(),
        minutes @ 1..=119 => format!("{minutes} min"),
        minutes @ 120..=2879 => format!("{} hours", minutes / 60),
        minutes => format!("{} days", minutes / 1440),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_answer_must_fit_the_open_request() {
        let mut pending = Pending {
            request_id: "r-d1".into(),
            call_id: "c".into(),
            asked: 0,
            answer: None,
            request: json!({ "headline": "Keep?", "alternatives": [{ "label": "Keep" }, { "label": "Delete" }] }),
        };
        let check = |pending: &Pending, answer: Value| check_answer(pending, &answer).is_ok();
        assert!(check(&pending, json!({ "request_id": "r-d1", "choice": 2 })));
        assert!(check(&pending, json!({ "request_id": "r-d1", "text": "Neither. Stop." })));
        assert!(!check(&pending, json!({ "request_id": "r-d2", "choice": 2 })));
        assert!(!check(&pending, json!({ "request_id": "r-d1", "choice": 3 })));
        assert!(!check(&pending, json!({ "request_id": "r-d1", "choice": 0 })));
        assert!(!check(&pending, json!({ "request_id": "r-d1", "text": " " })));
        pending.answer = Some(json!({ "choice": 1 }));
        assert!(!check(&pending, json!({ "request_id": "r-d1", "choice": 2 })));
    }
}

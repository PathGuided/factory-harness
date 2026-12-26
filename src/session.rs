//! The agent loop. It writes every step to the log before it continues, so a
//! killed run can be resumed from the last line.
use crate::control::{Action, Command};
use crate::engine::{hex, Engine};
use crate::log::{now_ms, Log};
use crate::openrouter::{Client, Failure, Model, Offer};
use crate::process::{Group, Identity};
use crate::saved::{answer_text, calls, check_answer, shorten, span, Pending, Queued, Saved};
use crate::tools::{self, failed, Outcome};
use crate::workspace::{Snapshot, Workspace};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::future::Future;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use tokio::sync::mpsc::Receiver;

const MAX_REFUSED_FINISHES: u32 = 8;
const MAX_ATTEMPTS: u32 = 8;
/// Longer waits end the process, which can be resumed later.
const MAX_RETRY_WAIT: Duration = Duration::from_secs(300);
const CHECK_HINT: &str =
    "A check counts only when its exit code is the command's: run it alone or join checks with `&&`, without `;` or pipes.";

pub struct Limits {
    pub budget_usd: f64,
    pub time: Duration,
    pub turns: u64,
    pub decision_wait: Duration,
}

/// Why the current work stopped.
pub enum Stop {
    /// The operator interrupted it, and wants the agent to continue with this message.
    Redirect(Value, String),
    End(End),
}

pub struct End {
    outcome: &'static str,
    reason: Option<String>,
}

fn end<T>(outcome: &'static str, reason: impl Into<String>) -> Result<T, Stop> {
    Err(Stop::End(End { outcome, reason: Some(reason.into()) }))
}

/// A broken engine or log ends the run. It can be resumed.
fn broken(reason: String) -> Stop {
    Stop::End(End { outcome: "error", reason: Some(reason) })
}

pub fn exit_code(outcome: &str) -> i32 {
    match outcome {
        "finished" => 0,
        "blocked" => 3,
        "out-of-budget" => 4,
        "turn-limit" => 5,
        "needs-decision" => 6,
        "provider-unavailable" => 7,
        "cancelled" => 130,
        _ => 2,
    }
}

pub struct Session {
    pub log: Log,
    pub engine: Engine,
    pub client: Client,
    pub model: Model,
    pub offer: Offer,
    pub workspace: Workspace,
    pub identity: Identity,
    pub limits: Limits,
    pub run_dir: PathBuf,
    pub run_id: String,
    pub task: String,
    pub start_commit: String,
    pub system: String,
    pub tools: Vec<Value>,
    pub commands: Receiver<Command>,
    /// False once stdin has closed, because nobody can send commands any more.
    pub listening: bool,
    pub signals: crate::Signals,

    pub messages: Vec<Value>,
    /// Every call of the run, also those that the conversation no longer shows.
    pub call_ids: HashSet<String>,
    pub note_request: Value,
    pub shorten_at: Option<u64>,
    pub instructions: Vec<String>,
    pub queue: Vec<Queued>,
    pub pending: Option<Pending>,
    pub decisions: usize,
    pub snapshot: Option<Snapshot>,
    pub bundle: Option<String>,
    pub earlier_turns: u64,
    pub unrestored_checks: Value,
    pub resume_note: Option<String>,

    pub turns: u64,
    pub cost: f64,
    pub usage: [u64; 4],
    /// The size of the conversation up to the last reply, in tokens.
    pub context: u64,
    pub started: Instant,
    /// Time spent waiting for decisions, which the time limit leaves out.
    pub waited: Duration,
    pub background: Vec<Group>,
    pub refused: u32,
    pub report: String,
}

pub fn system_prompt(cwd: &str, start_text: &str) -> String {
    [
        &format!("You are working alone in {cwd}. Nobody approves your steps, so decide and continue. Messages that start with [operator] come from the person in charge: they change or add to the task."),
        &format!("Your tools are bash, read, edit, write and request_decision. Use read, edit and write for files in that directory and bash for anything else. Each command starts in a fresh shell in that directory. Set timeout_s for slow commands, and redirect the output of anything you leave running in the background. Exit codes are reported for you. {CHECK_HINT}"),
        "A reply without a tool call ends the task.",
        "Implement the spec you are given. Leave your changes uncommitted in the working tree; they are compared with the starting commit. When the work is done and checked, reply with a short report: what changed, which checks you ran and their results, any decision you made that the spec left open, and anything incomplete.",
        start_text,
    ].into_iter().filter(|part| !part.is_empty()).collect::<Vec<_>>().join("\n\n")
}

impl Session {
    /// Put the task in a new conversation.
    pub fn open(&mut self, task: &str) -> Result<(), String> {
        self.say(task).map_err(|_| "Cannot write the event log.".into())
    }

    /// Run until something ends the run, and return the result.
    pub async fn run(mut self) -> Value {
        self.context = estimate(&self.messages[..self.last_reply_end()]);
        let stop = loop {
            if self.shorten_at.is_none() {
                if let Err(stop) = self.plan_shortening(0) {
                    break stop;
                }
            }
            match self.turn().await {
                Ok(()) => {}
                Err(Stop::Redirect(id, text)) => {
                    let delivered = self.close_calls("Stopped by the operator.").and_then(|()| self.instruct(id, text, None));
                    if let Err(stop) = delivered {
                        break stop;
                    }
                }
                Err(stop) => break stop,
            }
        };
        let Stop::End(end) = stop else { unreachable!("only `close_calls` and `instruct` failures reach this") };
        self.finish_run(end).await
    }

    async fn turn(&mut self) -> Result<(), Stop> {
        self.continue_saved().await?;
        self.deliver_steers()?;
        self.check_limits()?;

        if self.context_now() >= self.shorten_at.unwrap_or(u64::MAX) {
            self.shorten(false).await?;
            self.deliver_steers()?;
            self.check_limits()?;
        }

        self.turns += 1;
        self.engine("turnStart", json!(null))?;
        let mut answer = self.ask(self.messages.clone(), true).await?;
        if let Err(reason) = &answer {
            if self.engine("tooLong", json!(reason))? == true && self.shorten(true).await? {
                self.deliver_steers()?;
                answer = self.ask(self.messages.clone(), true).await?;
            }
        }
        let mut reply = answer.or_else(|reason| end("provider-unavailable", reason))?;
        self.rename_repeated_calls(&mut reply);
        self.message(reply.clone(), json!({}))?;
        self.engine("messageEnd", reply.clone())?;
        if calls(&reply).is_empty() {
            self.try_finish(&reply)?;
        } else {
            self.run_calls(&reply).await?;
        }
        self.engine("turnEnd", json!(null))?;
        self.save_files();
        Ok(())
    }

    // Commands from the operator ------------------------------------------------

    /// Wait for `work` while accepting commands. An interruption drops `work`,
    /// which closes its connection or kills its processes.
    async fn attend<T>(&mut self, work: impl Future<Output = T>) -> Result<T, Stop> {
        tokio::pin!(work);
        loop {
            let left = self.time_left();
            tokio::select! {
                biased;
                signal = self.signals.next() => return end("cancelled", format!("The run received {signal}.")),
                command = self.commands.recv(), if self.listening => match command {
                    Some(command) => self.handle(command, None).map(|_| ())?,
                    None => self.listening = false,
                },
                result = &mut work => return Ok(result),
                _ = tokio::time::sleep(left) => return end("out-of-budget", self.time_reason()),
            }
        }
    }

    fn drain_commands(&mut self) -> Result<(), Stop> {
        while let Ok(command) = self.commands.try_recv() {
            self.handle(command, None)?;
        }
        Ok(())
    }

    /// Record a command, then confirm it. Returns an answer to the open request.
    fn handle(&mut self, command: Command, open: Option<&Pending>) -> Result<Option<Value>, Stop> {
        let mut answer = None;
        let mut stop = None;
        let mut data = json!({});
        let outcome = command.action.and_then(|action| {
            let record = |queued: bool, text: &str| json!({ "command": command.name, "id": command.id, "message": text, "queued": queued });
            match action {
                Action::Steer(text) | Action::FollowUp(text) => {
                    let follow_up = command.name == "follow_up";
                    self.log.event("command", record(true, &text))?;
                    self.queue.push(Queued { id: command.id.clone(), text, follow_up });
                }
                Action::Abort(text) => {
                    self.log.event("command", record(false, text.as_deref().unwrap_or("")))?;
                    stop = Some(match text {
                        Some(text) => Stop::Redirect(command.id.clone(), text),
                        None => Stop::End(End { outcome: "cancelled", reason: Some("The operator stopped the run.".into()) }),
                    });
                }
                Action::Answer(value) => {
                    let checked = check_answer(open.ok_or("No decision request is open")?, &value)?;
                    self.log.event("decision_answer", json!({ "request_id": checked["request_id"], "answer": checked }))?;
                    self.log.sync();
                    answer = Some(checked);
                }
                Action::GetState => {
                    data = json!({ "state": {
                    "status": if open.is_some() { "waiting-for-decision" } else { "working" },
                    "request_id": open.map(|pending| &pending.request_id),
                    "turns": self.turns, "cost_usd": self.cost, "context_tokens": self.context,
                    "queued": self.queue.iter().map(|queued| &queued.id).collect::<Vec<_>>(),
                } })
                }
            }
            Ok(())
        });
        let mut response = json!({ "command": command.name, "id": command.id, "success": outcome.is_ok(), "error": outcome.err() });
        response.as_object_mut().expect("an object").append(data.as_object_mut().expect("an object"));
        self.log.event("response", response).map_err(broken)?;
        stop.map_or(Ok(answer), Err)
    }

    fn deliver_steers(&mut self) -> Result<(), Stop> {
        self.drain_commands()?;
        while let Some(index) = self.queue.iter().position(|queued| !queued.follow_up) {
            self.deliver(index)?;
        }
        Ok(())
    }

    fn deliver(&mut self, index: usize) -> Result<(), Stop> {
        let queued = self.queue.remove(index);
        self.instruct(queued.id, queued.text, Some(index))
    }

    fn instruct(&mut self, id: Value, text: String, queued: Option<usize>) -> Result<(), Stop> {
        let message = json!({ "role": "user", "content": format!("[operator] {text}"), "timestamp": now_ms() });
        self.instructions.push(text.clone());
        self.message(message, json!({ "operator": text, "command_id": id, "delivers": queued }))
    }

    // The conversation -----------------------------------------------------------

    fn message(&mut self, message: Value, mut fields: Value) -> Result<(), Stop> {
        fields["message"] = message.clone();
        self.log.event("message", fields).map_err(broken)?;
        self.messages.push(message);
        Ok(())
    }

    /// Some providers number calls per reply. Results are matched to calls by ID.
    fn rename_repeated_calls(&mut self, reply: &mut Value) {
        for block in reply["content"].as_array_mut().into_iter().flatten().filter(|block| block["type"] == "toolCall") {
            if !self.call_ids.insert(block["id"].as_str().unwrap_or_default().into()) {
                let id = format!("call_{}", crate::engine::uuid());
                block["id"] = json!(id);
                self.call_ids.insert(id);
            }
        }
    }

    fn say(&mut self, text: &str) -> Result<(), Stop> {
        self.message(json!({ "role": "user", "content": text, "timestamp": now_ms() }), json!({}))
    }

    fn result(&mut self, call: &Value, content: Value, is_error: bool, exit_code: Option<i32>) -> Result<(), Stop> {
        let mut message = json!({
            "role": "toolResult", "toolCallId": call["id"], "toolName": call["name"], "content": content, "isError": is_error, "timestamp": now_ms(),
        });
        if let Some(code) = exit_code {
            message["details"] = json!({ "exitCode": code });
        }
        self.message(message, json!({}))
    }

    fn engine(&mut self, name: &str, input: Value) -> Result<Value, Stop> {
        let result = self.engine.call(name, &input);
        let seen = self.engine.call("drain", &Value::Null).map_err(broken)?;
        for delivery in seen["deliveries"].as_array().into_iter().flatten() {
            self.log.event("rules", delivery.clone()).map_err(broken)?;
        }
        for warning in seen["warnings"].as_array().into_iter().flatten() {
            self.log.event("warning", json!({ "message": warning })).map_err(broken)?;
        }
        result.map_err(broken)
    }

    // Limits ---------------------------------------------------------------------

    fn time_left(&self) -> Duration {
        (self.limits.time + self.waited).saturating_sub(self.started.elapsed())
    }

    fn time_reason(&self) -> String {
        format!("Time limit of {} minutes reached.", self.limits.time.as_secs() / 60)
    }

    fn check_limits(&self) -> Result<(), Stop> {
        if self.time_left().is_zero() {
            return end("out-of-budget", self.time_reason());
        }
        if self.cost >= self.limits.budget_usd {
            return end("out-of-budget", format!("Spending limit of ${:.2} reached.", self.limits.budget_usd));
        }
        if self.turns >= self.limits.turns {
            return end("turn-limit", format!("Turn limit of {} reached.", self.limits.turns));
        }
        Ok(())
    }

    // The model ------------------------------------------------------------------

    /// Send `messages`. The inner error says why the provider gave no reply.
    async fn ask(&mut self, messages: Vec<Value>, show: bool) -> Result<Result<Value, String>, Stop> {
        let mut attempt = 1;
        loop {
            // The request must not borrow the session, which handles commands meanwhile.
            let (client, model, offer) = (self.client.clone(), self.model.clone(), self.offer.clone());
            let (system, messages, tools) = (self.system.clone(), messages.clone(), self.tools.clone());
            let (sender, mut deltas) = tokio::sync::mpsc::unbounded_channel::<(String, String)>();
            let work = async move {
                client
                    .complete(&model, &offer, &system, &messages, &tools, |kind, text| {
                        let _ = sender.send((kind.into(), text.into()));
                    })
                    .await
            };
            tokio::pin!(work);
            let reply = loop {
                // Show text between commands without giving the request access to the log.
                let step = async {
                    tokio::select! {
                        Some(delta) = deltas.recv() => Err(delta),
                        reply = &mut work => Ok(reply),
                    }
                };
                match self.attend(step).await? {
                    Ok(reply) => break reply,
                    Err((kind, text)) if show => self.log.delta(&kind, &text),
                    Err(_) => {}
                }
            };
            while let Ok((kind, text)) = deltas.try_recv() {
                if show {
                    self.log.delta(&kind, &text);
                }
            }
            let Failure { reason, retry, after, pin_mismatch } = match reply {
                Ok(reply) => {
                    self.count(&reply);
                    return Ok(Ok(reply));
                }
                Err(failure) => failure,
            };
            // Even an optional compaction note must respect the provider pin.
            if pin_mismatch {
                return end("provider-unavailable", reason);
            }
            let wait = after.unwrap_or(Duration::from_secs(1 << attempt.min(6)));
            if !retry || attempt >= MAX_ATTEMPTS || wait > MAX_RETRY_WAIT {
                return Ok(Err(reason));
            }
            self.log.event("retry", json!({ "attempt": attempt, "reason": reason, "wait_ms": wait.as_millis() as u64 })).map_err(broken)?;
            self.attend(tokio::time::sleep(wait)).await?;
            attempt += 1;
        }
    }

    fn count(&mut self, reply: &Value) {
        let usage = &reply["usage"];
        for (total, key) in self.usage.iter_mut().zip(["input", "output", "cacheRead", "cacheWrite"]) {
            *total += usage[key].as_u64().unwrap_or(0);
        }
        self.cost += usage["cost"]["total"].as_f64().unwrap_or(0.);
        self.context = usage["totalTokens"].as_u64().unwrap_or(0);
    }

    // Long conversations -----------------------------------------------------------

    fn last_reply_end(&self) -> usize {
        self.messages.iter().rposition(|message| message["role"] == "assistant").map_or(0, |last| last + 1)
    }

    /// The provider reports the size with each reply. What came after it is estimated.
    fn context_now(&self) -> u64 {
        self.context + estimate(&self.messages[self.last_reply_end()..])
    }

    fn plan_shortening(&mut self, tokens: u64) -> Result<(), Stop> {
        let at = self.engine("shortenAt", json!({ "window": self.offer.context, "tokens": tokens }))?;
        self.shorten_at = Some(at.as_u64().unwrap_or(u64::MAX));
        Ok(())
    }

    /// Replace older steps with a record of them, which Modulator writes. Returns whether anything went.
    async fn shorten(&mut self, refused: bool) -> Result<bool, Stop> {
        let (before, cost) = (self.context_now(), self.cost);
        let mut note = String::new();
        // Without a reply there is nothing to note. After a refusal there is no room to ask.
        if !refused && self.last_reply_end() > 0 {
            let mut messages = self.messages.clone();
            messages.push(json!({ "role": "user", "content": self.note_request, "timestamp": now_ms() }));
            let context = self.context;
            // The record is useful without the note.
            if let Ok(reply) = self.ask(messages, false).await? {
                note = text_of(&reply);
            }
            self.context = context;
        }
        // A refusal shows that the real limit is lower than this conversation.
        let window = match self.offer.context {
            known if refused => {
                if known == 0 {
                    before
                } else {
                    known.min(before)
                }
            }
            known => known,
        };
        let result = self.engine(
            "shorten",
            json!({
                "messages": self.messages, "window": window, "note": note, "cwd": self.workspace.root, "startCommit": self.start_commit,
            }),
        )?;
        let shortened = !result.is_null();
        if shortened {
            let inserted = result["inserted"].as_array().cloned().unwrap_or_default();
            shorten(&mut self.messages, inserted, result["kept"].as_u64().unwrap_or(0) as usize);
            self.context = result["tokens"].as_u64().unwrap_or(0);
        }
        let after = self.context_now();
        self.log
            .event(
                "compaction",
                json!({
                    "reason": if refused { "refused" } else { "threshold" }, "shortened": shortened,
                    "tokens_before": before, "tokens_after": after, "steps": result["steps"], "left_out": result["leftOut"],
                    "note": note, "cost_usd": self.cost - cost, "inserted": result["inserted"], "kept": result["kept"],
                }),
            )
            .map_err(broken)?;
        self.plan_shortening(after)?;
        Ok(shortened)
    }

    // Tools ----------------------------------------------------------------------

    async fn run_calls(&mut self, reply: &Value) -> Result<(), Stop> {
        let cut_off = reply["stopReason"] == "length";
        let mut calls = calls(reply);
        // Asking last lets the other calls finish before the wait.
        calls.sort_by_key(|call| call["name"] == "request_decision");
        let last = calls.len() - 1;
        for (index, call) in calls.iter().enumerate() {
            let (mut content, is_error, exit_code) = self.run_call(call, cut_off).await?;
            if index == last {
                content.as_array_mut().expect("content blocks").push(json!({ "type": "text", "text": self.status() }));
            }
            self.result(call, content, is_error, exit_code)?;
        }
        Ok(())
    }

    fn status(&self) -> String {
        let minutes = (self.started.elapsed() - self.waited).as_secs() / 60;
        let window = if self.offer.context > 0 { format!(" of {}", self.offer.context) } else { String::new() };
        format!(
            "[harness] turn {} | context {}{window} tokens | ${:.2} of ${:.2} | {minutes} of {} min",
            self.earlier_turns + self.turns,
            self.context,
            self.cost,
            self.limits.budget_usd,
            self.limits.time.as_secs() / 60
        )
    }

    async fn run_call(&mut self, call: &Value, cut_off: bool) -> Result<(Value, bool, Option<i32>), Stop> {
        let blocks = |text: &str| json!([{ "type": "text", "text": text }]);
        let reject = |text: &str| Ok((blocks(text), true, None));
        if cut_off {
            return reject("Your reply was cut off, so this call was not run. Send it again in smaller parts.");
        }
        if call["damaged"] == true {
            return reject("The arguments were not a valid JSON object, so this call was not run.");
        }
        let name = call["name"].as_str().unwrap_or("").to_string();
        let mut input = call["arguments"].clone();
        if name == "request_decision" {
            let Outcome { text, is_error } = self.decide(call, input).await?;
            return Ok((blocks(&text), is_error, None));
        }
        if name != "bash" && !tools::FILE_TOOLS.contains(&name.as_str()) {
            return reject(&format!("There is no tool named {name}."));
        }
        if name == "bash" && input["command"].as_str().is_none_or(|command| command.trim().is_empty()) {
            return reject("Not run. Call bash with a non-empty \"command\" string.");
        }

        let checked = self.engine("toolCall", json!({ "toolCallId": call["id"], "toolName": name, "input": input }))?;
        if let Some(reason) = checked["blocked"].as_str() {
            return reject(reason);
        }
        input = checked["input"].clone();
        self.log.event("tool_start", json!({ "call_id": call["id"], "tool": name })).map_err(broken)?;

        let mut event = json!({ "toolCallId": call["id"], "toolName": name, "input": input });
        let mut exit_code = None;
        let (text, is_error) = if name == "bash" {
            let script = input["command"].as_str().unwrap_or("").to_string();
            let timeout = input["timeout_s"].as_f64().map_or(120, |seconds| seconds.clamp(1., 86400.) as u64);
            let run = self.attend(tools::bash(self.identity, self.workspace.root.clone(), script, timeout)).await?;
            self.background.extend(run.background);
            self.background.retain(Group::alive);
            exit_code = run.exit_code;
            event["exitCode"] = json!(run.exit_code);
            event["timedOut"] = json!(run.timed_out);
            event["cancelled"] = json!(false);
            event["details"] = json!({ "truncation": { "truncated": run.truncated } });
            (run.text, run.exit_code != Some(0))
        } else {
            let run = tools::file_tool(self.identity, &self.workspace.root, &self.run_dir.join("scratch"), &name, &input);
            (run.text, run.is_error)
        };
        event["content"] = blocks(&text);
        event["isError"] = json!(is_error);
        let mut content = self.engine("toolResult", event)?["content"].clone();
        // Added last, so rules see only what the command printed.
        if exit_code == Some(0) {
            content.as_array_mut().expect("content blocks").push(json!({ "type": "text", "text": "Exit code 0" }));
        }
        Ok((content, is_error, exit_code))
    }

    /// Give every call of an interrupted reply a result, as the API requires.
    fn close_calls(&mut self, why: &str) -> Result<(), Stop> {
        let Some(last) = self.messages.iter().rposition(|message| message["role"] == "assistant") else { return Ok(()) };
        for call in calls(&self.messages[last]) {
            if self.messages[last + 1..].iter().any(|message| message["toolCallId"] == call["id"]) {
                continue;
            }
            let asked = self.pending.take_if(|pending| call["id"] == pending.call_id.as_str()).is_some();
            let state = if asked {
                "The request has no answer. Do not assume one."
            } else {
                "This call may have run partly or not at all. Check the current state before you repeat it."
            };
            self.result(&call, json!([{ "type": "text", "text": format!("{why} {state}") }]), true, None)?;
        }
        Ok(())
    }

    /// After `resume`: give the open request its answer, then say what changed meanwhile.
    async fn continue_saved(&mut self) -> Result<(), Stop> {
        if let Some(pending) = self.pending.clone() {
            let answer = match pending.answer.clone() {
                Some(answer) => answer,
                None => self.wait(&pending).await?,
            };
            let text = self.answered(&pending, &answer);
            let call = json!({ "id": pending.call_id, "name": "request_decision" });
            self.pending = None;
            self.result(&call, json!([{ "type": "text", "text": text }]), false, None)?;
        }
        match self.resume_note.take() {
            Some(note) => self.say(&note),
            None => Ok(()),
        }
    }

    // Decisions ------------------------------------------------------------------

    async fn decide(&mut self, call: &Value, mut request: Value) -> Result<Outcome, Stop> {
        request["version"] = json!(1);
        let findings = self.engine("checkDecision", request.clone())?;
        let errors: Vec<_> = findings
            .as_array()
            .into_iter()
            .flatten()
            .filter(|finding| finding["severity"] == "error")
            .map(|finding| format!("- {}: {}", finding["field"].as_str().unwrap_or(""), finding["message"].as_str().unwrap_or("")))
            .collect();
        if !errors.is_empty() {
            return Ok(failed(format!("Not sent. The operator could not use this request yet:\n{}", errors.join("\n"))));
        }
        let needless =
            request["stop_class"] == "not_actually_stuck" || (request["stop_class"] == "decision" && request["authority"].is_null());
        if needless {
            self.log.event("decision_returned", json!({ "request": request })).map_err(broken)?;
            return Ok(failed("Not sent. This names no authority that you lack, so it is yours to decide. Choose the option you recommend, continue, and name the choice and the reason in your final report."));
        }
        self.decisions += 1;
        let pending = Pending {
            request_id: format!("{}-d{}", self.run_id, self.decisions),
            call_id: call["id"].as_str().unwrap_or("").into(),
            request,
            asked: now_ms(),
            answer: None,
        };
        self.log
            .event(
                "decision_request",
                json!({
                    "request_id": pending.request_id, "call_id": pending.call_id, "request": pending.request,
                }),
            )
            .map_err(broken)?;
        self.pending = Some(pending.clone());
        let answer = self.wait(&pending).await?;
        let text = self.answered(&pending, &answer);
        self.pending = None;
        Ok(Outcome { text, is_error: false })
    }

    /// Wait for the operator. Silence ends the process, and is never an answer.
    async fn wait(&mut self, pending: &Pending) -> Result<Value, Stop> {
        self.save_files();
        let began = Instant::now();
        let unload = || end("needs-decision", format!("No answer to {} yet.", pending.request_id));
        if !self.listening {
            return unload();
        }
        let deadline = tokio::time::Instant::now() + self.limits.decision_wait;
        self.log
            .event(
                "decision_wait",
                json!({
                    "request_id": pending.request_id, "until": now_ms() + self.limits.decision_wait.as_millis() as u64,
                }),
            )
            .map_err(broken)?;
        self.log.sync();
        let result = loop {
            tokio::select! {
                biased;
                signal = self.signals.next() => break end("cancelled", format!("The run received {signal}.")),
                command = self.commands.recv() => match command {
                    Some(command) => match self.handle(command, Some(pending)) {
                        Ok(Some(answer)) => break Ok(answer),
                        Ok(None) => {}
                        Err(stop) => break Err(stop),
                    },
                    None => { self.listening = false; break unload(); }
                },
                _ = tokio::time::sleep_until(deadline) => break unload(),
            }
        };
        self.waited += began.elapsed();
        result
    }

    fn answered(&mut self, pending: &Pending, answer: &Value) -> String {
        let text = answer_text(&pending.request, answer);
        if !self.instructions.contains(&text) {
            self.instructions.push(text.clone());
        }
        let by = answer["by"].as_str().unwrap_or("the operator");
        format!("[operator] {text}\n\nAnswered by {by}, {} after you asked. Check that what you described is still true before you act. The answer covers this request only.", span(now_ms().saturating_sub(pending.asked)))
    }

    // Finishing ------------------------------------------------------------------

    /// End the run if the work passes Modulator's finish checks. Otherwise say why not.
    fn try_finish(&mut self, reply: &Value) -> Result<(), Stop> {
        self.report = text_of(reply);
        self.drain_commands()?;
        // A new instruction arrived while the agent wrote its report.
        if self.queue.iter().any(|queued| !queued.follow_up) {
            return Ok(());
        }
        if reply["stopReason"] == "length" {
            return self.refuse("Your reply was cut off. Continue.");
        }
        if self.report.is_empty() {
            return self.refuse("Your reply was empty. Continue, or reply with your final report.");
        }
        if self.workspace.head().map_err(broken)? != self.start_commit {
            let text = format!(
                "HEAD moved from the starting commit. Run `git reset --soft {}` so your changes are uncommitted, then finish.",
                self.start_commit
            );
            return self.refuse(&text);
        }
        if self.workspace.clean().map_err(broken)? {
            return end("blocked", "The model finished without changing anything.");
        }

        let requirements = std::iter::once(self.task.clone())
            .chain(self.instructions.iter().map(|text| format!("Later instruction: {text}")))
            .collect::<Vec<_>>()
            .join("\n\n");
        let attempt =
            self.engine("finish", json!({ "brief": self.report.chars().take(4000).collect::<String>(), "requirements": requirements }))?;
        let reason = attempt["reason"].as_str().unwrap_or("A finish check failed.").to_string();
        if attempt["stopped"] == true {
            return end("blocked", reason);
        }
        if attempt["refused"] == true {
            return self.refuse(&format!("{reason}\n{CHECK_HINT}"));
        }
        // Modulator refuses once per problem and then accepts. An unattended run must
        // not report an ignored check as success.
        let open: Vec<_> = attempt["openGates"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        if !open.is_empty() {
            return end("blocked", format!("Finish checks still open: {}.", open.join(", ")));
        }
        if !self.queue.is_empty() {
            self.refused = 0;
            return self.deliver(0);
        }
        Err(Stop::End(End { outcome: "finished", reason: None }))
    }

    fn refuse(&mut self, text: &str) -> Result<(), Stop> {
        self.refused += 1;
        if self.refused >= MAX_REFUSED_FINISHES {
            return end("blocked", text);
        }
        self.say(text)
    }

    // Checkpoints ----------------------------------------------------------------

    /// Copy the changed files to the run folder. Returns why it could not.
    fn save_files(&mut self) -> Option<String> {
        let mut save = || -> Result<(), String> {
            let snapshot = self.workspace.snapshot(self.snapshot.as_ref())?;
            if self.snapshot.as_ref() != Some(&snapshot) {
                let bytes = self.workspace.bundle(&self.start_commit)?;
                let name = format!("files-{}.bundle", &snapshot.commit[..12]);
                let path = self.run_dir.join(&name);
                std::fs::write(&path, &bytes)
                    .and_then(|()| std::fs::File::open(&path)?.sync_all())
                    .map_err(|error| format!("Cannot write {name}: {error}"))?;
                // The log names the new file before the old one goes, so one is always valid.
                self.log.event("snapshot", json!({
                    "head": snapshot.head, "tree": snapshot.tree, "commit": snapshot.commit, "bundle": name, "sha256": hex(&Sha256::digest(&bytes)),
                }))?;
                if let Some(old) = self.bundle.replace(name).filter(|old| Some(old) != self.bundle.as_ref()) {
                    let _ = std::fs::remove_file(self.run_dir.join(old));
                }
                self.snapshot = Some(snapshot);
            }
            Ok(())
        };
        let problem = save().err();
        if let Some(problem) = &problem {
            let _ = self.log.event("warning", json!({ "message": format!("The files were not saved. {problem}") }));
        }
        self.log.sync();
        problem
    }

    async fn finish_run(mut self, end: End) -> Value {
        let End { outcome, reason } = end;
        self.background.clear();
        if let Some(kind) = match outcome {
            "cancelled" => Some("cancelled"),
            "out-of-budget" => Some("timeout"),
            _ => None,
        } {
            let _ = self.engine("cancel", json!({ "kind": kind, "reason": reason }));
        }
        let unsaved = self.save_files();
        let [input, output, cache_read, cache_write] = self.usage;
        let mut result = json!({
            "outcome": outcome, "reason": reason, "report": self.report,
            // Until the harness has an isolated review.
            "reviewed": false,
            "turns": self.turns, "cost_usd": self.cost,
            "usage": { "input": input, "output": output, "cache_read": cache_read, "cache_write": cache_write },
            "model": self.model.id, "run_id": self.run_id, "run_dir": self.run_dir, "start_commit": self.start_commit,
            "snapshot": self.snapshot.as_ref().map(|snapshot| &snapshot.commit),
            "resumable": unsaved.is_none(),
            "undelivered": self.queue.iter().map(|queued| json!({ "id": queued.id, "message": queued.text })).collect::<Vec<_>>(),
        });
        if let Some(pending) = &self.pending {
            result["decision"] = json!({ "request_id": pending.request_id, "request": pending.request });
        }
        if self.unrestored_checks.as_array().is_some_and(|checks| !checks.is_empty()) {
            result["unrestored_checks"] = self.unrestored_checks.clone();
        }
        if let Err(problem) = self.log.event("run_end", json!({ "result": result })) {
            crate::note(&problem);
        }
        self.log.close();
        result
    }
}

fn text_of(reply: &Value) -> String {
    let blocks = reply["content"].as_array().into_iter().flatten().filter(|block| block["type"] == "text");
    blocks.filter_map(|block| block["text"].as_str()).collect::<Vec<_>>().join("\n").trim().to_string()
}

/// Tokens, from the size of the text. Too many rather than too few.
fn estimate(messages: &[Value]) -> u64 {
    messages.iter().map(|message| message["content"].to_string().len() as u64).sum::<u64>() / 3
}

/// Results for the calls that a dead process left open. The open decision stays open.
pub fn interrupted_results(saved: &Saved) -> Vec<Value> {
    saved.open_calls().into_iter().filter(|call| saved.pending.as_ref().is_none_or(|pending| call["id"] != pending.call_id.as_str())).map(|call| {
        let started = saved.started_calls.iter().any(|id| call["id"] == id.as_str());
        let text = if started {
            "The harness stopped while this ran, so its result is unknown. It may have run partly. Check the current state before you repeat it."
        } else {
            "Not run. The harness stopped first."
        };
        json!({
            "role": "toolResult", "toolCallId": call["id"], "toolName": call["name"], "isError": true, "timestamp": now_ms(),
            "content": [{ "type": "text", "text": text }],
        })
    }).collect()
}

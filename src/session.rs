//! The agent loop. It writes every step to the log before it continues, so a
//! killed run can be resumed from the last line.
use crate::checks::Checks;
use crate::control::{Action, Command};
use crate::engine::{hex, Engine};
use crate::existing_tests::ExistingTests;
use crate::log::{now_ms, Log};
use crate::openrouter::{Client, Failure, Model, Offer};
use crate::process::{Group, Identity};
use crate::saved::{answer_text, calls, check_answer, shorten, span, Pending, Queued, Saved};
use crate::second_look::SecondLook;
use crate::steps::Steps;
use crate::tools::{self, failed, Outcome};
use crate::witness::Witness;
use crate::workspace::{Snapshot, Workspace};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::future::Future;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::time::{Duration, Instant};
use tokio::sync::mpsc::Receiver;

const MAX_REFUSED_FINISHES: u32 = 8;
const MAX_ATTEMPTS: u32 = 8;
/// Modulator starts a new session on resume. Keep its review limit across processes
/// (two by default, or three when `--second-look` is configured).
const DEFAULT_MAX_REVIEWS: u64 = 2;
/// Why Modulator skips a review after the session's review limit is reached.
const NO_REVIEW_LEFT: [&str; 2] =
    ["the limit on automatic reviews for this session was reached", "the last review attempt did not complete"];
/// Longer waits end the process, which can be resumed later.
const MAX_RETRY_WAIT: Duration = Duration::from_secs(300);
const CHECK_HINT: &str =
    "A check counts only when its exit code is the command's: run it alone or join checks with `&&`, without `;` or pipes.";

pub struct Limits {
    pub budget_usd: f64,
    pub decision_wait: Option<Duration>,
    /// How many parts of the work the agent may give away at once.
    pub subagents: usize,
    /// The checkout of the run that started this one for a part of its work.
    pub part_of: Option<PathBuf>,
    /// This run is a witness, and saves its probes in that folder.
    pub probes: Option<PathBuf>,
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

impl End {
    pub fn is_limit(&self) -> bool {
        self.outcome == "out-of-budget"
    }

    pub fn why(self) -> String {
        self.reason.unwrap_or_default()
    }
}

pub fn end<T>(outcome: &'static str, reason: impl Into<String>) -> Result<T, Stop> {
    Err(Stop::End(End { outcome, reason: Some(reason.into()) }))
}

/// A broken engine or log ends the run. It can be resumed.
pub fn broken(reason: String) -> Stop {
    Stop::End(End { outcome: "error", reason: Some(reason) })
}

pub fn exit_code(outcome: &str) -> i32 {
    match outcome {
        "finished" => 0,
        "blocked" => 3,
        "out-of-budget" => 4,
        "needs-decision" => 6,
        "provider-unavailable" => 7,
        "cancelled" => 130,
        _ => 2,
    }
}

/// One conversation with a model: the builder's, or a reviewer's while it checks the work.
pub struct Agent {
    /// The number of the review. The builder has none.
    pub review: Option<u64>,
    pub engine: Engine,
    pub model: Model,
    pub offer: Offer,
    /// Where its commands run.
    pub root: PathBuf,
    /// Long outputs that it can read.
    pub scratch: PathBuf,
    /// Persistent git-clean directory where the builder can write/run probes and baselines.
    pub workbench: Option<PathBuf>,
    pub system: String,
    pub tools: Vec<Value>,
    pub messages: Vec<Value>,
    /// Every call of the run, also those that the conversation no longer shows.
    pub call_ids: HashSet<String>,
    pub note_request: Value,
    pub shorten_at: Option<u64>,
    /// The size of the conversation up to the last reply, in tokens.
    pub context: u64,
    pub earlier_turns: u64,
    pub turns: u64,
    pub refused: u32,
    /// How a reviewer judged the work.
    pub verdict: Option<Value>,
}

pub struct Session {
    pub log: Log,
    pub client: Client,
    /// The one at work.
    pub agent: Agent,
    pub review_model: Model,
    /// Whether the finished work is reviewed.
    pub self_review: bool,
    pub review_offer: Offer,
    pub witness: Option<Witness>,
    pub second_look: Option<SecondLook>,
    pub checks: Option<Checks>,
    pub existing_tests: Option<ExistingTests>,
    pub steps: Option<Steps>,
    pub stacks: Vec<String>,
    pub workspace: Workspace,
    pub identity: Identity,
    pub limits: Limits,
    pub run_dir: PathBuf,
    pub run_id: String,
    pub task: String,
    pub start_commit: String,
    pub commands: Receiver<Command>,
    /// False once stdin has closed, because nobody can send commands any more.
    pub listening: bool,
    pub signals: crate::Signals,

    pub instructions: Vec<String>,
    pub queue: Vec<Queued>,
    pub pending: Option<Pending>,
    pub decisions: usize,
    pub snapshot: Option<Snapshot>,
    pub bundle: Option<String>,
    pub unrestored_checks: Value,
    pub resume_note: Option<String>,
    pub reviews: u64,
    pub subagents: u64,
    /// Whether another run started this one for a part of its work.
    pub is_part: bool,
    /// The files in the last review copy, including when a finding was rejected.
    pub review_snapshot: Option<Snapshot>,
    /// What the last finish attempt says about reviews: `reviewed`, `findings` and `rejectedFindings`.
    pub review: Value,

    /// What earlier processes of this run spent.
    pub earlier_cost: f64,
    pub cost: f64,
    pub usage: [u64; 4],
    pub started: Instant,
    /// Time spent waiting for decisions, excluded from the status line’s elapsed minutes.
    pub waited: Duration,
    pub background: Vec<Group>,
    /// The last five commands of the agent and its reviewers that were killed at their time limit, which is in seconds.
    /// A resumed run starts without them, so a reviewer may wait for one again.
    pub killed: Vec<(String, u64)>,
    pub report: String,
}

pub fn system_prompt(cwd: &str, start_text: &str, subagents: bool, is_part: bool, workbench: Option<&Path>) -> String {
    let (who, tools, end, report) = if is_part {
        (
            "You are one of several agents that work on parts of a task. Nobody will answer questions, so decide and continue.",
            "bash, read, edit and write",
            "ends your part",
            "Do the part you are given. If it needs an authority that you lack, such as deploying or deleting data that someone may need, leave that out and say so. If the task says that a document decides what you must build, and you have searched and cannot find it, do not guess what it says: leave out what depends on it, and name the document in your report. Files that Git ignores, such as installed dependencies, are not in this copy. Change only this copy and your workbench if provided. Leave your changes uncommitted in the working tree; they are merged with the other parts. When your part is done and checked, reply with a short report for the main agent: what you found or changed, which checks you ran and their results, and anything incomplete.",
        )
    } else {
        (
            "Nobody approves your steps, so decide and continue. Messages that start with [operator] come from the person in charge: they change or add to the task.",
            if subagents { "bash, read, edit, write, delegate and request_decision" } else { "bash, read, edit, write and request_decision" },
            "ends the task",
            "Implement the spec you are given. Leave your changes uncommitted in the working tree; they are compared with the starting commit. When the work is done and checked, reply with a short report: what changed, which checks you ran and their results, any decision you made that the spec left open, and anything incomplete.",
        )
    };
    let files = match workbench {
        Some(path) => format!(
            "Use read, edit and write in the checkout and in your persistent workbench at {}. Keep reusable probes and baselines there. Use absolute paths for workbench files. In bash, WORKBENCH and MODULATOR_WORKBENCH point to that directory.",
            path.display()
        ),
        None => "Use read, edit and write for files in that directory and bash for anything else.".into(),
    };
    [
        &format!("You are working alone in {cwd}. {who}"),
        &format!("Your tools are {tools}. {files} Each command starts in a fresh shell in the checkout. Set timeout_s for slow commands, and redirect the output of anything you leave running in the background. Exit codes are reported for you. {CHECK_HINT}"),
        &format!("A reply without a tool call {end}."),
        report,
        start_text,
    ].into_iter().filter(|part| !part.is_empty()).collect::<Vec<_>>().join("\n\n")
}

/// Keep the record small even when a probe has produced a large directory.
fn workbench_listing(path: &Path) -> Option<String> {
    let entries = std::fs::read_dir(path).ok()?;
    let mut names = Vec::new();
    let mut remaining = 1024;
    for entry in entries.take(20).flatten() {
        let name = json!(entry.file_name().to_string_lossy()).to_string();
        if name.len() > remaining {
            break;
        }
        remaining -= name.len();
        names.push(name);
    }
    names.sort();
    (!names.is_empty()).then(|| format!("[harness] Workbench entries (partial listing, names only): {}", names.join(", ")))
}

fn review_prompt(cwd: &str, instructions: &str, start_text: &str) -> String {
    [
        &format!("You are working alone in {cwd}. Nobody will answer questions, so decide and continue."),
        &format!("Your tools are bash and read. Use read for files in that directory and bash for anything else. Each command starts in a fresh shell in that directory. Set timeout_s for slow commands, and redirect the output of anything you leave running in the background. Exit codes are reported for you. {CHECK_HINT}"),
        "Files that Git ignores, such as installed dependencies and build output, are not in this copy. Install what you need to run checks, and change nothing outside the copy.",
        "A reply without a tool call ends the review.",
        instructions,
        start_text,
    ].into_iter().filter(|part| !part.is_empty()).collect::<Vec<_>>().join("\n\n")
}

/// The task has the instructions, because they are the same in Modulator's own harness.
pub fn witness_prompt(cwd: &str, probes: &Path, start_text: &str) -> String {
    [
        &format!("You are working alone in {cwd}. Nobody will answer questions, so decide and continue."),
        &format!("Your tools are bash, read and write. Use read and write for files in that directory and in {}, and bash for anything else. Each command starts in a fresh shell in that directory. Set timeout_s for slow commands, and redirect the output of anything you leave running in the background. Exit codes are reported for you.", probes.display()),
        "A reply without a tool call ends your work.",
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
        self.agent.context = estimate(&self.agent.messages[..self.last_reply_end()]);
        let stop = loop {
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
        self.checks_before().await?;
        self.run_steps().await?;
        self.deliver_steers()?;
        self.check_limits()?;
        if self.agent.shorten_at.is_none() {
            self.plan_shortening(0)?;
        }

        if self.context_now() >= self.agent.shorten_at.unwrap_or(u64::MAX) {
            self.shorten(false).await?;
            self.deliver_steers()?;
            self.check_limits()?;
        }

        self.agent.turns += 1;
        self.engine("turnStart", json!(null))?;
        // The text of a reviewer would look like the builder's.
        let show = self.agent.review.is_none();
        let mut answer = self.ask(self.agent.messages.clone(), show).await?;
        if let Err(reason) = &answer {
            if self.engine("tooLong", json!(reason))? == true && self.shorten(true).await? {
                self.deliver_steers()?;
                answer = self.ask(self.agent.messages.clone(), show).await?;
            }
        }
        let mut reply = answer.or_else(|reason| end("provider-unavailable", reason))?;
        self.rename_repeated_calls(&mut reply);
        self.message(reply.clone(), json!({}))?;
        self.engine("messageEnd", reply.clone())?;
        if !calls(&reply).is_empty() {
            self.run_calls(&reply).await?;
        } else if self.agent.review.is_some() {
            self.try_verdict(&reply)?;
        } else {
            self.try_finish(&reply).await?;
        }
        self.end_turn()?;
        if self.agent.review.is_none() {
            self.save_files();
        }
        Ok(())
    }

    fn end_turn(&mut self) -> Result<(), Stop> {
        let reminder = self.engine("turnEnd", json!(null))?;
        if !reminder.is_null() {
            // Not in a tool result, so that the model can tell guidance from output.
            let content = json!([{ "type": "text", "text": reminder["text"] }]);
            self.message(
                json!({ "role": "user", "content": content, "timestamp": now_ms(), "reminderCalls": reminder["calls"] }),
                json!({}),
            )?;
        }
        Ok(())
    }

    // Commands from the operator ------------------------------------------------

    /// Wait for `work` while accepting commands. An interruption drops `work`,
    /// which closes its connection or kills its processes.
    pub async fn attend<T>(&mut self, work: impl Future<Output = T>) -> Result<T, Stop> {
        tokio::pin!(work);
        loop {
            self.beat();
            tokio::select! {
                biased;
                signal = self.signals.next() => return end("cancelled", format!("The run received {signal}.")),
                command = self.commands.recv(), if self.listening => match command {
                    Some(command) => self.handle(command, None).map(|_| ())?,
                    None if self.is_part => return end("cancelled", "The run that started this part ended."),
                    None => self.listening = false,
                },
                result = &mut work => return Ok(result),
                _ = tokio::time::sleep(crate::steps::BEAT), if self.steps.is_some() => {}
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
                    "status": if open.is_some() { "waiting-for-decision" } else if self.agent.review.is_some() { "reviewing" } else { "working" },
                    "request_id": open.map(|pending| &pending.request_id),
                    "turns": self.agent.turns, "cost_usd": self.cost, "context_tokens": self.agent.context,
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
        // Instructions are for the builder, which gets them after a review.
        while let Some(index) = self.next_steer() {
            self.deliver(index)?;
        }
        Ok(())
    }

    fn next_steer(&self) -> Option<usize> {
        self.queue.iter().position(|queued| !queued.follow_up).filter(|_| self.agent.review.is_none())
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

    /// Write an event of the agent at work. Those of a reviewer are wrapped, so that
    /// nobody takes them for the builder's.
    fn record(&mut self, kind: &str, fields: Value) -> Result<(), Stop> {
        let written = match self.agent.review {
            None => self.log.event(kind, fields),
            Some(number) => {
                let mut event = json!({ "type": kind });
                event.as_object_mut().expect("an object").extend(fields.as_object().cloned().unwrap_or_default());
                self.log.event("review", json!({ "number": number, "event": event }))
            }
        };
        written.map_err(broken)
    }

    fn message(&mut self, message: Value, mut fields: Value) -> Result<(), Stop> {
        fields["message"] = message.clone();
        self.record("message", fields)?;
        self.agent.messages.push(message);
        Ok(())
    }

    /// Some providers number calls per reply. Results are matched to calls by ID.
    fn rename_repeated_calls(&mut self, reply: &mut Value) {
        for block in reply["content"].as_array_mut().into_iter().flatten().filter(|block| block["type"] == "toolCall") {
            if !self.agent.call_ids.insert(block["id"].as_str().unwrap_or_default().into()) {
                let id = format!("call_{}", crate::engine::uuid());
                block["id"] = json!(id);
                self.agent.call_ids.insert(id);
            }
        }
    }

    pub fn say(&mut self, text: &str) -> Result<(), Stop> {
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

    pub fn engine(&mut self, name: &str, input: Value) -> Result<Value, Stop> {
        let result = self.agent.engine.call(name, &input);
        let seen = self.agent.engine.call("drain", &Value::Null).map_err(broken)?;
        for delivery in seen["deliveries"].as_array().into_iter().flatten() {
            self.record("rules", delivery.clone())?;
        }
        for warning in seen["warnings"].as_array().into_iter().flatten() {
            self.record("warning", json!({ "message": warning }))?;
        }
        result.map_err(broken)
    }

    // Limits ---------------------------------------------------------------------

    pub fn check_limits(&self) -> Result<(), Stop> {
        if self.cost >= self.limits.budget_usd {
            return end("out-of-budget", format!("Spending limit of ${:.2} reached.", self.limits.budget_usd));
        }
        Ok(())
    }

    // The model ------------------------------------------------------------------

    /// Send `messages`. The inner error says why the provider gave no reply.
    async fn ask(&mut self, messages: Vec<Value>, show: bool) -> Result<Result<Value, String>, Stop> {
        let mut attempt = 1;
        loop {
            // The request must not borrow the session, which handles commands meanwhile.
            let (client, model, offer) = (self.client.clone(), self.agent.model.clone(), self.agent.offer.clone());
            let (system, messages, tools) = (self.agent.system.clone(), messages.clone(), self.agent.tools.clone());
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
            // Some providers name the same short wait every time. After one such wait, the usual ones
            // apply as well, so the attempts last for minutes and not for seconds.
            let usual = Duration::from_secs(1 << attempt.min(6));
            let wait = after.map_or(usual, |after| if attempt == 1 { after } else { after.max(usual) });
            if !retry || attempt >= MAX_ATTEMPTS || wait > MAX_RETRY_WAIT {
                return Ok(Err(reason));
            }
            self.record("retry", json!({ "attempt": attempt, "reason": reason, "wait_ms": wait.as_millis() as u64 }))?;
            self.attend(tokio::time::sleep(wait)).await?;
            attempt += 1;
        }
    }

    pub fn count(&mut self, reply: &Value) {
        let usage = &reply["usage"];
        for (total, key) in self.usage.iter_mut().zip(["input", "output", "cacheRead", "cacheWrite"]) {
            *total += usage[key].as_u64().unwrap_or(0);
        }
        self.cost += usage["cost"]["total"].as_f64().unwrap_or(0.);
        self.agent.context = usage["totalTokens"].as_u64().unwrap_or(0);
    }

    // Long conversations -----------------------------------------------------------

    pub fn has_replied(&self) -> bool {
        self.last_reply_end() > 0
    }

    fn last_reply_end(&self) -> usize {
        self.agent.messages.iter().rposition(|message| message["role"] == "assistant").map_or(0, |last| last + 1)
    }

    /// The provider reports the size with each reply. What came after it is estimated.
    fn context_now(&self) -> u64 {
        self.agent.context + estimate(&self.agent.messages[self.last_reply_end()..])
    }

    fn plan_shortening(&mut self, tokens: u64) -> Result<(), Stop> {
        let at = self.engine("shortenAt", json!({ "window": self.agent.offer.context, "tokens": tokens }))?;
        self.agent.shorten_at = Some(at.as_u64().unwrap_or(u64::MAX));
        Ok(())
    }

    /// Replace older steps with a record of them, which Modulator writes. Returns whether anything went.
    async fn shorten(&mut self, refused: bool) -> Result<bool, Stop> {
        let (before, cost) = (self.context_now(), self.cost);
        let mut note = String::new();
        // Without a reply there is nothing to note. After a refusal there is no room to ask.
        if !refused && self.last_reply_end() > 0 {
            let mut messages = self.agent.messages.clone();
            messages.push(json!({ "role": "user", "content": self.agent.note_request, "timestamp": now_ms() }));
            let context = self.agent.context;
            // The record is useful without the note.
            if let Ok(reply) = self.ask(messages, false).await? {
                note = text_of(&reply);
            }
            self.agent.context = context;
        }
        // A refusal shows that the real limit is lower than this conversation.
        let window = match self.agent.offer.context {
            known if refused => {
                if known == 0 {
                    before
                } else {
                    known.min(before)
                }
            }
            known => known,
        };
        let mut result = self.engine(
            "shorten",
            json!({
                "messages": self.agent.messages, "window": window, "note": note, "cwd": self.agent.root, "startCommit": self.start_commit,
                "workbenchDir": self.agent.workbench,
            }),
        )?;
        let shortened = !result.is_null();
        if shortened {
            // The bundled engine does not yet list workbench files. Save the same
            // inventory in the compaction event that the builder sees on this turn.
            if let Some(list) = self.agent.workbench.as_deref().and_then(workbench_listing) {
                if let Some(blocks) = result["inserted"][0]["content"].as_array_mut() {
                    let extra = list.len().div_ceil(3) as u64;
                    blocks.push(json!({ "type": "text", "text": list }));
                    result["tokens"] = json!(result["tokens"].as_u64().unwrap_or(0) + extra);
                }
            }
            let inserted = result["inserted"].as_array().cloned().unwrap_or_default();
            shorten(&mut self.agent.messages, inserted, result["kept"].as_u64().unwrap_or(0) as usize);
            self.agent.context = result["tokens"].as_u64().unwrap_or(0);
        }
        let after = self.context_now();
        self.record(
            "compaction",
            json!({
                "reason": if refused { "refused" } else { "threshold" }, "shortened": shortened,
                "tokens_before": before, "tokens_after": after, "steps": result["steps"], "left_out": result["leftOut"],
                "note": note, "cost_usd": self.cost - cost, "inserted": result["inserted"], "kept": result["kept"],
            }),
        )?;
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
        let window = if self.agent.offer.context > 0 { format!(" of {}", self.agent.offer.context) } else { String::new() };
        format!(
            "[harness] turn {} | context {}{window} tokens | ${:.2} of ${:.2} | {minutes} min",
            self.agent.earlier_turns + self.agent.turns,
            self.agent.context,
            self.cost,
            self.limits.budget_usd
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
        if !self.agent.tools.iter().any(|tool| tool["function"]["name"] == name.as_str()) {
            return reject(&format!("There is no tool named {name}."));
        }
        if name == "request_decision" {
            let Outcome { text, is_error } = self.decide(call, input).await?;
            return Ok((blocks(&text), is_error, None));
        }
        if name == "delegate" {
            self.record("tool_start", json!({ "call_id": call["id"], "tool": name }))?;
            let Outcome { text, is_error } = self.delegate(&input).await?;
            return Ok((blocks(&text), is_error, None));
        }
        if name == "bash" && input["command"].as_str().is_none_or(|command| command.trim().is_empty()) {
            return reject("Not run. Call bash with a non-empty \"command\" string.");
        }

        // Modulator handles checkout files and offloaded outputs. The builder's
        // workbench is a separate root, confined by the helper as the shell user.
        if matches!(name.as_str(), "read" | "write" | "edit") {
            if let Some(root) =
                self.agent.workbench.clone().filter(|root| input["path"].as_str().is_some_and(|p| Path::new(p).starts_with(root)))
            {
                self.record("tool_start", json!({ "call_id": call["id"], "tool": name }))?;
                let run = tools::file_tool(self.identity, &self.agent.root, &self.agent.scratch, Some(&root), None, &name, &input);
                return Ok((blocks(&run.text), run.is_error, None));
            }
        }

        let checked = self.engine("toolCall", json!({ "toolCallId": call["id"], "toolName": name, "input": input }))?;
        if let Some(reason) = checked["blocked"].as_str() {
            return reject(reason);
        }
        input = checked["input"].clone();
        self.record("tool_start", json!({ "call_id": call["id"], "tool": name }))?;

        let mut event = json!({ "toolCallId": call["id"], "toolName": name, "input": input });
        let mut exit_code = None;
        let (text, is_error) = if name == "bash" {
            let script = input["command"].as_str().unwrap_or("").to_string();
            let timeout = input["timeout_s"].as_f64().map_or(120, |seconds| seconds.clamp(1., 86400.) as u64);
            let run = self
                .attend(tools::bash(self.identity, self.agent.root.clone(), self.agent.workbench.clone(), script.clone(), timeout))
                .await?;
            if run.timed_out {
                self.killed.retain(|(command, _)| *command != script);
                self.killed.push((script, timeout));
                // A reviewer is told about the last five only.
                if self.killed.len() > 5 {
                    self.killed.remove(0);
                }
            }
            self.background.extend(run.background);
            self.background.retain(Group::alive);
            exit_code = run.exit_code;
            event["exitCode"] = json!(run.exit_code);
            event["timedOut"] = json!(run.timed_out);
            event["cancelled"] = json!(false);
            event["details"] = json!({ "truncation": { "truncated": run.truncated } });
            (run.text, run.exit_code != Some(0))
        } else {
            let run =
                tools::file_tool(self.identity, &self.agent.root, &self.agent.scratch, None, self.limits.probes.as_deref(), &name, &input);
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
        let Some(last) = self.agent.messages.iter().rposition(|message| message["role"] == "assistant") else { return Ok(()) };
        let mut interrupted = false;
        for call in calls(&self.agent.messages[last]) {
            if self.agent.messages[last + 1..].iter().any(|message| message["toolCallId"] == call["id"]) {
                continue;
            }
            let asked = self.pending.take_if(|pending| call["id"] == pending.call_id.as_str()).is_some();
            let state = if asked {
                "The request has no answer. Do not assume one."
            } else {
                "This call may have run partly or not at all. Check the current state before you repeat it."
            };
            self.result(&call, json!([{ "type": "text", "text": format!("{why} {state}") }]), true, None)?;
            interrupted = true;
        }
        if interrupted {
            // Deliver advice from completed calls before the operator redirects the agent.
            self.end_turn()?;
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

    /// Wait for an answer, a closed input stream, or an explicit deadline.
    async fn wait(&mut self, pending: &Pending) -> Result<Value, Stop> {
        self.save_files();
        let began = Instant::now();
        let unload = || end("needs-decision", format!("No answer to {} yet.", pending.request_id));
        if !self.listening {
            return unload();
        }
        let deadline = self.limits.decision_wait.map(|wait| tokio::time::Instant::now() + wait);
        let until = self.limits.decision_wait.map(|wait| now_ms() + wait.as_millis() as u64);
        self.log
            .event(
                "decision_wait",
                json!({
                    "request_id": pending.request_id, "until": until,
                }),
            )
            .map_err(broken)?;
        self.log.sync();
        let result = loop {
            self.beat();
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
                _ = tokio::time::sleep_until(deadline.unwrap_or_else(tokio::time::Instant::now)), if deadline.is_some() => break unload(),
                _ = tokio::time::sleep(crate::steps::BEAT), if self.steps.is_some() => {}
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

    /// The task and everything the operator added to it.
    pub fn requirements(&self) -> String {
        let later = self.instructions.iter().map(|text| format!("Later instruction: {text}"));
        std::iter::once(self.task.clone()).chain(later).collect::<Vec<_>>().join("\n\n")
    }

    /// End the run if the work passes Modulator's finish checks and a review. Otherwise say why not.
    async fn try_finish(&mut self, reply: &Value) -> Result<(), Stop> {
        self.report = text_of(reply);
        self.drain_commands()?;
        // A new instruction arrived while the agent wrote its report.
        if self.next_steer().is_some() {
            return Ok(());
        }
        if reply["stopReason"] == "length" {
            return self.refuse("Your reply was cut off. Continue.");
        }
        if self.report.is_empty() {
            return self.refuse("Your reply was empty. Continue, or reply with your final report.");
        }
        if self.limits.probes.is_some() {
            return match self.engine("witnesses", json!(self.report))? {
                Value::Null => self.refuse("Finish with only the JSON described in your task."),
                _ => Err(Stop::End(End { outcome: "finished", reason: None })),
            };
        }
        if self.workspace.head().map_err(broken)? != self.start_commit {
            let text = format!(
                "HEAD moved from the starting commit. Run `git reset --soft {}` so your changes are uncommitted, then finish.",
                self.start_commit
            );
            return self.refuse(&text);
        }
        // Part of the work can be to find something out.
        if !self.is_part && self.workspace.clean().map_err(broken)? {
            return end("blocked", "The model finished without changing anything.");
        }

        if let Some(failing) = self.required_checks().await? {
            return if self.next_steer().is_some() { Ok(()) } else { self.refuse(&failing) };
        }
        if let Some(failing) = self.existing_tests().await? {
            return if self.next_steer().is_some() { Ok(()) } else { self.refuse(&failing) };
        }
        let requirements = self.requirements();
        let mut attempt = self.engine("finish", json!({ "report": self.report, "requirements": requirements }))?;
        if let Some(brief) = attempt["review"]["brief"].as_str() {
            let checks = self.checks.as_ref().map(|checks| format!("\n\n{}", checks.summary())).unwrap_or_default();
            attempt = self.review(&format!("{requirements}{checks}\n\nThe builder's own report, not verified:\n\n{brief}")).await?;
        }
        self.review = attempt.clone();
        if let Some(reason) = attempt["refused"].as_str() {
            let hint = if attempt["checks"] == true { format!("\n{CHECK_HINT}") } else { String::new() };
            return self.refuse(&format!("{reason}{hint}"));
        }
        // A new instruction arrived during the review.
        if self.next_steer().is_some() {
            self.agent.refused = 0;
            return Ok(());
        }
        if let Some(reason) = attempt["blocked"].as_str() {
            if self.reviews >= self.max_reviews() && review_limit_is_the_blocker(reason) {
                return end("blocked", self.no_review_left());
            }
            return end("blocked", reason);
        }
        if self.queue.is_empty() {
            if let Some(message) = self.second_look_check().await? {
                self.agent.refused = 0;
                return self.say(&message);
            }
        }
        if self.queue.is_empty() {
            if let Some(message) = self.witness_check().await? {
                self.agent.refused = 0;
                return self.say(&message);
            }
        }
        if !self.queue.is_empty() {
            self.agent.refused = 0;
            return self.deliver(0);
        }
        Err(Stop::End(End { outcome: "finished", reason: None }))
    }

    fn refuse(&mut self, text: &str) -> Result<(), Stop> {
        self.agent.refused += 1;
        if self.agent.refused >= MAX_REFUSED_FINISHES {
            return end("blocked", text);
        }
        self.say(text)
    }

    // Review ---------------------------------------------------------------------

    /// Let a reviewer check a copy of the work in a conversation of its own. Returns
    /// what Modulator makes of the finish attempt with that verdict.
    async fn review(&mut self, task: &str) -> Result<Value, Stop> {
        if self.reviews >= self.max_reviews() {
            return end("blocked", self.no_review_left());
        }
        self.reviews += 1;
        let number = self.reviews;
        let (cost, usage) = (self.cost, self.usage);
        self.log.event("review_start", json!({ "number": number, "model": self.review_model.id })).map_err(broken)?;
        let temporary = self.place_for_copies().map_err(broken)?;
        let parent = temporary.as_ref().map_or(self.run_dir.as_path(), |dir| dir.path());
        let copy = parent.join(format!("review-{number}"));
        let scratch = if temporary.is_some() { parent.join("scratch") } else { parent.join(format!("scratch/review-{number}")) };
        let verdict = match self.reviewer(number, &copy, scratch) {
            Ok(reviewer) => self.with_reviewer(reviewer, &format!("{task}{}", killed_note(&self.killed))).await,
            Err(problem) => Ok(json!({ "verdict": "failed", "error": problem })),
        };
        if let Err(problem) = self.workspace.remove_copy(&copy) {
            self.log.event("warning", json!({ "message": problem })).map_err(broken)?;
        }
        // Modulator still waits for an answer. It never takes this one for a pass.
        let mut result =
            verdict.as_ref().map_or_else(|_| json!({ "verdict": "cancelled", "error": "The review was interrupted." }), Value::clone);
        if matches!(result["verdict"].as_str(), Some("pass" | "needs-fix")) {
            // Only the builder saves files. This is still the snapshot used to create the copy.
            self.review_snapshot = self.snapshot.clone();
        }
        result["cost_usd"] = json!(self.cost - cost);
        let mut event = result.clone();
        event["number"] = json!(number);
        self.log.event("review_end", event).map_err(broken)?;
        let used = |index: usize| self.usage[index] - usage[index];
        result["usage"] = json!({
            "input": used(0), "output": used(1), "cacheRead": used(2), "cacheWrite": used(3), "cost": { "total": self.cost - cost },
        });
        let attempt = self.engine("reviewed", result)?;
        verdict.map(|_| attempt)
    }

    fn max_reviews(&self) -> u64 {
        DEFAULT_MAX_REVIEWS + u64::from(self.second_look.is_some())
    }

    /// After a resume, Modulator can want a review of files that already passed one. So without
    /// findings from this process, the text does not say that the files changed.
    fn no_review_left(&self) -> String {
        let count = match self.max_reviews() {
            2 => "two reviews",
            3 => "three reviews",
            _ => "all its reviews",
        };
        let what = if self.review["findings"].as_array().is_some_and(|findings| !findings.is_empty()) {
            format!("The agent changed files after the last review findings, but the run has used its {count}, so no review covers those changes.")
        } else {
            format!("The work needs another review, but the run has used its {count}.")
        };
        format!("{what} Resuming the run does not add reviews. Check the changes yourself.")
    }

    fn reviewer(&mut self, number: u64, copy: &Path, scratch: PathBuf) -> Result<Agent, String> {
        if let Some(problem) = self.save_files() {
            return Err(format!("The files could not be saved. {problem}"));
        }
        let snapshot = self.snapshot.as_ref().expect("the snapshot that was just saved");
        self.workspace.copy(snapshot, copy)?;
        std::fs::create_dir_all(&scratch)
            .and_then(|()| std::fs::set_permissions(&scratch, std::fs::Permissions::from_mode(0o755)))
            .map_err(|error| format!("Cannot create {}: {error}", scratch.display()))?;
        let mut tools = tools::declarations(0);
        tools.retain(|tool| ["bash", "read"].iter().any(|name| tool["function"]["name"] == *name));
        let engine = Engine::load(self.identity, copy)?;
        let started = engine.call(
            "start",
            // Rules come from the builder's checkout, where the operator approved them.
            &json!({
                "role": "review", "reviewDepth": 1, "cwd": copy, "repoPath": self.workspace.root, "stacks": self.stacks, "scratchDir": scratch,
                "model": format!("openrouter/{}", self.review_model.id), "sessionId": format!("{}-review-{number}", self.run_id),
            }),
        )?;
        let text = |name: &str| started[name].as_str().unwrap_or("");
        Ok(Agent {
            review: Some(number),
            engine,
            model: self.review_model.clone(),
            offer: self.review_offer.clone(),
            root: copy.into(),
            scratch,
            workbench: None,
            system: review_prompt(&copy.to_string_lossy(), text("reviewPrompt"), text("startText")),
            tools,
            messages: vec![],
            call_ids: HashSet::new(),
            note_request: started["noteRequest"].clone(),
            shorten_at: None,
            context: 0,
            earlier_turns: 0,
            turns: 0,
            refused: 0,
            verdict: None,
        })
    }

    async fn with_reviewer(&mut self, reviewer: Agent, task: &str) -> Result<Value, Stop> {
        let builder = std::mem::replace(&mut self.agent, reviewer);
        let background = std::mem::take(&mut self.background);
        let mut result = self.say(task).map(|()| Value::Null);
        while matches!(result, Ok(Value::Null)) {
            // The loop of the builder contains this one, so its size must be hidden.
            let turn: Pin<Box<dyn Future<Output = _> + '_>> = Box::pin(self.turn());
            result = turn.await.map(|()| self.agent.verdict.take().unwrap_or(Value::Null));
        }
        // This ends what the reviewer left running.
        self.background = background;
        self.agent = builder;
        result.map_err(|stop| match stop {
            Stop::End(End { outcome, reason }) => {
                Stop::End(End { outcome, reason: reason.map(|reason| format!("During the review: {reason}")) })
            }
            redirect => redirect,
        })
    }

    /// Accept a reviewer's verdict, or say what is wrong with it.
    fn try_verdict(&mut self, reply: &Value) -> Result<(), Stop> {
        let verdict = self.engine("verdict", reply.clone())?;
        let Some(problem) = verdict["refused"].as_str() else {
            self.agent.verdict = Some(verdict);
            return Ok(());
        };
        self.agent.refused += 1;
        if self.agent.refused >= MAX_REFUSED_FINISHES {
            self.agent.verdict = Some(json!({ "verdict": "failed", "error": format!("The reviewer gave no valid verdict. {problem}") }));
            return Ok(());
        }
        self.say(problem)
    }

    // Checkpoints ----------------------------------------------------------------

    /// Copy the changed files to the run folder. Returns why it could not.
    /// Keep a snapshot in the run folder. `in_checkout` says whether the checkout has these files.
    pub fn store(&mut self, snapshot: Snapshot, in_checkout: bool) -> Result<(), String> {
        if self.snapshot.as_ref() == Some(&snapshot) {
            return Ok(());
        }
        let bytes = self.workspace.bundle(&self.start_commit)?;
        let name = format!("files-{}.bundle", &snapshot.commit[..12]);
        let path = self.run_dir.join(&name);
        std::fs::write(&path, &bytes)
            .and_then(|()| std::fs::File::open(&path)?.sync_all())
            .map_err(|error| format!("Cannot write {name}: {error}"))?;
        // The log names the new file before the old one goes, so one is always valid.
        self.log.event("snapshot", json!({
            "head": snapshot.head, "tree": snapshot.tree, "commit": snapshot.commit, "bundle": name, "sha256": hex(&Sha256::digest(&bytes)),
            "in_checkout": in_checkout,
        }))?;
        if let Some(old) = self.bundle.replace(name).filter(|old| Some(old) != self.bundle.as_ref()) {
            let _ = std::fs::remove_file(self.run_dir.join(old));
        }
        self.snapshot = Some(snapshot);
        Ok(())
    }

    pub fn save_files(&mut self) -> Option<String> {
        let saved = self.workspace.snapshot(self.snapshot.as_ref()).and_then(|snapshot| self.store(snapshot, true));
        let problem = saved.err();
        if let Some(problem) = &problem {
            let _ = self.log.event("warning", json!({ "message": format!("The files were not saved. {problem}") }));
        }
        self.log.sync();
        problem
    }

    async fn finish_run(mut self, end: End) -> Value {
        let End { mut outcome, mut reason } = end;
        self.background.clear();
        if let Some(kind) = match outcome {
            "cancelled" => Some("cancelled"),
            "out-of-budget" => Some("timeout"),
            _ => None,
        } {
            let _ = self.engine("cancel", json!({ "kind": kind, "reason": reason }));
        }
        let unsaved = self.save_files();
        // Modulator remembers all prior revisions, including those with findings. Only the
        // last verdict can cover this finish, and a background job may have changed the files.
        if outcome == "finished"
            && self.review_snapshot.as_ref().is_some_and(|reviewed| {
                unsaved.is_some() || self.snapshot.as_ref().is_none_or(|saved| saved.head != reviewed.head || saved.tree != reviewed.tree)
            })
        {
            outcome = "blocked";
            reason = Some("The final files could not be matched to the last review.".into());
        }
        let tree = self.snapshot.as_ref().filter(|_| unsaved.is_none()).map(|snapshot| snapshot.tree.as_str());
        if outcome == "finished" && self.checks.as_ref().is_some_and(|checks| !checks.all_passed(tree)) {
            outcome = "blocked";
            reason = Some("The files changed after the required checks.".into());
        }
        if outcome == "finished" && self.existing_tests.as_ref().is_some_and(|tests| !tests.none_broken(tree)) {
            outcome = "blocked";
            reason = Some("The files changed after the existing tests.".into());
        }
        self.end_steps(outcome);
        let tree = self.snapshot.as_ref().filter(|_| unsaved.is_none()).map(|snapshot| snapshot.tree.as_str());
        let [input, output, cache_read, cache_write] = self.usage;
        let mut result = json!({
            "outcome": outcome, "reason": reason, "report": self.report,
            "reviewed": outcome == "finished" && self.review["reviewed"] == true,
            "subagents": self.subagents, "reviews": self.reviews, "review_model": self.self_review.then_some(&self.review_model.id),
            "witness": self.witness.as_ref().map(|witness| witness.result(tree, Some(&self.requirements()))),
            "second_look": self.second_look.as_ref().map(|look| &look.result),
            "checks": self.checks.as_ref().map(|checks| checks.result(tree)),
            "existing_tests": self.existing_tests.as_ref().map(ExistingTests::result),
            "steps": self.steps.as_ref().map(Steps::result),
            "findings": self.review["findings"], "rejected_findings": self.review["rejectedFindings"],
            "turns": self.agent.turns, "cost_usd": self.cost, "total_cost_usd": self.earlier_cost + self.cost,
            "usage": { "input": input, "output": output, "cache_read": cache_read, "cache_write": cache_write },
            "model": self.agent.model.id, "run_id": self.run_id, "run_dir": self.run_dir, "start_commit": self.start_commit,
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

fn review_limit_is_the_blocker(reason: &str) -> bool {
    let Some((blocker, skipped)) = reason.split_once(" Review skipped: ") else { return false };
    matches!(
        blocker,
        "The last review asked for fixes and no later review passed." | "The current changes did not get the required review."
    ) && NO_REVIEW_LEFT.iter().any(|why| skipped.starts_with(why))
}

#[test]
fn review_limit_does_not_replace_open_finish_checks() {
    let reason = "Finish checks still open: inspect-diff. Review skipped: the limit on automatic reviews for this session was reached.";
    assert!(!review_limit_is_the_blocker(reason));
}

pub fn text_of(reply: &Value) -> String {
    let blocks = reply["content"].as_array().into_iter().flatten().filter(|block| block["type"] == "text");
    blocks.filter_map(|block| block["text"].as_str()).collect::<Vec<_>>().join("\n").trim().to_string()
}

/// A reviewer starts fresh, so it would wait for the same commands again.
fn killed_note(killed: &[(String, u64)]) -> String {
    if killed.is_empty() {
        return String::new();
    }
    let commands = killed.iter().rev().map(|(command, seconds)| {
        let command: String = command.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(300).collect();
        format!("- after {seconds} s: {command}\n")
    });
    format!(
        "\n\n[harness] These commands were killed at their time limit earlier in this run:\n{}\
        Do not run one again as it is, also not with a longer limit. Run the single files or cases that you need. \
        If the change may be the reason that one does not end, find the case.",
        commands.collect::<String>()
    )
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

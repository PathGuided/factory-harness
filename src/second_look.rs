//! The second look: after the review passes, another model reads the task and the diff once
//! and names the parts of the task that the change most likely still breaks.
use crate::log::now_ms;
use crate::openrouter::Model;
use crate::session::{broken, text_of, Session, Stop};
use serde_json::{json, Value};
use std::time::Duration;

const SYSTEM: &str = "You check a code change against its requirements. You have no tools. Answer in one reply.";
const LIMIT: Duration = Duration::from_secs(180);
/// Time that the request leaves for the agent, which must still check the parts and finish.
const REPAIR: Duration = Duration::from_secs(60);

pub struct SecondLook {
    pub model: Model,
    /// It happens once per run, whatever comes of it.
    pub used: bool,
    /// Its event, if it happened in this process.
    pub result: Value,
}

/// The picks and the message to the agent, or the status and the reason why there are none.
type Answer = Result<(Value, String), (&'static str, String)>;

impl Session {
    /// Returns what the agent must check again, or `None` if the run can go on to finish.
    pub async fn second_look_check(&mut self) -> Result<Option<String>, Stop> {
        let Some(model) = self.second_look.as_ref().filter(|look| !look.used).map(|look| look.model.clone()) else { return Ok(None) };
        let before = self.cost;
        let (answer, stop) = match self.look_again(&model).await {
            Ok(answer) => (answer, None),
            Err(stop) => (Err(("failed", "It was interrupted.".into())), Some(stop)),
        };
        let (status, reason, picks, message) = match answer {
            Ok((picks, message)) => ("delivered", None, picks, Some(message)),
            Err((status, reason)) => (status, Some(reason), json!([]), None),
        };
        let result = json!({ "model": model.id, "status": status, "reason": reason, "picks": picks, "cost_usd": self.cost - before });
        self.log.event("second_look", result.clone()).map_err(broken)?;
        self.second_look = Some(SecondLook { model, used: true, result });
        stop.map_or(Ok(message), Err)
    }

    async fn look_again(&mut self, model: &Model) -> Result<Answer, Stop> {
        let skipped = |reason: &str| Ok(Err(("skipped", reason.to_string())));
        let failed = |reason: String| Ok(Err(("failed", reason)));
        if self.limits.turns.saturating_sub(self.agent.turns) < 2 {
            return skipped("Fewer than two turns were left.");
        }
        let limit = LIMIT.min(self.time_left().saturating_sub(REPAIR));
        if limit.is_zero() || self.cost >= self.limits.budget_usd {
            return skipped("Too little time or money was left.");
        }
        if let Some(problem) = self.save_files() {
            return failed(format!("The files could not be saved. {problem}"));
        }
        let snapshot = self.snapshot.as_ref().expect("the snapshot that was just saved");
        let diff = match self.workspace.diff(&self.start_commit, &snapshot.commit) {
            Ok(diff) => diff,
            Err(problem) => return failed(format!("The changes could not be read. {problem}")),
        };
        let Ok(request) = self.engine("secondLookRequest", json!({ "task": self.requirements(), "diff": diff })) else {
            return failed("Modulator could not write the request.".into());
        };
        let Some(prompt) = request["prompt"].as_str() else {
            return skipped("There was no change to show, or the task and the change were too long.");
        };

        let messages = [json!({ "role": "user", "content": prompt, "timestamp": now_ms() })];
        let (client, asked) = (self.client.clone(), model.clone());
        let work = async move {
            let offer = client.offer(&asked).await?;
            client.complete(&asked, &offer, SYSTEM, &messages, &[], |_, _| {}).await
        };
        let reply = match tokio::time::timeout(limit, self.attend(work)).await {
            Err(_) => return failed(format!("There was no reply within {} seconds.", limit.as_secs())),
            Ok(reply) => match reply? {
                Err(failure) => return failed(failure.reason),
                Ok(reply) => reply,
            },
        };
        // It is not part of the agent's conversation, whose size must stay known.
        let context = self.agent.context;
        self.count(&reply);
        self.agent.context = context;
        if self.cost >= self.limits.budget_usd {
            return failed("It used the money that was left.".into());
        }
        if reply["stopReason"] != "stop" {
            return failed("The reply was cut off.".into());
        }
        let picks = self.engine("secondLookPicks", json!({ "text": text_of(&reply), "mode": request["mode"] })).unwrap_or(Value::Null);
        if picks.as_array().is_none_or(Vec::is_empty) {
            return failed("The reply named no parts to check.".into());
        }
        let message = self.engine("secondLookMessage", json!({ "model": model.id, "mode": request["mode"], "picks": picks }));
        match message.ok().as_ref().and_then(Value::as_str) {
            Some(message) => Ok(Ok((picks, message.to_string()))),
            None => failed("Modulator could not write the message.".into()),
        }
    }
}

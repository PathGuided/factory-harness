//! The only provider client: OpenRouter's streaming Chat Completions API.
//! Messages are stored in Pi's format, which Modulator reads, and converted here.
use crate::log::now_ms;
use serde_json::{json, Value};
use std::path::Path;
use std::time::{Duration, Instant};

const URL: &str = "https://openrouter.ai/api/v1";
/// OpenRouter sends keep-alive comments, so a stuck provider looks connected.
const SILENCE: Duration = Duration::from_secs(300);

/// What the run asks for. Saved with the run, so `resume` uses the same model.
#[derive(Clone, Debug, PartialEq)]
pub struct Model {
    pub id: String,
    /// Provider slugs that may serve the model. Empty allows any provider.
    pub pins: Vec<String>,
    pub reasoning: Option<String>,
}

/// The most of a model's context window that a conversation uses. It is shortened at 80% of this.
/// Every turn sends the whole conversation again, so a very long one is slow and expensive.
const LARGEST_WINDOW: u64 = 250_000;

/// What OpenRouter offers for that request.
#[derive(Clone, Debug)]
pub struct Offer {
    pub context: u64,
    /// The names of the pinned providers. Empty allows any provider.
    pub providers: Vec<String>,
}

#[derive(Debug)]
pub struct Failure {
    pub reason: String,
    pub retry: bool,
    pub after: Option<Duration>,
    pub pin_mismatch: bool,
}

fn failure(reason: impl Into<String>, retry: bool) -> Failure {
    Failure { reason: reason.into(), retry, after: None, pin_mismatch: false }
}

#[derive(Clone)]
pub struct Client {
    http: reqwest::Client,
    pub url: String,
    pub key: String,
}

impl Client {
    pub fn new(key: String) -> Self {
        let http =
            reqwest::Client::builder().connect_timeout(Duration::from_secs(30)).read_timeout(SILENCE).build().expect("an HTTP client");
        // Tests and the demo use a local server.
        let url = std::env::var("FACTORY_OPENROUTER_URL").unwrap_or_else(|_| URL.into());
        Self { http, url, key }
    }

    /// Check the model and its pins before spending anything.
    pub async fn offer(&self, model: &Model) -> Result<Offer, Failure> {
        let response = self.http.get(format!("{}/models/{}/endpoints", self.url, model.id)).bearer_auth(&self.key).send().await;
        let body = body(response).await?;
        let endpoints = body["data"]["endpoints"].as_array().cloned().unwrap_or_default();
        let allowed: Vec<_> = endpoints
            .iter()
            .filter(|endpoint| {
                let tag = endpoint["tag"].as_str().unwrap_or("");
                model.pins.is_empty() || model.pins.iter().any(|pin| tag == pin || tag.starts_with(&format!("{pin}/")))
            })
            .collect();
        if allowed.is_empty() {
            let tags: Vec<_> = endpoints.iter().filter_map(|endpoint| endpoint["tag"].as_str()).collect();
            return Err(failure(
                format!("OpenRouter does not offer {} from {}. It offers: {}.", model.id, model.pins.join(", "), tags.join(", ")),
                false,
            ));
        }
        let names = allowed.iter().filter_map(|endpoint| endpoint["provider_name"].as_str().map(String::from));
        Ok(Offer {
            context: allowed.iter().filter_map(|endpoint| endpoint["context_length"].as_u64()).min().unwrap_or(0).min(LARGEST_WINDOW),
            providers: if model.pins.is_empty() { vec![] } else { names.collect() },
        })
    }

    /// Request one reply. `on_delta(kind, text)` receives text as it arrives.
    pub async fn complete(
        &self,
        model: &Model,
        offer: &Offer,
        system: &str,
        messages: &[Value],
        tools: &[Value],
        on_delta: impl Fn(&str, &str),
    ) -> Result<Value, Failure> {
        let mut request = json!({ "model": model.id, "messages": wire(system, messages), "tools": tools, "stream": true });
        if !model.pins.is_empty() {
            request["provider"] = json!({ "only": model.pins, "allow_fallbacks": false });
        }
        if let Some(effort) = &model.reasoning {
            request["reasoning"] = json!({ "effort": effort });
        }
        let response = self
            .http
            .post(format!("{}/chat/completions", self.url))
            .bearer_auth(&self.key)
            .header("content-type", "application/json")
            .body(request.to_string())
            .send()
            .await;
        let mut response = accepted(response).await?;

        let mut reply = Reply::default();
        let mut pending = Vec::new();
        let mut heard = Instant::now();
        loop {
            let chunk =
                response.chunk().await.map_err(|error| failure(format!("The connection to OpenRouter failed: {}", chain(&error)), true))?;
            let ended = chunk.is_none();
            pending.extend_from_slice(&chunk.unwrap_or_default());
            while let Some(end) = pending.iter().position(|byte| *byte == b'\n') {
                let line: Vec<u8> = pending.drain(..=end).collect();
                let line = String::from_utf8_lossy(&line);
                let Some(data) = line.trim_end().strip_prefix("data:") else { continue };
                if data.trim() == "[DONE]" {
                    return reply.finish(&model.id);
                }
                let event: Value = serde_json::from_str(data).map_err(|_| failure("OpenRouter sent a damaged event.", true))?;
                heard = Instant::now();
                if !event["error"].is_null() {
                    return Err(from_error(&event["error"], None));
                }
                reply.add(&event, &on_delta);
                if let (Some(provider), false) = (&reply.provider, offer.providers.is_empty()) {
                    if !offer.providers.contains(provider) {
                        return Err(Failure {
                            pin_mismatch: true,
                            ..failure(format!("{provider} answered, but the run is pinned to {}.", offer.providers.join(", ")), false)
                        });
                    }
                }
            }
            if ended {
                return Err(failure("OpenRouter ended the reply early.", true));
            }
            if heard.elapsed() > SILENCE {
                return Err(failure("The provider sent nothing for 5 minutes.", true));
            }
        }
    }
}

fn chain(error: &dyn std::error::Error) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        text += &format!(": {cause}");
        source = cause.source();
    }
    text
}

async fn accepted(response: reqwest::Result<reqwest::Response>) -> Result<reqwest::Response, Failure> {
    let response = response.map_err(|error| failure(format!("Cannot reach OpenRouter: {}", chain(&error)), true))?;
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let after = response
        .headers()
        .get("retry-after")
        .and_then(|value| value.to_str().ok()?.trim().parse::<f64>().ok())
        .filter(|seconds| (0. ..1e9).contains(seconds))
        .map(Duration::from_secs_f64);
    let text = response.text().await.unwrap_or_default();
    let mut error = serde_json::from_str::<Value>(&text).map_or(Value::Null, |body| body["error"].clone());
    if !error.is_object() {
        error = json!({ "message": text.chars().take(300).collect::<String>() });
    }
    error["code"] = json!(status.as_u16());
    Err(from_error(&error, after))
}

async fn body(response: reqwest::Result<reqwest::Response>) -> Result<Value, Failure> {
    let text = accepted(response).await?.text().await.map_err(|error| failure(chain(&error), true))?;
    serde_json::from_str(&text).map_err(|_| failure("OpenRouter sent a damaged response.", true))
}

fn from_error(error: &Value, after: Option<Duration>) -> Failure {
    let code = error["code"].as_u64().or_else(|| error["code"].as_str()?.parse().ok()).unwrap_or(500);
    let message = error["message"].as_str().unwrap_or("no message");
    // Any answer that says when to come back is worth waiting for.
    let retry = after.is_some() || matches!(code, 408 | 409 | 425 | 429 | 500..=599);
    Failure { reason: format!("OpenRouter error {code}: {message}"), retry, after, pin_mismatch: false }
}

/// Convert stored messages to the request format.
fn wire(system: &str, messages: &[Value]) -> Vec<Value> {
    let text = |message: &Value| match &message["content"] {
        Value::String(text) => text.clone(),
        content => content.as_array().into_iter().flatten().filter_map(|block| block["text"].as_str()).collect::<Vec<_>>().join("\n"),
    };
    let mut wired = vec![json!({ "role": "system", "content": system })];
    wired.extend(messages.iter().map(|message| match message["role"].as_str() {
        Some("toolResult") => json!({ "role": "tool", "tool_call_id": message["toolCallId"], "content": text(message) }),
        Some("assistant") => {
            let calls: Vec<_> = message["content"].as_array().into_iter().flatten().filter(|block| block["type"] == "toolCall").map(|call| json!({
                "id": call["id"], "type": "function", "function": { "name": call["name"], "arguments": call["arguments"].to_string() },
            })).collect();
            let mut wire = json!({ "role": "assistant", "content": text(message) });
            if !calls.is_empty() { wire["tool_calls"] = json!(calls); }
            // Reasoning models need their own reasoning back between tool calls.
            for key in ["reasoning_details", "reasoning"] {
                if !message[key].is_null() { wire[key] = message[key].clone(); break; }
            }
            wire
        }
        _ => json!({ "role": "user", "content": text(message) }),
    }));
    wired
}

/// A reply put together from its stream events.
#[derive(Default)]
struct Reply {
    id: Value,
    provider: Option<String>,
    text: String,
    reasoning: String,
    details: Vec<Value>,
    calls: Vec<(String, String, String)>,
    finish: Option<String>,
    usage: Value,
}

impl Reply {
    fn add(&mut self, event: &Value, on_delta: &impl Fn(&str, &str)) {
        if self.id.is_null() {
            self.id = event["id"].clone();
        }
        if let Some(provider) = event["provider"].as_str() {
            self.provider = Some(provider.into());
        }
        if event["usage"].is_object() {
            self.usage = event["usage"].clone();
        }
        let choice = &event["choices"][0];
        if let Some(reason) = choice["finish_reason"].as_str() {
            self.finish = Some(reason.into());
        }
        let delta = &choice["delta"];
        if let Some(text) = delta["content"].as_str().filter(|text| !text.is_empty()) {
            self.text += text;
            on_delta("text", text);
        }
        if let Some(text) = delta["reasoning"].as_str().filter(|text| !text.is_empty()) {
            self.reasoning += text;
            on_delta("reasoning", text);
        }
        for detail in delta["reasoning_details"].as_array().into_iter().flatten() {
            self.add_detail(detail);
        }
        for call in delta["tool_calls"].as_array().into_iter().flatten() {
            let index = call["index"].as_u64().unwrap_or(0).min(255) as usize;
            if self.calls.len() <= index {
                self.calls.resize(index + 1, Default::default());
            }
            let (id, name, arguments) = &mut self.calls[index];
            if let Some(value) = call["id"].as_str().filter(|value| !value.is_empty()) {
                *id = value.into();
            }
            if let Some(value) = call["function"]["name"].as_str().filter(|value| !value.is_empty()) {
                *name = value.into();
            }
            if let Some(value) = call["function"]["arguments"].as_str() {
                arguments.push_str(value);
            }
        }
    }

    /// Parts of one detail share an index and a type. Their text is split over events.
    fn add_detail(&mut self, part: &Value) {
        let Some(fields) = part.as_object() else { return };
        let same = self
            .details
            .iter_mut()
            .rev()
            .find(|detail| !part["index"].is_null() && detail["index"] == part["index"] && detail["type"] == part["type"]);
        let Some(detail) = same else { return self.details.push(part.clone()) };
        for (key, value) in fields {
            match (key.as_str(), detail[key].as_str(), value.as_str()) {
                ("text" | "summary" | "data", Some(before), Some(more)) => detail[key] = json!(format!("{before}{more}")),
                _ if value.is_null() => {}
                _ => detail[key] = value.clone(),
            }
        }
    }

    fn finish(self, model: &str) -> Result<Value, Failure> {
        let finish = self.finish.as_deref().unwrap_or("");
        if finish == "error" || finish.is_empty() {
            return Err(failure("The provider did not complete the reply.", true));
        }
        let mut content = Vec::new();
        if !self.reasoning.is_empty() {
            content.push(json!({ "type": "thinking", "thinking": self.reasoning }));
        }
        if !self.text.is_empty() {
            content.push(json!({ "type": "text", "text": self.text }));
        }
        let mut called = false;
        for (id, name, arguments) in self.calls {
            if name.is_empty() {
                continue;
            }
            called = true;
            let id = if id.is_empty() { format!("call_{}", crate::engine::uuid()) } else { id };
            let parsed =
                serde_json::from_str::<Value>(if arguments.trim().is_empty() { "{}" } else { &arguments }).ok().filter(Value::is_object);
            let mut call = json!({ "type": "toolCall", "id": id, "name": name, "arguments": parsed.clone().unwrap_or(json!({})) });
            if parsed.is_none() {
                call["damaged"] = json!(true);
            }
            content.push(call);
        }
        let count = |value: &Value| value.as_u64().unwrap_or(0);
        let usage = &self.usage;
        // An unpriced reply cannot count as free against the run's spending limit.
        let cost = usage["cost"]
            .as_f64()
            .filter(|cost| cost.is_finite() && *cost >= 0.)
            .ok_or_else(|| failure("OpenRouter returned a completed reply without a valid usage.cost.", false))?;
        let (read, written) =
            (count(&usage["prompt_tokens_details"]["cached_tokens"]), count(&usage["prompt_tokens_details"]["cache_write_tokens"]));
        let mut message = json!({
            "role": "assistant", "content": content, "api": "openai-completions", "provider": "openrouter", "model": model,
            "servedBy": self.provider, "responseId": self.id,
            "usage": {
                "input": count(&usage["prompt_tokens"]).saturating_sub(read + written), "output": count(&usage["completion_tokens"]),
                "cacheRead": read, "cacheWrite": written, "totalTokens": count(&usage["total_tokens"]),
                "cost": { "total": cost },
            },
            "stopReason": if finish == "length" { "length" } else if called { "toolUse" } else { "stop" },
            "timestamp": now_ms(),
        });
        if !self.details.is_empty() {
            message["reasoning_details"] = json!(self.details);
        } else if !self.reasoning.is_empty() {
            message["reasoning"] = json!(self.reasoning);
        }
        Ok(message)
    }
}

/// The API key: `OPENROUTER_API_KEY`, or the key saved in Pi.
pub fn key(pi: Option<&Path>) -> Result<String, String> {
    if let Some(key) = std::env::var("OPENROUTER_API_KEY").ok().filter(|key| !key.trim().is_empty()) {
        return Ok(key.trim().into());
    }
    let saved = pi
        .and_then(|pi| read_json(&pi.join("auth.json")))
        .and_then(|auth| auth["openrouter"]["key"].as_str().map(String::from))
        // Pi also accepts a command or a variable name here. The harness runs neither.
        .filter(|key| key.starts_with("sk-"));
    saved.ok_or("Set OPENROUTER_API_KEY. The harness also accepts an OpenRouter key saved in Pi.".into())
}

fn read_json(path: &Path) -> Option<Value> {
    serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
}

/// Find the model and the provider pins that Pi's `models.json` has for it.
/// `reference` is an OpenRouter model ID, or that ID after the name of a Pi provider.
pub fn resolve(reference: &str, pins: Vec<String>, reasoning: Option<String>, pi: Option<&Path>) -> Result<Model, String> {
    let models = pi.and_then(|pi| read_json(&pi.join("models.json"))).unwrap_or(Value::Null);
    let providers = models["providers"].as_object().cloned().unwrap_or_default();
    let providers: Vec<_> =
        providers.iter().filter(|(_, provider)| provider["baseUrl"].as_str().is_some_and(|url| url.contains("openrouter.ai"))).collect();
    let (only, id) = match reference.split_once('/') {
        Some((name, rest)) if name == "openrouter" || providers.iter().any(|(known, _)| *known == name) => (Some(name), rest),
        _ => (None, reference),
    };
    let model = |pins| Ok(Model { id: id.into(), pins, reasoning: reasoning.clone() });
    if !pins.is_empty() {
        return model(pins);
    }
    let mut found: Vec<(&String, Vec<String>)> = Vec::new();
    for (name, provider) in providers {
        if only.is_some_and(|only| only != name) {
            continue;
        }
        for entry in provider["models"].as_array().into_iter().flatten().filter(|entry| entry["id"] == id) {
            let pins = &entry["compat"]["openRouterRouting"]["only"];
            let pins: Vec<_> = pins.as_array().into_iter().flatten().filter_map(|pin| pin.as_str().map(String::from)).collect();
            if !pins.is_empty() && !found.iter().any(|(_, known)| *known == pins) {
                found.push((name, pins));
            }
        }
    }
    match found.len() {
        0 => model(vec![]),
        1 => model(found.remove(0).1),
        _ => Err(format!(
            "Pi pins {id} to different providers: {}. Choose one with --provider.",
            found.iter().map(|(name, pins)| format!("{} ({name})", pins.join(", "))).collect::<Vec<_>>().join("; ")
        )),
    }
}

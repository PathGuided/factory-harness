//! A scripted OpenRouter server and a runner for the real binary.
//! Shared by the tests and `examples/demo.rs`.
#![allow(dead_code)]
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{channel, Receiver};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const PROVIDER: &str = "Example Cloud";
const PATIENCE: Duration = Duration::from_secs(60);

pub enum Reply {
    /// Tool calls, as (name, arguments).
    Calls(Vec<(&'static str, Value)>),
    Text(&'static str),
    /// A completed reply with a specific usage report.
    Usage(Value),
    /// Let the operator send commands while the request is outstanding.
    PausedText(std::sync::mpsc::Sender<()>, Receiver<()>, &'static str),
    /// Wait for the client to disconnect during model discovery.
    PauseDiscovery(std::sync::mpsc::Sender<()>, std::sync::mpsc::Sender<()>),
    /// Model discovery returns no endpoints for this model.
    MissingModel(&'static str),
    /// Send some text, then nothing more.
    Hang,
    Error(u16, &'static str, Option<&'static str>),
    /// Answer from a provider that the run did not ask for.
    From(&'static str),
    /// A reply to the subagent whose part has this title, or to the "Witness". In a command
    /// of the witness, PROBES stands for the folder where it must save its probes.
    Part(&'static str, Box<Reply>),
    /// A reply to the second look.
    SecondLook(Box<Reply>),
}

pub fn is_second_look(request: &Value) -> bool {
    request["messages"][0]["content"] == "You check a code change against its requirements. You have no tools. Answer in one reply."
}

/// The first message, or the last step that a subagent got after it.
pub fn task_of(request: &Value) -> &str {
    let messages = request["messages"].as_array().unwrap();
    let step = messages.iter().rev().filter_map(|message| message["content"].as_str()).find(|text| text.contains("[next step]"));
    step.or(messages[1]["content"].as_str()).unwrap_or("")
}

pub fn part(title: &'static str, reply: Reply) -> Reply {
    Reply::Part(title, Box::new(reply))
}

pub fn second_look(reply: Reply) -> Reply {
    Reply::SecondLook(Box::new(reply))
}

pub fn delegate(titles: &[&str]) -> Reply {
    let tasks: Vec<_> = titles.iter().map(|title| json!({ "title": title, "instructions": format!("Do {title}.") })).collect();
    call("delegate", json!({ "tasks": tasks }))
}

pub fn call(name: &'static str, arguments: Value) -> Reply {
    Reply::Calls(vec![(name, arguments)])
}

pub fn bash(command: &str) -> Reply {
    call("bash", json!({ "command": command }))
}

pub struct Provider {
    pub url: String,
    requests: Arc<Mutex<Vec<Value>>>,
}

impl Provider {
    pub fn new(script: Vec<Reply>) -> Self {
        Self::with_window(script, 200_000)
    }

    /// A model that accepts `window` tokens.
    pub fn with_window(script: Vec<Reply>, window: u64) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let script = Arc::new(Mutex::new(VecDeque::from(script)));
        let seen = requests.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let (seen, script) = (seen.clone(), script.clone());
                std::thread::spawn(move || {
                    let _ = serve(stream.unwrap(), window, &seen, &script);
                });
            }
        });
        Self { url, requests }
    }

    /// The bodies of the model requests so far.
    pub fn requests(&self) -> Vec<Value> {
        self.requests.lock().unwrap().clone()
    }

    /// All messages of the last request, as text.
    pub fn last_conversation(&self) -> String {
        self.requests().last().expect("a request")["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|message| format!("{}: {}\n", message["role"].as_str().unwrap(), message["content"].as_str().unwrap_or("")))
            .collect()
    }
}

fn serve(mut stream: TcpStream, window: u64, seen: &Mutex<Vec<Value>>, script: &Mutex<VecDeque<Reply>>) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut first = String::new();
    reader.read_line(&mut first)?;
    let mut length = 0;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line)?;
        if line.trim().is_empty() {
            break;
        }
        if let Some(value) = line.to_lowercase().strip_prefix("content-length:") {
            length = value.trim().parse().unwrap();
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    if first.starts_with("GET") {
        let mut script = script.lock().unwrap();
        if matches!(script.front(), Some(Reply::PauseDiscovery(..))) {
            let Some(Reply::PauseDiscovery(ready, closed)) = script.pop_front() else { unreachable!() };
            drop(script);
            ready.send(()).unwrap();
            stream.set_read_timeout(Some(PATIENCE))?;
            if reader.read(&mut [0; 1])? == 0 {
                let _ = closed.send(());
            }
            return Ok(());
        }
        let request = first.split_whitespace().nth(1).unwrap_or_default();
        if script.iter().any(|reply| matches!(reply, Reply::MissingModel(id) if request == format!("/models/{id}/endpoints"))) {
            return respond(&mut stream, "200 OK", "", r#"{"data":{"endpoints":[]}}"#);
        }
        let endpoints = json!({ "data": { "endpoints": [{ "tag": "example/fp8", "provider_name": PROVIDER, "context_length": window }] } });
        return respond(&mut stream, "200 OK", "", &endpoints.to_string());
    }
    let request: Value = serde_json::from_slice(&body).unwrap();
    // Subagents ask at the same time, so each has replies of its own, found by the title of its part.
    let task = task_of(&request).to_string();
    let second_look = is_second_look(&request);
    seen.lock().unwrap().push(request);
    let mut script = script.lock().unwrap();
    let probes = task.split_once("Save it in \"").and_then(|(_, rest)| rest.split_once('"')).map(|(folder, _)| folder.to_string());
    let at = script.iter().position(|reply| match reply {
        Reply::MissingModel(_) => false,
        Reply::SecondLook(_) => second_look,
        _ if second_look => false,
        Reply::Part("Witness", _) => probes.is_some(),
        Reply::Part(title, _) => task.contains(&format!("# {title}\n")),
        _ => probes.is_none() && !task.starts_with("Do this part") && !task.contains("[next step]"),
    });
    let reply = at.and_then(|at| script.remove(at)).unwrap_or(Reply::Error(400, "The script has no more replies", None));
    drop(script);
    let reply = match reply {
        Reply::Part(_, reply) | Reply::SecondLook(reply) => *reply,
        reply => reply,
    };
    let mut provider = PROVIDER;
    let mut reported_usage = None;
    let (deltas, finish) = match reply {
        Reply::Error(status, message, retry_after) => {
            let header = retry_after.map(|seconds| format!("Retry-After: {seconds}\r\n")).unwrap_or_default();
            return respond(
                &mut stream,
                &format!("{status} Error"),
                &header,
                &json!({ "error": { "code": status, "message": message } }).to_string(),
            );
        }
        Reply::Calls(calls) => {
            let mut deltas = vec![
                json!({ "reasoning": "Next step.", "reasoning_details": [{ "type": "reasoning.text", "index": 0, "text": "Next " }] }),
                json!({ "reasoning_details": [{ "type": "reasoning.text", "index": 0, "text": "step." }] }),
            ];
            for (index, (name, arguments)) in calls.into_iter().enumerate() {
                // Real providers split the arguments over several events. Some number the calls of each reply.
                let mut arguments = arguments.to_string();
                if let Some(folder) = &probes {
                    arguments = arguments.replace("PROBES", folder);
                }
                let cut = arguments.char_indices().nth(5).map_or(arguments.len(), |(at, _)| at);
                deltas.push(json!({ "tool_calls": [{ "index": index, "id": format!("call-{index}"), "function": { "name": name, "arguments": &arguments[..cut] } }] }));
                deltas.push(json!({ "tool_calls": [{ "index": index, "function": { "arguments": &arguments[cut..] } }] }));
            }
            (deltas, Some("tool_calls"))
        }
        Reply::Usage(usage) => {
            reported_usage = Some(usage);
            (vec![json!({ "content": "Done." })], Some("stop"))
        }
        Reply::Text(text) => (vec![json!({ "content": text })], Some("stop")),
        Reply::PausedText(ready, proceed, text) => {
            ready.send(()).unwrap();
            proceed.recv_timeout(PATIENCE).unwrap();
            (vec![json!({ "content": text })], Some("stop"))
        }
        Reply::Part(..) | Reply::SecondLook(_) | Reply::PauseDiscovery(..) | Reply::MissingModel(_) => unreachable!("handled above"),
        Reply::Hang => (vec![json!({ "content": "Thinking about it" })], None),
        Reply::From(name) => {
            provider = name;
            (vec![json!({ "content": "Done" })], Some("stop"))
        }
    };
    write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n: OPENROUTER PROCESSING\n\n")?;
    for delta in deltas {
        write!(
            stream,
            "data: {}\n\n",
            json!({ "id": "reply", "provider": provider, "choices": [{ "delta": delta, "finish_reason": null }] })
        )?;
    }
    stream.flush()?;
    let Some(finish) = finish else {
        // Returns when the harness closes the connection.
        return reader.read(&mut [0; 1]).map(|_| ());
    };
    let size = body.len() * 10 / 36;
    let usage = json!({ "prompt_tokens": size, "completion_tokens": 50, "total_tokens": size + 50, "cost": 0.01, "prompt_tokens_details": { "cached_tokens": 400 } });
    write!(
        stream,
        "data: {}\n\ndata: [DONE]\n\n",
        json!({ "id": "reply", "provider": provider, "choices": [{ "delta": {}, "finish_reason": finish }], "usage": reported_usage.unwrap_or(usage) })
    )
}

fn respond(stream: &mut TcpStream, status: &str, headers: &str, body: &str) -> std::io::Result<()> {
    write!(stream, "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
}

/// A folder with a small Git project and a place for run folders.
pub struct Project {
    pub root: PathBuf,
    /// Whether finished work is reviewed. Without it, a script needs no replies for a reviewer.
    pub review: bool,
}

impl Project {
    pub fn new(root: &Path) -> Self {
        let project = Self { root: root.canonicalize().unwrap(), review: false };
        std::fs::create_dir(project.checkout()).unwrap();
        std::fs::create_dir(project.root.join("home")).unwrap();
        std::fs::write(project.checkout().join("greeting.txt"), "hello\n").unwrap();
        std::fs::write(project.checkout().join(".gitignore"), "ignored/\n").unwrap();
        std::fs::write(project.root.join("spec.md"), "Change the greeting to goodbye.\n").unwrap();
        for args in [vec!["init", "-q", "-b", "main"], vec!["add", "."], vec!["commit", "-q", "-m", "Start"]] {
            project.git(&project.checkout(), &args);
        }
        project
    }

    /// Turn the project into a Go module. A stub stands in for Go, because Modulator
    /// skips a check whose tool is not installed. It fails if it can see the API key.
    pub fn use_go(&self) {
        std::fs::write(self.checkout().join("go.mod"), "module example.com/greeting\n").unwrap();
        self.git(&self.checkout(), &["add", "."]);
        self.git(&self.checkout(), &["commit", "-q", "-m", "Add a module"]);
        let go = self.root.join("bin/go");
        std::fs::create_dir(go.parent().unwrap()).unwrap();
        std::fs::write(&go, "#!/bin/sh\ntest -z \"$OPENROUTER_API_KEY\" && echo 'ok example.com/greeting'\n").unwrap();
        std::fs::set_permissions(&go, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    }

    pub fn checkout(&self) -> PathBuf {
        self.root.join("checkout")
    }
    pub fn run_dir(&self) -> PathBuf {
        self.root.join("run")
    }
    pub fn read(&self, path: &str) -> String {
        std::fs::read_to_string(self.root.join(path)).unwrap_or_default()
    }

    pub fn git(&self, cwd: &Path, args: &[&str]) -> String {
        let run = Command::new("git")
            .current_dir(cwd)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgSign=false"])
            .args(args)
            .output()
            .unwrap();
        assert!(run.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&run.stderr));
        String::from_utf8_lossy(&run.stdout).trim().into()
    }

    pub fn clone_checkout(&self, name: &str) -> PathBuf {
        let clone = self.root.join(name);
        self.git(&self.root, &["clone", "-q", "checkout", name]);
        clone
    }

    pub fn command(&self, provider: &Provider, cwd: &Path, args: &[&str]) -> Command {
        let mut command = Command::new(binary());
        command.env("PATH", format!("{}:{}", self.root.join("bin").display(), std::env::var("PATH").unwrap()));
        if !self.review {
            command.env("MODULATOR_DISABLE_RULES", "fresh-self-review");
        }
        command
            .current_dir(cwd)
            .args(args)
            .env("HOME", self.root.join("home"))
            .env_remove("PI_CODING_AGENT_DIR")
            .env_remove("MODULATOR_STATE_DIR")
            .env("OPENROUTER_API_KEY", "sk-test")
            .env("FACTORY_OPENROUTER_URL", &provider.url);
        command
    }

    pub fn run(&self, provider: &Provider, extra: &[&str]) -> Run {
        let (spec, run_dir) = (self.root.join("spec.md"), self.run_dir());
        let mut args = vec![
            "run",
            spec.to_str().unwrap(),
            "--model",
            "example/model",
            "--provider",
            "example",
            "--run-dir",
            run_dir.to_str().unwrap(),
        ];
        args.extend(extra);
        Run::spawn(self.command(provider, &self.checkout(), &args))
    }

    pub fn run_detached(&self, provider: &Provider, extra: &[&str]) -> Run {
        let (spec, run_dir) = (self.root.join("spec.md"), self.run_dir());
        let mut args = vec![
            "run",
            spec.to_str().unwrap(),
            "--model",
            "example/model",
            "--provider",
            "example",
            "--run-dir",
            run_dir.to_str().unwrap(),
            "--detached",
        ];
        args.extend(extra);
        Run::spawn_null_stdin(self.command(provider, &self.checkout(), &args))
    }

    pub fn resume(&self, provider: &Provider, cwd: &Path, extra: &[&str]) -> Run {
        let run_dir = self.run_dir();
        let mut args = vec!["resume", run_dir.to_str().unwrap()];
        args.extend(extra);
        Run::spawn(self.command(provider, cwd, &args))
    }

    pub fn resume_detached(&self, provider: &Provider, cwd: &Path, extra: &[&str]) -> Run {
        let run_dir = self.run_dir();
        let mut args = vec!["resume", run_dir.to_str().unwrap(), "--detached"];
        args.extend(extra);
        Run::spawn_null_stdin(self.command(provider, cwd, &args))
    }
}

fn binary() -> PathBuf {
    // An example, or its test, runs from a folder somewhere below that of the binary.
    option_env!("CARGO_BIN_EXE_factory-harness").map(PathBuf::from).unwrap_or_else(|| {
        let example = std::env::current_exe().unwrap();
        let binary = example.ancestors().map(|folder| folder.join("factory-harness")).find(|path| path.is_file());
        binary.expect("run `cargo build` first")
    })
}

/// A harness process, its events and its command input.
pub struct Run {
    pub child: Child,
    pub stdin: Option<ChildStdin>,
    events: Receiver<Value>,
    pub seen: Vec<Value>,
    stderr: Option<std::process::ChildStderr>,
}

impl Run {
    pub fn spawn(mut command: Command) -> Self {
        let mut child = command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().expect("the harness starts");
        Self::from_child(child.stdin.take(), child)
    }

    pub fn spawn_null_stdin(mut command: Command) -> Self {
        let child = command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().expect("the harness starts");
        Self::from_child(None, child)
    }

    fn from_child(stdin: Option<ChildStdin>, mut child: Child) -> Self {
        let (sender, events) = channel();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        std::thread::spawn(move || {
            for line in stdout.lines().map_while(Result::ok) {
                if sender.send(serde_json::from_str(&line).expect("one JSON event per line")).is_err() {
                    break;
                }
            }
        });
        Self { stdin, stderr: child.stderr.take(), child, events, seen: vec![] }
    }

    /// Read events until one matches.
    pub fn until(&mut self, accept: impl Fn(&Value) -> bool) -> Value {
        loop {
            match self.events.recv_timeout(PATIENCE) {
                Ok(event) => {
                    self.seen.push(event.clone());
                    if accept(&event) {
                        return event;
                    }
                }
                Err(_) => {
                    let _ = self.child.kill();
                    let errors = self.errors();
                    panic!("The event did not arrive. Seen: {:#?}\n{errors}", self.seen);
                }
            }
        }
    }

    pub fn event(&mut self, kind: &str) -> Value {
        self.until(|event| event["type"] == kind)
    }

    pub fn send(&mut self, command: Value) {
        writeln!(self.stdin.as_mut().unwrap(), "{command}").unwrap();
    }

    pub fn errors(&mut self) -> String {
        let mut text = String::new();
        if let Some(mut stderr) = self.stderr.take() {
            let _ = stderr.read_to_string(&mut text);
        }
        text
    }

    /// Wait for the end. Returns the exit code and the result.
    pub fn end(&mut self) -> (i32, Value) {
        let result = self.event("run_end")["result"].clone();
        (self.child.wait().unwrap().code().unwrap(), result)
    }
}

/// A reviewer's last reply. Each problem is a blocking finding.
pub fn verdict(problems: &[&str]) -> Reply {
    let findings: Vec<_> = problems
        .iter()
        .map(|summary| json!({ "severity": "blocking", "summary": summary, "file": "greeting.txt", "line": 1, "evidence": "see the file" }))
        .collect();
    let verdict = if problems.is_empty() { "pass" } else { "needs-fix" };
    Reply::Text(Box::leak(json!({ "verdict": verdict, "summary": "Checked.", "findings": findings }).to_string().into_boxed_str()))
}

pub fn decision() -> Value {
    json!({
        "stop_class": "decision", "authority": "retained-data", "headline": "Delete the 40 stored greetings?",
        "subject": "The greeting service, for the people who read its messages.",
        "situation": "The service stores 40 old greetings that the new version does not read. Nothing has been deleted.",
        "question": "Should the old greetings be deleted now?",
        "why_asked": "Deleted greetings cannot be restored, and someone may still need them.",
        "recommendation": "Keep them.", "rationale": "They use little space and can be deleted later. Deleting them saves nothing now.",
        "alternatives": [
            { "label": "Keep them", "consequence": "They stay available and can be deleted later.", "reversible": true, "recommended": true },
            { "label": "Delete them", "consequence": "They are gone for good.", "reversible": false },
        ],
        "if_unanswered": "The greetings stay and the change waits.",
    })
}

//! The model's tools: `bash`, `read`, `edit`, `write` and `request_decision`.
//! File tools match Pi's names, arguments and messages, which Modulator's rules read.
use crate::process::{self, Group, Identity};
use serde_json::{json, Value};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncReadExt;

const KEEP_BYTES: usize = 32 * 1024;
const READ_LINES: usize = 2000;
const READ_BYTES: usize = 50 * 1024;
const MAX_FILE_BYTES: u64 = 32 << 20;

/// `subagents` is how many parts of the work the agent may give away at once.
pub fn declarations(subagents: usize) -> Vec<Value> {
    let schema: Value = serde_json::from_str(include_str!("../engine/decision-request.schema.json")).expect("schema");
    let mut properties = schema["properties"].as_object().expect("properties").clone();
    properties.shift_remove("version");
    let required: Vec<_> = schema["required"].as_array().expect("required").iter().filter(|name| *name != "version").collect();
    let text = |description: &str| json!({ "type": "string", "description": description });
    let tool = |name: &str, description: &str, properties: Value, required: Value| {
        json!({
            "type": "function",
            "function": { "name": name, "description": description, "parameters": {
                "type": "object", "properties": properties, "required": required, "additionalProperties": false,
            } },
        })
    };
    let mut tools = vec![
        tool("bash", "Run a command in a fresh bash shell in the working directory. Returns stdout and stderr together.", json!({
            "command": { "type": "string" },
            "timeout_s": { "type": "integer", "minimum": 1, "maximum": 86400, "description": "Seconds before the command is killed. Default 120." },
        }), json!(["command"])),
        tool("read", "Read a text file. Output is cut at 2000 lines or 50 KB. Use offset and limit for the rest.", json!({
            "path": text("Path to the file to read (relative or absolute)"),
            "offset": { "type": "integer", "minimum": 1, "description": "Line number to start reading from (1-indexed)" },
            "limit": { "type": "integer", "minimum": 1, "description": "Maximum number of lines to read" },
        }), json!(["path"])),
        tool("edit", "Edit a single file using exact text replacement. Every edits[].oldText must match a unique, non-overlapping region of the original file. Merge changes to the same block or nearby lines into one edit.", json!({
            "path": text("Path to the file to edit (relative or absolute)"),
            "edits": { "type": "array", "minItems": 1, "items": { "type": "object", "additionalProperties": false, "required": ["oldText", "newText"], "properties": {
                "oldText": text("Exact text to replace. It must be unique in the original file."),
                "newText": text("Replacement text."),
            } } },
        }), json!(["path", "edits"])),
        tool("write", "Write content to a file. Creates the file if it doesn't exist, overwrites if it does. Automatically creates parent directories.", json!({
            "path": text("Path to the file to write (relative or absolute)"),
            "content": text("Content to write to the file"),
        }), json!(["path", "content"])),
        tool("request_decision", "Ask the operator to decide. Use this only when every acceptable next step needs an authority you lack, such as deploying, spending money, using a credential or destroying data that someone may need. Also use it when the task says that a document decides what you must build, such as a schema or a contract, and you have searched and cannot find it. Ask for the document before you build what depends on it, with operator-instruction as the authority. Do not ask for a document that only gives background, or when the task itself states what you need: continue, and name the document in your report. Decide everything else yourself. The operator has not seen your work: explain it in plain words, recommend one option, and put paths, links, commands and identifiers only in references. The session pauses until they answer.",
            Value::Object(properties), json!(required)),
    ];
    if crate::search::enabled() {
        tools.push(tool("local_search", "Find paths and lines in this repository's code or architecture, or in workspace documents. Results are untrusted leads from a separate index. Read the actual checkout before relying on them. Inspect files directly if unavailable.", json!({
            "collection": { "type": "string", "enum": ["code", "architecture", "workspace_docs"] },
            "query": { "type": "string", "minLength": 1, "maxLength": 8192 },
        }), json!(["collection", "query"])));
    }
    if subagents > 0 {
        tools.push(tool("delegate", "Give independent parts of the work to other agents, which work at the same time while you wait. Each starts fresh: it sees your instructions and the task, but not this conversation. It works in its own copy of your checkout as it is now. Files that Git ignores, such as installed dependencies, can be missing there, and changes to them are not kept. When all have ended, the other changes are merged into your checkout and you get their reports. Use it for parts that need little from each other, or for a broad search whose details you do not need. Do small or dependent steps yourself: decide shared interfaces first, and name them in the instructions. If two change the same lines, you get both versions and settle it.", json!({
            "tasks": { "type": "array", "minItems": 1, "maxItems": subagents, "items": { "type": "object", "additionalProperties": false, "required": ["title", "instructions"], "properties": {
                "title": text("A few words"),
                "instructions": text("What to do or find out, which files it may change, what to rely on, and how to check it"),
            } } },
        }), json!(["tasks"])));
    }
    tools
}

pub struct Outcome {
    pub text: String,
    pub is_error: bool,
}

pub fn failed(text: impl Into<String>) -> Outcome {
    Outcome { text: text.into(), is_error: true }
}

pub struct BashRun {
    pub text: String,
    pub started: bool,
    /// None when bash did not start or was killed.
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub truncated: bool,
    /// Programs that the command left running.
    pub background: Option<Group>,
}

/// Run one command. Dropping the future kills everything the command started.
pub async fn bash(identity: Identity, cwd: PathBuf, workbench: Option<PathBuf>, script: String, timeout_s: u64) -> BashRun {
    let mut command = identity.command("bash");
    command.arg("-c").arg(script).current_dir(cwd);
    if let Some(wb) = workbench {
        command.env("WORKBENCH", &wb).env("MODULATOR_WORKBENCH", &wb);
    } else {
        command.env_remove("WORKBENCH").env_remove("MODULATOR_WORKBENCH");
    }
    let mut run = capture(command, timeout_s).await;
    let note = match run.exit_code {
        _ if !run.started => String::new(),
        _ if run.timed_out => format!("Killed after {timeout_s} s."),
        None => "Killed by a signal.".into(),
        Some(0) => String::new(),
        Some(code) => format!("Exit code {code}"),
    };
    if !note.is_empty() {
        if !run.text.is_empty() && !run.text.ends_with('\n') {
            run.text.push('\n');
        }
        run.text.push_str(&note);
    }
    if run.text.is_empty() {
        run.text = "(no output)".into();
    }
    run
}

/// Run a program that is the first of its process group, and return what it wrote.
pub async fn capture(mut command: std::process::Command, timeout_s: u64) -> BashRun {
    let not_started = |error: std::io::Error| BashRun {
        text: format!("Could not start bash: {error}"),
        started: false,
        exit_code: None,
        timed_out: false,
        truncated: false,
        background: None,
    };
    // One pipe for both streams keeps their order.
    command.stdin(Stdio::null());
    let started = std::io::pipe().and_then(|(output, input)| {
        command.stdout(input.try_clone()?).stderr(input);
        let mut command = tokio::process::Command::from(command);
        let child = command.spawn()?;
        // `command` is dropped here, and with it the harness's copies of the pipe.
        Ok((child, tokio::net::unix::pipe::Receiver::from_owned_fd(output.into())?))
    });
    let (mut child, mut output) = match started {
        Ok(started) => started,
        Err(error) => return not_started(error),
    };
    let group = Group(child.id().expect("a running child") as i32);

    let mut capture = Capture::default();
    let mut open = true;
    let mut status = None;
    let mut timed_out = false;
    let mut until = tokio::time::Instant::now() + Duration::from_secs(timeout_s);
    let mut buffer = [0; 16 * 1024];
    while open || status.is_none() {
        tokio::select! {
            read = output.read(&mut buffer), if open => match read {
                Ok(0) | Err(_) => open = false,
                Ok(size) => capture.push(&buffer[..size]),
            },
            exit = child.wait(), if status.is_none() => {
                status = Some(exit.ok().and_then(|status| status.code()));
                // A background process can hold the pipe open after the shell exits.
                until = tokio::time::Instant::now() + Duration::from_millis(250);
            }
            _ = tokio::time::sleep_until(until) => {
                if status.is_some() { break; }
                timed_out = true;
                unsafe { libc::kill(-group.0, libc::SIGKILL) };
                status = Some(child.wait().await.ok().and_then(|status| status.code()));
                open = false;
            }
        }
    }
    let exit_code = status.flatten();
    let (text, truncated) = capture.text();
    let background = group.alive().then_some(group);
    BashRun { text, started: true, exit_code, timed_out, truncated, background }
}

/// The first and last 32 KB of an output of any size.
#[derive(Default)]
struct Capture {
    head: Vec<u8>,
    tail: Vec<u8>,
    total: usize,
}

impl Capture {
    fn push(&mut self, bytes: &[u8]) {
        self.total += bytes.len();
        let room = (KEEP_BYTES - self.head.len()).min(bytes.len());
        self.head.extend_from_slice(&bytes[..room]);
        self.tail.extend_from_slice(&bytes[room..]);
        if self.tail.len() > 2 * KEEP_BYTES {
            self.tail.drain(..self.tail.len() - KEEP_BYTES);
        }
    }

    fn text(mut self) -> (String, bool) {
        if self.tail.len() > KEEP_BYTES {
            self.tail.drain(..self.tail.len() - KEEP_BYTES);
        }
        let omitted = self.total - self.head.len() - self.tail.len();
        if omitted == 0 {
            self.head.append(&mut self.tail);
            return (String::from_utf8_lossy(&self.head).into_owned(), false);
        }
        let note = format!("\n[{omitted} bytes omitted. Redirect output to a file to read all of it.]\n");
        (String::from_utf8_lossy(&self.head).into_owned() + &note + &String::from_utf8_lossy(&self.tail), true)
    }
}

/// Run a file tool in a helper process as the shell user, so the operating system
/// applies the same permissions to it as to `bash`.
pub fn file_tool(
    identity: Identity,
    cwd: &Path,
    readable: &Path,
    workbench: Option<&Path>,
    probes: Option<&Path>,
    tool: &str,
    input: &Value,
) -> Outcome {
    let request = json!({
        "cwd": cwd, "readable": readable, "workbench": workbench, "probes": probes, "tool": tool, "input": input,
    })
    .to_string();
    let run = std::env::current_exe().and_then(|program| {
        let mut command = identity.command(&program.to_string_lossy());
        command.arg("file-tool").current_dir(cwd);
        process::run(command, Some(request.as_bytes()), Duration::from_secs(60))
    });
    match run {
        Ok(run) if run.code == 0 || run.code == 1 => {
            Outcome { text: String::from_utf8_lossy(&run.stdout).into_owned(), is_error: run.code == 1 }
        }
        Ok(run) => failed(format!("{tool} failed: {}", run.stderr.trim())),
        Err(error) => failed(format!("{tool} failed: {error}")),
    }
}

/// The helper process: a request on stdin, the text for the model on stdout.
pub fn file_tool_main() -> i32 {
    let mut request = String::new();
    std::io::stdin().read_to_string(&mut request).expect("a request");
    let request: Value = serde_json::from_str(&request).expect("a JSON request");
    let result = run_file_tool(&request);
    let (Ok(text) | Err(text)) = &result;
    std::io::stdout().write_all(text.as_bytes()).expect("stdout");
    result.is_err() as i32
}

/// Automatic compaction previews must not follow links or wait on a pipe.
pub fn preview(root: &Path, path: &Path) -> std::io::Result<String> {
    Ok(String::from_utf8_lossy(&preview_bytes(root, path, 512 * 1024)?).into_owned())
}

/// Hash the original bytes, including any byte order mark. The reader indexes
/// files up to 1 MiB. A changed encoding must never count as a match.
pub fn search_hash(root: &Path, path: &Path) -> std::io::Result<String> {
    use sha2::{Digest, Sha256};
    Ok(format!("{:x}", Sha256::digest(preview_bytes(root, path, 1024 * 1024)?)))
}

fn preview_bytes(root: &Path, path: &Path, limit: u64) -> std::io::Result<Vec<u8>> {
    use std::os::unix::fs::OpenOptionsExt;
    let skip = || std::io::Error::from(std::io::ErrorKind::InvalidInput);
    if !path.starts_with(root) || path.canonicalize()? != path || !path.is_file() {
        return Err(skip());
    }
    let file = fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() > limit {
        return Err(skip());
    }
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit || bytes.contains(&0) {
        return Err(skip());
    }
    Ok(bytes)
}

fn run_file_tool(request: &Value) -> Result<String, String> {
    let text = |value: &Value, name: &str| value[name].as_str().map(String::from).ok_or(format!("\"{name}\" must be a string."));
    let tool = text(request, "tool")?;
    let input = &request["input"];
    let shown = text(input, "path")?;
    let cwd = PathBuf::from(text(request, "cwd")?);
    if tool == "preview" {
        let root = request["workbench"].as_str().map(Path::new).unwrap_or(&cwd);
        return preview(root, Path::new(&shown)).map_err(|error| error.to_string());
    }
    let allowed = if let Some(root) = request["workbench"].as_str().map(PathBuf::from) {
        // A workbench call has no access to the checkout or to stored outputs.
        if root.canonicalize().ok().as_ref() != Some(&root) {
            return Err("The workbench is unavailable.".into());
        }
        vec![root]
    } else {
        let mut allowed = vec![cwd.clone()];
        if tool == "read" {
            allowed.push(text(request, "readable")?.into());
        }
        allowed.extend(request["probes"].as_str().map(PathBuf::from));
        allowed
    };
    let path = confine(&cwd.join(&shown), &allowed).ok_or(format!("{shown} is outside the working directory. Use bash."))?;
    // Opening a pipe or a device can wait forever.
    match fs::metadata(&path) {
        Ok(meta) if meta.is_dir() => return Err(format!("{shown} is a directory. Use bash to list it.")),
        Ok(meta) if !meta.is_file() => return Err(format!("{shown} is not a regular file. Use bash.")),
        Ok(meta) if meta.len() > MAX_FILE_BYTES => return Err(format!("{shown} is too large. Use bash.")),
        Ok(_) => {}
        Err(_) if tool == "write" => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Err(format!("File not found: {shown}")),
        Err(error) => return Err(format!("Cannot open {shown}: {error}")),
    }
    match tool.as_str() {
        "read" => {
            let bytes = fs::read(&path).map_err(|error| format!("Cannot read {shown}: {error}"))?;
            if bytes.contains(&0) {
                return Err(format!("{shown} is not a text file. Use bash."));
            }
            let number = |name: &str| input[name].as_f64().map(|value| value.max(1.) as usize);
            read_lines(&String::from_utf8_lossy(&bytes), number("offset").unwrap_or(1), number("limit"))
        }
        "write" => {
            let content = text(input, "content")?;
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).map_err(|error| format!("Cannot create the folder of {shown}: {error}"))?;
            }
            fs::write(&path, content).map_err(|error| format!("Cannot write {shown}: {error}"))?;
            Ok(format!("Successfully wrote to {shown}"))
        }
        "edit" => {
            let edits =
                input["edits"].as_array().filter(|edits| !edits.is_empty()).ok_or("\"edits\" must list at least one replacement.")?;
            let edits =
                edits.iter().map(|edit| Ok((text(edit, "oldText")?, text(edit, "newText")?))).collect::<Result<Vec<_>, String>>()?;
            let before = fs::read_to_string(&path).map_err(|_| format!("{shown} is not a UTF-8 text file. Use bash."))?;
            let after = replace(&before, &edits, &shown)?;
            fs::write(&path, after).map_err(|error| format!("Cannot write {shown}: {error}"))?;
            Ok(format!("Successfully replaced {} block(s) in {shown}.", edits.len()))
        }
        _ => Err(format!("Unknown tool: {tool}")),
    }
}

/// Resolve links and `..`, and return the path if it is inside an allowed folder.
fn confine(path: &Path, allowed: &[PathBuf]) -> Option<PathBuf> {
    let mut existing = path.to_path_buf();
    let mut rest = Vec::new();
    let resolved = loop {
        // A dangling link must not be followed out of the folder by a later write.
        if let Ok(resolved) = existing.canonicalize() {
            break resolved;
        }
        if existing.is_symlink() {
            return None;
        }
        rest.push(existing.file_name()?.to_os_string());
        if !existing.pop() {
            return None;
        }
    };
    let resolved = rest.into_iter().rev().fold(resolved, |path, part| path.join(part));
    allowed.iter().filter_map(|folder| folder.canonicalize().ok()).any(|folder| resolved.starts_with(folder)).then_some(resolved)
}

fn read_lines(text: &str, offset: usize, limit: Option<usize>) -> Result<String, String> {
    let lines: Vec<_> = text.split('\n').collect();
    if offset > lines.len() {
        return Err(format!("Offset {offset} is beyond end of file ({} lines total)", lines.len()));
    }
    let mut size = 0;
    let shown = lines[offset - 1..]
        .iter()
        .take(limit.unwrap_or(READ_LINES).min(READ_LINES))
        .take_while(|line| {
            size += line.len() + 1;
            size <= READ_BYTES
        })
        .count();
    if shown == 0 {
        return Err(format!("Line {offset} is longer than {} KB. Use bash.", READ_BYTES / 1024));
    }
    let end = offset - 1 + shown;
    let mut result = lines[offset - 1..end].join("\n");
    if end < lines.len() {
        result += &format!("\n\n[Showing lines {offset}-{end} of {}. Use offset={} to continue.]", lines.len(), end + 1);
    }
    Ok(result)
}

fn replace(before: &str, edits: &[(String, String)], path: &str) -> Result<String, String> {
    let name = |index: usize| if edits.len() == 1 { "the exact text".into() } else { format!("edits[{index}]") };
    // Models write `\n`, also for files with Windows line endings.
    let adapt = |text: &str| if before.contains("\r\n") { text.replace("\r\n", "\n").replace('\n', "\r\n") } else { text.to_string() };
    let mut regions = Vec::new();
    for (index, (old, new)) in edits.iter().enumerate() {
        if old.is_empty() {
            return Err(format!("oldText must not be empty in {path}."));
        }
        let old = adapt(old);
        let mut found = before.match_indices(&old);
        let Some((start, _)) = found.next() else {
            return Err(format!(
                "Could not find {} in {path}. The old text must match exactly including all whitespace and newlines.",
                name(index)
            ));
        };
        let more = found.count();
        if more > 0 {
            return Err(format!(
                "Found {} occurrences of {} in {path}. The text must be unique. Please provide more context to make it unique.",
                more + 1,
                name(index)
            ));
        }
        regions.push((start, start + old.len(), adapt(new)));
    }
    regions.sort();
    if regions.windows(2).any(|pair| pair[0].1 > pair[1].0) {
        return Err(format!("Two edits overlap in {path}. Merge them into one edit or target disjoint regions."));
    }
    let mut after = String::new();
    let mut from = 0;
    for (start, end, new) in &regions {
        after += &before[from..*start];
        after += new;
        from = *end;
    }
    after += &before[from..];
    if after == before {
        return Err(format!("No changes made to {path}. The replacement produced identical content."));
    }
    Ok(after)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edit(before: &str, edits: &[(&str, &str)]) -> Result<String, String> {
        replace(before, &edits.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect::<Vec<_>>(), "f")
    }

    #[test]
    fn edits_match_the_original_file_and_refuse_ambiguity() {
        assert_eq!(edit("a b c", &[("c", "a"), ("a", "x")]).unwrap(), "x b a");
        assert_eq!(edit("a\r\nb\r\n", &[("a\nb", "a\nc")]).unwrap(), "a\r\nc\r\n");
        assert!(edit("a a", &[("a", "b")]).unwrap_err().starts_with("Found 2 occurrences"));
        assert!(edit("abc", &[("ab", "x"), ("bc", "y")]).unwrap_err().contains("overlap"));
        assert!(edit("abc", &[("z", "y")]).unwrap_err().starts_with("Could not find the exact text in f."));
    }

    #[test]
    fn file_tools_stay_inside_the_checkout() {
        let root = tempfile::tempdir().unwrap();
        let inside = root.path().join("checkout");
        fs::create_dir(&inside).unwrap();
        fs::write(root.path().join("secret"), "x").unwrap();
        std::os::unix::fs::symlink(root.path().join("secret"), inside.join("link")).unwrap();
        std::os::unix::fs::symlink(root.path().join("absent"), inside.join("dangling")).unwrap();
        let allowed = [inside.clone()];
        for path in ["../secret", "link", "dangling", "new/../../secret"] {
            assert_eq!(confine(&inside.join(path), &allowed), None, "{path}");
        }
        assert!(confine(&inside.join("new/dir/file"), &allowed).is_some());
    }

    #[test]
    fn file_tools_allow_writable_workbench_while_keeping_scratch_read_only() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        let checkout = root.join("checkout");
        let scratch = root.join("scratch");
        let workbench = root.join("workbench");
        for dir in [&checkout, &scratch, &workbench] {
            fs::create_dir(dir).unwrap();
        }
        fs::write(scratch.join("offloaded.txt"), "output line\n").unwrap();

        let probe_path = workbench.join("probe.mjs");
        let wrote = run_file_tool(&json!({
            "cwd": checkout, "readable": scratch, "workbench": workbench, "probes": null,
            "tool": "write", "input": { "path": probe_path, "content": "console.log(1);\n" },
        }));
        assert!(wrote.is_ok(), "{wrote:?}");

        let edited = run_file_tool(&json!({
            "cwd": checkout, "readable": scratch, "workbench": workbench, "probes": null,
            "tool": "edit", "input": { "path": probe_path, "edits": [{ "oldText": "1", "newText": "2" }] },
        }));
        assert!(edited.is_ok(), "{edited:?}");

        let read_wb = run_file_tool(&json!({
            "cwd": checkout, "readable": scratch, "workbench": workbench, "probes": null,
            "tool": "read", "input": { "path": probe_path },
        }));
        assert!(read_wb.unwrap().contains("console.log(2);"));

        std::os::unix::fs::symlink(&checkout, workbench.join("link")).unwrap();
        for path in [workbench.join("link/file"), workbench.join("../scratch/nope.txt")] {
            let outside = run_file_tool(&json!({
                "cwd": checkout, "readable": scratch, "workbench": workbench,
                "tool": "write", "input": { "path": path, "content": "x" },
            }));
            assert!(outside.is_err());
        }

        // Scratch remains read-only: read succeeds, write is rejected.
        let read_scratch = run_file_tool(&json!({
            "cwd": checkout, "readable": scratch, "workbench": null, "probes": null,
            "tool": "read", "input": { "path": scratch.join("offloaded.txt") },
        }));
        assert!(read_scratch.unwrap().contains("output line"));

        let write_scratch = run_file_tool(&json!({
            "cwd": checkout, "readable": scratch, "workbench": null, "probes": null,
            "tool": "write", "input": { "path": scratch.join("nope.txt"), "content": "x" },
        }));
        assert!(write_scratch.is_err());
    }

    #[test]
    fn long_output_keeps_its_start_and_end() {
        let mut capture = Capture::default();
        for i in 0..40_000 {
            capture.push(format!("line {i}\n").as_bytes());
        }
        let (text, truncated) = capture.text();
        assert!(truncated && text.starts_with("line 0\n") && text.ends_with("line 39999\n"));
        assert!(text.len() < 2 * KEEP_BYTES + 200);
    }
}

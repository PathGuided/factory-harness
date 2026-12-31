//! Modulator's rule engine, unchanged, inside an embedded QuickJS runtime.
//! `engine/entry.mjs` lists the functions it offers. JSON goes in and out.
use crate::process::{self, Identity};
use rquickjs::convert::{Coerced, List};
use rquickjs::loader::{ImportAttributes, Loader, Resolver};
use rquickjs::{CatchResultExt, Context, Ctx, FromJs, Function, Module, Object, Persistent, Promise, Runtime, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::sync::OnceLock;
use std::time::Duration;

type Json = serde_json::Value;

const ENGINE: &str = include_str!("../engine/modulator.mjs");
const GLOBALS: &str = include_str!("../engine/shims/globals.js");
const SHIMS: &[(&str, &str)] = &[
    ("node:child_process", include_str!("../engine/shims/child_process.js")),
    ("node:crypto", include_str!("../engine/shims/crypto.js")),
    ("node:fs", include_str!("../engine/shims/fs.js")),
    ("node:fs/promises", include_str!("../engine/shims/fs_promises.js")),
    ("node:module", include_str!("../engine/shims/module.js")),
    ("node:os", include_str!("../engine/shims/os.js")),
    ("node:path", include_str!("../engine/shims/path.js")),
    ("node:readline", include_str!("../engine/shims/readline.js")),
    ("node:url", include_str!("../engine/shims/url.js")),
    ("node:util", include_str!("../engine/shims/util.js")),
    ("node:vm", include_str!("../engine/shims/vm.js")),
];

/// Bundled packs and schemas appear below this path. The engine finds them
/// relative to its own file, as it does in Modulator's source tree.
const ROOT: &str = "/.factory-harness-engine";
const MEMORY_LIMIT: usize = 512 << 20;

fn assets() -> &'static BTreeMap<String, String> {
    static ASSETS: OnceLock<BTreeMap<String, String>> = OnceLock::new();
    ASSETS.get_or_init(|| {
        let files: Json = serde_json::from_str(include_str!("../engine/assets.json")).expect("engine assets");
        let files = files.as_object().expect("engine assets").iter();
        files.map(|(path, text)| (path.clone(), text.as_str().expect("asset text").to_string())).collect()
    })
}

pub fn versions() -> Json {
    serde_json::from_str(include_str!("../engine/versions.json")).expect("engine versions")
}

struct Shims;

impl Resolver for Shims {
    fn resolve<'js>(&mut self, _: &Ctx<'js>, base: &str, name: &str, _: Option<ImportAttributes<'js>>) -> rquickjs::Result<String> {
        if SHIMS.iter().any(|(shim, _)| *shim == name) {
            Ok(name.into())
        } else {
            Err(rquickjs::Error::new_resolving(base, name))
        }
    }
}

impl Loader for Shims {
    fn load<'js>(&mut self, ctx: &Ctx<'js>, name: &str, _: Option<ImportAttributes<'js>>) -> rquickjs::Result<Module<'js>> {
        let (_, source) = SHIMS.iter().find(|(shim, _)| *shim == name).ok_or_else(|| rquickjs::Error::new_loading(name))?;
        Module::declare(ctx.clone(), name, *source)
    }
}

pub struct Engine {
    // Declared before the runtime, because it must be dropped first.
    exports: Persistent<Object<'static>>,
    context: Context,
    _runtime: Runtime,
}

impl Engine {
    pub fn load(identity: Identity, cwd: &Path) -> Result<Self, String> {
        let text = |error: rquickjs::Error| format!("The rule engine did not load: {error}");
        let runtime = Runtime::new().map_err(text)?;
        runtime.set_max_stack_size(4 << 20);
        runtime.set_memory_limit(MEMORY_LIMIT);
        runtime.set_loader(Shims, Shims);
        let context = Context::full(&runtime).map_err(text)?;
        let exports = context.with(|ctx| {
            let load = || -> rquickjs::Result<_> {
                ctx.globals().set("__host", host(&ctx, identity, cwd)?)?;
                ctx.eval::<(), _>(GLOBALS)?;
                let module = Module::declare(ctx.clone(), "engine", ENGINE)?;
                module.meta()?.set("url", format!("file://{ROOT}/src/harness/engine.mjs"))?;
                let (module, done) = module.eval()?;
                done.finish::<()>()?;
                Ok(Persistent::save(&ctx, module.namespace()?))
            };
            load().catch(&ctx).map_err(|error| format!("The rule engine did not load: {error}"))
        })?;
        Ok(Self { exports, context, _runtime: runtime })
    }

    /// Call one function of `engine/entry.mjs`.
    pub fn call(&self, name: &str, input: &Json) -> Result<Json, String> {
        self.context.with(|ctx| {
            let run = || -> rquickjs::Result<Option<String>> {
                let function: Function = self.exports.clone().restore(&ctx)?.get(name)?;
                let input = ctx.json_parse(input.to_string())?;
                let mut result: Value = if name == "shorten" {
                    let shorten: Function = ctx.globals().get("__shorten")?;
                    shorten.call((function, input))?
                } else {
                    function.call((input,))?
                };
                if let Some(promise) = result.as_promise() {
                    result = Promise::finish(promise)?;
                }
                ctx.json_stringify(result)?.map(|text| text.to_string()).transpose()
            };
            let text = run().catch(&ctx).map_err(|error| format!("The rule engine failed in {name}: {error}"))?;
            text.map(|text| serde_json::from_str(&text))
                .transpose()
                .map(|value| value.unwrap_or(Json::Null))
                .map_err(|error| format!("Invalid JSON from the rule engine in {name}: {error}"))
        })
    }
}

/// `[error code, value]`. A null code means success.
type Reply<T> = List<(Option<String>, Option<T>)>;

fn reply<T>(result: std::io::Result<T>) -> Reply<T> {
    match result {
        Ok(value) => List((None, Some(value))),
        Err(error) => List((Some(code(&error).into()), None)),
    }
}

fn code(error: &std::io::Error) -> &'static str {
    match error.raw_os_error() {
        Some(libc::ENOENT) => "ENOENT",
        Some(libc::ENOTDIR) => "ENOTDIR",
        Some(libc::EEXIST) => "EEXIST",
        Some(libc::EISDIR) => "EISDIR",
        Some(libc::ENOTEMPTY) => "ENOTEMPTY",
        Some(libc::EINVAL) => "EINVAL",
        Some(libc::ELOOP) => "ELOOP",
        Some(libc::EACCES) => "EACCES",
        Some(libc::EPERM) => "EPERM",
        Some(libc::ENAMETOOLONG) => "ENAMETOOLONG",
        Some(libc::ETIMEDOUT) => "ETIMEDOUT",
        Some(libc::ENOBUFS) => "ENOBUFS",
        _ => "EIO",
    }
}

fn missing() -> std::io::Error {
    std::io::Error::from_raw_os_error(libc::ENOENT)
}

/// The path inside the bundled assets, if it is one.
fn bundled(path: &str) -> Option<&str> {
    path.strip_prefix(ROOT).map(|rest| rest.trim_matches('/'))
}

fn bundled_names(dir: &str) -> std::io::Result<Vec<String>> {
    let prefix = format!("{dir}/");
    let names: BTreeSet<_> = assets().keys().filter_map(|path| path.strip_prefix(&prefix)?.split('/').next()).collect();
    if names.is_empty() {
        Err(missing())
    } else {
        Ok(names.into_iter().map(String::from).collect())
    }
}

fn read(path: String) -> std::io::Result<Vec<u8>> {
    match bundled(&path) {
        Some(asset) => assets().get(asset).map(|text| text.clone().into_bytes()).ok_or_else(missing),
        None => fs::read(path),
    }
}

type Stat = (&'static str, f64, f64, f64, f64, f64, u32, f64);

fn stat(path: String, follow: bool) -> std::io::Result<List<Stat>> {
    if let Some(asset) = bundled(&path) {
        return match assets().get(asset) {
            Some(text) => Ok(List(("file", text.len() as f64, 0., 0., 0., 0., 0o444, 1.))),
            None => bundled_names(asset).map(|_| List(("dir", 0., 0., 0., 0., 0., 0o555, 1.))),
        };
    }
    let meta = if follow { fs::metadata(path)? } else { fs::symlink_metadata(path)? };
    let kind = if meta.is_file() {
        "file"
    } else if meta.is_dir() {
        "dir"
    } else if meta.is_symlink() {
        "link"
    } else {
        "other"
    };
    let ms = |seconds: i64, nanos: i64| seconds as f64 * 1e3 + nanos as f64 / 1e6;
    Ok(List((
        kind,
        meta.len() as f64,
        ms(meta.mtime(), meta.mtime_nsec()),
        ms(meta.ctime(), meta.ctime_nsec()),
        meta.ino() as f64,
        meta.dev() as f64,
        meta.mode(),
        meta.nlink() as f64,
    )))
}

fn readdir(path: String) -> std::io::Result<Vec<String>> {
    if let Some(dir) = bundled(&path) {
        return bundled_names(dir);
    }
    let mut names =
        fs::read_dir(path)?.map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned())).collect::<std::io::Result<Vec<_>>>()?;
    names.sort();
    Ok(names)
}

fn write(path: String, data: String, flag: String, mode: u32) -> std::io::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true).mode(mode);
    match flag.as_str() {
        "w" => options.create(true).truncate(true),
        "wx" => options.create_new(true),
        "a" => options.create(true).append(true),
        "ax" => options.create_new(true).append(true),
        _ => return Err(std::io::Error::from_raw_os_error(libc::EINVAL)),
    };
    options.open(path)?.write_all(data.as_bytes())
}

fn access(path: String, mode: i32) -> std::io::Result<()> {
    let path = std::ffi::CString::new(path)?;
    if unsafe { libc::access(path.as_ptr(), mode) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

pub fn uuid() -> String {
    let mut bytes = [0u8; 16];
    std::io::Read::read_exact(&mut fs::File::open("/dev/urandom").expect("/dev/urandom"), &mut bytes).expect("random bytes");
    bytes[6] = bytes[6] & 0x0f | 0x40;
    bytes[8] = bytes[8] & 0x3f | 0x80;
    let hex = hex(&bytes);
    format!("{}-{}-{}-{}-{}", &hex[..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..])
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The functions that the files in `engine/shims` use.
fn host<'js>(ctx: &Ctx<'js>, identity: Identity, cwd: &Path) -> rquickjs::Result<Object<'js>> {
    let host = Object::new(ctx.clone())?;
    macro_rules! provide {
        ($name:literal, $function:expr) => {
            host.set($name, Function::new(ctx.clone(), $function)?)?
        };
    }
    let path_text = |path: std::path::PathBuf| path.to_string_lossy().into_owned();
    let cwd = path_text(cwd.to_path_buf());
    let env: HashMap<String, String> = Identity::default().env().into_iter().collect();

    // Tell the model which Node its commands get, not which engine runs the rules.
    let mut node = identity.command("node");
    node.arg("--version");
    let node = process::run(node, None, Duration::from_secs(10)).ok().filter(|run| run.code == 0);
    host.set("nodeVersion", node.map_or("not installed".into(), |run| String::from_utf8_lossy(&run.stdout).trim().to_string()))?;
    host.set("platform", if cfg!(target_os = "macos") { "darwin" } else { std::env::consts::OS })?;
    host.set("arch", if cfg!(target_arch = "aarch64") { "arm64" } else { "x64" })?;
    host.set("pid", std::process::id())?;

    let checkout = std::path::PathBuf::from(&cwd);
    provide!("preview", move |path: String, workbench: Option<String>| {
        let path = Path::new(&path);
        let workbench = workbench.as_deref().map(Path::new).filter(|dir| path.starts_with(dir));
        let root = workbench.unwrap_or(&checkout);
        if identity.user.is_none() && identity.sandbox.is_none() {
            return reply(crate::tools::preview(root, path));
        }
        let input = serde_json::json!({ "path": path });
        let result = crate::tools::file_tool(identity, &checkout, &checkout, workbench, None, "preview", &input);
        reply(if result.is_error { Err(missing()) } else { Ok(result.text) })
    });
    provide!("cwd", move || cwd.clone());
    provide!("env", move || env.clone());
    provide!("warn", |text: String| crate::note(text.trim_end()));
    provide!("uuid", uuid);
    provide!("byteLength", |text: Lossy| text.0.len());
    provide!("encode", |text: Lossy| text.0.into_bytes());
    provide!("decode", |bytes: Vec<u8>| String::from_utf8_lossy(&bytes).into_owned());
    provide!("sha256", |bytes: Vec<u8>| hex(&Sha256::digest(bytes)));
    provide!("stat", |path: String, follow: bool| reply(stat(path, follow)));
    provide!("access", |path: String, mode: i32| reply(access(path, mode)));
    provide!("readText", |path: String| reply(read(path).map(|bytes| String::from_utf8_lossy(&bytes).into_owned())));
    provide!("readBytes", |path: String| reply(read(path)));
    provide!("readdir", |path: String| reply(readdir(path)));
    provide!("realpath", move |path: String| {
        reply(if bundled(&path).is_some() { Ok(path) } else { fs::canonicalize(path).map(path_text) })
    });
    provide!("readlink", move |path: String| reply(fs::read_link(path).map(path_text)));
    provide!("mkdir", |path: String, recursive: bool, mode: u32| {
        reply(fs::DirBuilder::new().recursive(recursive).mode(mode).create(path))
    });
    provide!("write", |path: String, data: Lossy, flag: String, mode: u32| reply(write(path, data.0, flag, mode)));
    provide!("rename", |from: String, to: String| reply(fs::rename(from, to)));
    provide!("remove", |path: String, dir: bool| reply(if dir { fs::remove_dir(path) } else { fs::remove_file(path) }));
    provide!("exec", move |file: String,
                           args: Vec<String>,
                           cwd: String,
                           env: HashMap<String, String>,
                           input: Option<String>,
                           timeout: u32,
                           capture: List<(u32, bool, bool)>| {
        let mut command = identity.command(&file);
        command.args(args).current_dir(cwd).envs(env);
        let timeout = Duration::from_millis(if timeout == 0 { 60_000 } else { timeout.into() });
        let List((max_buffer, ignore_stdout, ignore_stderr)) = capture;
        let capture = process::Capture { max_bytes: max_buffer as usize, ignore_stdout, ignore_stderr };
        match process::run_with_capture(command, input.as_ref().map(|text| text.as_bytes()), timeout, capture) {
            Ok(run) => List((None, run.code, String::from_utf8_lossy(&run.stdout).into_owned(), run.stderr)),
            Err(error) => List((Some(code(&error)), -1, String::new(), error.to_string())),
        }
    });
    Ok(host)
}

/// JavaScript text can hold half of a surrogate pair, for example after `slice`.
/// Node replaces it when it encodes the text, so do the same.
struct Lossy(String);

impl<'js> FromJs<'js> for Lossy {
    fn from_js(ctx: &Ctx<'js>, value: Value<'js>) -> rquickjs::Result<Self> {
        if let Ok(text) = value.get::<Coerced<String>>() {
            return Ok(Self(text.0));
        }
        ctx.catch();
        let well_formed: Function = ctx.eval("text => String(text).toWellFormed()")?;
        well_formed.call((value,)).map(Self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::process::Command;

    /// Runs the same bundle in Node and prints one result per line.
    const NODE: &str = r#"
        import { readFileSync } from 'node:fs';
        import { execFileSync } from 'node:child_process';
        const engine = await import(process.argv[2]);
        for (const [name, input] of JSON.parse(readFileSync(process.argv[3], 'utf8'))) {
          if (name === 'sh') execFileSync('bash', ['-c', input]);
          else console.log(JSON.stringify([await engine[name](input), await engine.drain()]));
        }
    "#;

    fn step(trace: &mut Vec<Json>, id: usize, name: &str, input: Json, effect: &str, output: &str, code: i32) {
        let (id, text) = (format!("c{id}"), json!([{ "type": "text", "text": output }]));
        trace.push(json!(["turnStart", null]));
        trace.push(json!(["messageEnd", { "role": "assistant", "content": [{ "type": "toolCall", "id": id, "name": name, "arguments": input }],
            "usage": { "input": 10, "output": 10, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 20 }, "stopReason": "toolUse", "timestamp": 1 }]));
        trace.push(json!(["toolCall", { "toolCallId": id, "toolName": name, "input": input }]));
        trace.push(json!(["sh", effect]));
        let mut result = json!({ "toolCallId": id, "toolName": name, "input": input, "content": text, "isError": code != 0 });
        if name == "bash" {
            for (key, value) in [("exitCode", json!(code)), ("timedOut", json!(false)), ("cancelled", json!(false))] {
                result[key] = value;
            }
        }
        trace.push(json!(["toolResult", result]));
        trace.push(json!(["turnEnd", null]));
    }

    /// Replaces what differs between any two runs.
    fn stable(line: &str) -> Json {
        fn walk(value: &mut Json) {
            match value {
                Json::Object(fields) => {
                    for key in ["timestamp", "time", "duration_ms", "elapsed_ms", "delivery_id", "id"] {
                        fields.shift_remove(key);
                    }
                    fields.values_mut().for_each(walk);
                }
                Json::Array(items) => items.iter_mut().for_each(walk),
                // Storage folders have random names.
                Json::String(text) => {
                    let parts: Vec<_> =
                        text.split('/').map(|part| if part.starts_with("s-") && part.len() == 38 { "s-*" } else { part }).collect();
                    *text = parts.join("/");
                }
                _ => {}
            }
        }
        let mut value = serde_json::from_str(line).expect("JSON");
        walk(&mut value);
        value
    }

    fn review_after_twenty_minutes(max_elapsed_ms: Option<u64>, follow_up: bool) -> Json {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        let checkout = root.join("checkout");
        fs::create_dir(&checkout).unwrap();
        fs::create_dir(root.join("scratch")).unwrap();
        let git = |args: &[&str]| assert!(Command::new("git").args(args).current_dir(&checkout).status().unwrap().success());
        git(&["init", "-q"]);
        let identity = ["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgSign=false"];
        git(&[&identity[..], &["commit", "--allow-empty", "-qm", "base"]].concat());
        if let Some(ms) = max_elapsed_ms {
            let config = json!({
                "schema_version": "pathguided-modulator-config/v2",
                "budgets": { "parent_task_limits": { "max_elapsed_ms": ms } }
            });
            fs::create_dir(checkout.join(".modulator")).unwrap();
            fs::write(checkout.join(".modulator/config.json"), config.to_string()).unwrap();
        }
        fs::write(checkout.join("greeting.txt"), if follow_up { "Hello" } else { "Hello!" }).unwrap();

        let engine = Engine::load(Identity::default(), &checkout).unwrap();
        engine
            .call(
                "start",
                &json!({
                    "role": "build", "selfReview": true, "cwd": checkout, "repoPath": checkout, "scratchDir": root.join("scratch"),
                    "model": "openrouter/example/model", "sessionId": "s", "tools": ["bash", "read", "write"], "stacks": [],
                }),
            )
            .unwrap();
        let request_review = || {
            let attempt = engine.call("finish", &json!({"report": "Done.", "requirements": "Add a greeting with punctuation."})).unwrap();
            assert!(attempt["review"].is_object(), "{attempt}");
        };
        request_review();
        if follow_up {
            let finding = json!({"severity": "blocking", "summary": "Missing punctuation", "path": "greeting.txt", "line": 1});
            let result = engine.call("reviewed", &json!({"verdict": "needs-fix", "findings": [finding]})).unwrap();
            assert!(result["refused"].is_string(), "{result}");
            fs::write(checkout.join("greeting.txt"), "Hello!").unwrap();
            request_review();
        }
        // Advance only the embedded clock while Rust is running the review.
        engine.context.with(|ctx| ctx.eval::<(), _>("const before = Date.now(); Date.now = () => before + 20 * 60_000")).unwrap();
        engine.call("reviewed", &json!({"verdict": "pass", "findings": []})).unwrap()
    }

    // cargo test --bin factory-harness a_long_review_keeps_its_verdict
    #[test]
    fn a_long_review_keeps_its_verdict() {
        let result = review_after_twenty_minutes(None, false);
        assert_eq!(result["reviewed"], true, "{result}");
    }

    // cargo test --bin factory-harness a_long_review_after_a_repair_keeps_its_verdict
    #[test]
    fn a_long_review_after_a_repair_keeps_its_verdict() {
        let result = review_after_twenty_minutes(None, true);
        assert_eq!(result["reviewed"], true, "{result}");
    }

    // cargo test --bin factory-harness a_long_review_can_use_a_month_long_budget
    #[test]
    fn a_long_review_can_use_a_month_long_budget() {
        let result = review_after_twenty_minutes(Some(30 * 86_400_000), false);
        assert_eq!(result["reviewed"], true, "{result}");
    }

    // cargo test --bin factory-harness a_long_review_respects_the_parent_deadline
    #[test]
    fn a_long_review_respects_the_parent_deadline() {
        let result = review_after_twenty_minutes(Some(5 * 60_000), false);
        assert_eq!(result["reviewed"], false, "{result}");
        assert!(result["blocked"].as_str().unwrap().contains("time budget"), "{result}");
    }

    // cargo test --bin factory-harness append_file_sync_shim_appends_without_truncating
    #[test]
    fn append_file_sync_shim_appends_without_truncating() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        let target = root.join("events.jsonl");
        let engine = Engine::load(Identity::default(), &root).unwrap();
        let out: Json = engine.context.with(|ctx| {
            let script = format!(
                r#"
                    import {{ appendFileSync, readFileSync }} from 'node:fs';
                    const target = {target:?};
                    appendFileSync(target, 'first\n');
                    appendFileSync(target, 'second\n', 'utf8');
                    appendFileSync(target, 'third\n', {{ flag: 'a', mode: 0o600 }});
                    let axError = null;
                    try {{ appendFileSync(target, 'nope\n', {{ flag: 'ax' }}); }}
                    catch (error) {{ axError = error.code; }}
                    export const report = JSON.stringify({{
                      content: readFileSync(target, 'utf8'),
                      axError,
                    }});
                "#,
                target = target.to_string_lossy()
            );
            let module = Module::declare(ctx.clone(), "test_append_file_sync", script).unwrap();
            let (module, done) = module.eval().unwrap();
            done.finish::<()>().unwrap();
            let report: String = module.get("report").unwrap();
            serde_json::from_str(&report).unwrap()
        });
        assert_eq!(out["content"], "first\nsecond\nthird\n");
        assert_eq!(out["axError"], "EEXIST");
    }

    // cargo test --bin factory-harness spawn_sync_shim_runs_synchronously
    #[test]
    fn spawn_sync_shim_runs_synchronously() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        let engine = Engine::load(Identity::default(), &root).unwrap();
        let out: Json = engine.context.with(|ctx| {
            let module = Module::declare(
                ctx.clone(),
                "test_spawn_sync",
                r#"
                    import { execFileSync, spawnSync, spawn } from 'node:child_process';
                    let execOverflow;
                    try { execFileSync('sh', ['-c', 'printf hello'], { maxBuffer: 4 }); }
                    catch (error) { execOverflow = error.code; }
                    const ok = spawnSync('sh', ['-c', 'printf hello; printf err >&2'], {
                      encoding: 'utf8',
                      stdio: ['ignore', 'pipe', 'ignore'],
                      maxBuffer: 5,
                    });
                    const overflow = spawnSync('sh', ['-c', 'printf é; printf abc >&2; sleep 5'], {
                      maxBuffer: 4, timeout: 1000,
                    });
                    const fail = spawnSync('sh', ['-c', 'printf out; printf oops >&2; exit 3'], {
                      encoding: 'utf8',
                    });
                    const echoed = spawnSync('cat', [], { input: 'from-stdin', encoding: 'utf8' });
                    const buf = spawnSync('sh', ['-c', 'printf hi']);
                    const missing = spawnSync('definitely-not-a-real-binary-xyz', [], { encoding: 'utf8' });
                    const timedOut = spawnSync('sh', ['-c', 'sleep 5'], { timeout: 50, encoding: 'utf8' });
                    let asyncError = null;
                    try { spawn('sh', ['-c', 'true']); } catch (e) { asyncError = e.message; }
                    export const report = JSON.stringify({
                      execOverflow,
                      okStatus: ok.status,
                      okStdout: ok.stdout,
                      okStderr: ok.stderr,
                      overflowCode: overflow.error?.code,
                      overflowStatus: overflow.status,
                      failStatus: fail.status,
                      failStdout: fail.stdout,
                      failStderr: fail.stderr,
                      failHasError: 'error' in fail,
                      echoedStdout: echoed.stdout,
                      bufIsBuffer: Buffer.isBuffer(buf.stdout),
                      bufText: buf.stdout.toString('utf8'),
                      missingStatus: missing.status,
                      missingCode: missing.error?.code ?? null,
                      timedOutStatus: timedOut.status,
                      timedOutCode: timedOut.error?.code ?? null,
                      timedOutSignal: timedOut.signal,
                      asyncError,
                    });
                    "#,
            )
            .unwrap();
            let (module, done) = module.eval().unwrap();
            done.finish::<()>().unwrap();
            let text: String = module.namespace().unwrap().get("report").unwrap();
            serde_json::from_str(&text).unwrap()
        });
        assert_eq!(out["execOverflow"], "ENOBUFS", "{out}");
        assert_eq!(out["okStatus"], 0, "{out}");
        assert_eq!(out["okStdout"], "hello", "{out}");
        assert_eq!(out["okStderr"], Json::Null, "{out}");
        assert_eq!(out["overflowCode"], "ENOBUFS", "{out}");
        assert_eq!(out["overflowStatus"], Json::Null, "{out}");
        assert_eq!(out["failStatus"], 3, "{out}");
        assert_eq!(out["failStdout"], "out", "{out}");
        assert_eq!(out["failStderr"], "oops", "{out}");
        assert_eq!(out["failHasError"], false, "{out}");
        assert_eq!(out["echoedStdout"], "from-stdin", "{out}");
        assert_eq!(out["bufIsBuffer"], true, "{out}");
        assert_eq!(out["bufText"], "hi", "{out}");
        assert_eq!(out["missingStatus"], Json::Null, "{out}");
        assert_eq!(out["missingCode"], "ENOENT", "{out}");
        assert_eq!(out["timedOutStatus"], Json::Null, "{out}");
        assert_eq!(out["timedOutCode"], "ETIMEDOUT", "{out}");
        assert_eq!(out["timedOutSignal"], "SIGTERM", "{out}");
        assert!(out["asyncError"].as_str().unwrap().contains("no background processes"), "{out}");
    }

    // cargo test --bin factory-harness charnov_oscillation_snapshot_works_in_embedded_engine
    #[test]
    fn charnov_oscillation_snapshot_works_in_embedded_engine() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        let checkout = root.join("checkout");
        fs::create_dir(&checkout).unwrap();
        fs::create_dir(root.join("scratch")).unwrap();
        fs::write(checkout.join("a.mjs"), "export function foo() { return 1; }\n").unwrap();
        let git = |args: &[&str]| assert!(Command::new("git").args(args).current_dir(&checkout).status().unwrap().success());
        git(&["init", "-q"]);
        git(&["add", "-A"]);
        git(&["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgSign=false", "commit", "-qm", "base"]);

        let engine = Engine::load(Identity::default(), &checkout).unwrap();
        engine
            .call(
                "start",
                &json!({
                    "role": "build", "cwd": checkout, "repoPath": checkout, "scratchDir": root.join("scratch"),
                    "model": "openrouter-pareto/deepseek/deepseek-v4.1-flash-1214",
                    "sessionId": "s-charnov", "tools": ["bash", "read", "edit", "write"], "stacks": [],
                }),
            )
            .unwrap();

        let failing = "\u{2716} adds (1.2ms)\n# tests 1\n# pass 0\n# fail 1\n";
        let mut saw_charnov = false;
        for turn in 1..=3 {
            engine.call("turnStart", &Json::Null).unwrap();
            let edit_input = json!({ "path": "a.mjs", "oldText": format!("return {turn};"), "newText": format!("return {};", turn + 1) });
            engine.call("toolCall", &json!({ "toolCallId": format!("e{turn}"), "toolName": "edit", "input": edit_input })).unwrap();
            fs::write(checkout.join("a.mjs"), format!("export function foo() {{ return {}; }}\n", turn + 1)).unwrap();
            engine
                .call(
                    "toolResult",
                    &json!({ "toolCallId": format!("e{turn}"), "toolName": "edit", "input": edit_input,
                        "content": [{ "type": "text", "text": "ok" }], "isError": false }),
                )
                .unwrap();

            let bash_input = json!({ "command": "node --test" });
            engine.call("toolCall", &json!({ "toolCallId": format!("b{turn}"), "toolName": "bash", "input": bash_input })).unwrap();
            let res = engine
                .call(
                    "toolResult",
                    &json!({ "toolCallId": format!("b{turn}"), "toolName": "bash", "input": bash_input,
                        "content": [{ "type": "text", "text": failing }], "isError": true,
                        "exitCode": 1, "timedOut": false, "cancelled": false }),
                )
                .unwrap();
            let turn_end = engine.call("turnEnd", &Json::Null).unwrap();
            if res.to_string().contains("Clean worktree fact projection") || turn_end.to_string().contains("Clean worktree fact projection")
            {
                saw_charnov = true;
            }
        }
        assert!(saw_charnov, "expected Charnov oscillation snapshot on repeated failed verify attempts");
    }

    /// The files in `engine/shims` replace parts of Node. A mistake there changes what
    /// the rules see without an error, so compare the results with real Node.
    /// `ENGINE_TRACE` names a file with another trace to compare.
    #[test]
    fn rules_decide_the_same_as_in_node() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        for (path, text) in assets() {
            let path = root.join("node").join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        let bundle = root.join("node/src/harness/engine.mjs");
        fs::create_dir_all(bundle.parent().unwrap()).unwrap();
        fs::write(&bundle, ENGINE).unwrap();
        fs::write(root.join("driver.mjs"), NODE).unwrap();

        let checkout = root.join("checkout");
        let prepare = || {
            let _ = fs::remove_dir_all(&checkout);
            let _ = fs::remove_dir_all(root.join("scratch"));
            fs::create_dir_all(&checkout).unwrap();
            fs::create_dir_all(root.join("scratch")).unwrap();
            let script = "git init -q && printf 'module example.com/a\\n' > go.mod && printf '{\"scripts\":{\"test\":\"node --test\"}}' > package.json \
                && printf 'package a // caf\u{e9} \u{1f600}\\n' > a.go && ln -s a.go link && git add . \
                && git -c user.name=t -c user.email=t@example.com -c commit.gpgSign=false commit -qm start";
            let mut git = Command::new("bash");
            git.arg("-c")
                .arg(script)
                .current_dir(&checkout)
                .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
                .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z");
            assert!(git.status().unwrap().success());
        };

        let trace = match std::env::var("ENGINE_TRACE") {
            Ok(path) => fs::read_to_string(path).unwrap().replace("$ROOT", &root.to_string_lossy()),
            Err(_) => {
                let start = json!({ "role": "build", "reviewDepth": 0, "cwd": checkout, "repoPath": checkout, "stacks": ["go", "typescript-node"], "scratchDir": root.join("scratch"),
                    "model": "openrouter/example/model", "sessionId": "s", "tools": ["bash", "read", "edit", "write"], "saved": null });
                let mut trace = vec![json!(["start", start]), json!(["checkDecision", { "version": 1, "headline": "\u{1f600}" }])];
                let edit = |i: usize| json!({ "path": "a.go", "edits": [{ "oldText": "x", "newText": i.to_string() }] });
                let long = "line of output \u{e9}\n".repeat(4000);
                let failing = "\u{2716} adds (1.2ms)\n# tests 2\n# pass 1\n# fail 1\n";
                let passing = "\u{2714} adds (1.2ms)\n# tests 2\n# pass 2\n# fail 0\n";
                step(&mut trace, 1, "read", json!({ "path": "a.go" }), "", "package a", 0);
                step(&mut trace, 2, "bash", json!({ "command": "grep -rn foo /" }), "", &long, 0);
                step(&mut trace, 3, "bash", json!({ "command": "npm test" }), "", passing, 0);
                // Lines too long for an extract, and a name that Git prints in quotes.
                let wide = "wide \u{e9}\u{1f600} ".repeat(3000) + "\n" + &"x\n".repeat(400);
                step(
                    &mut trace,
                    9,
                    "read",
                    json!({ "path": "a.go" }),
                    &format!("echo > '{}/caf\u{e9} \"q\".ts'", checkout.display()),
                    &wide,
                    0,
                );
                for i in 4..8 {
                    step(
                        &mut trace,
                        i,
                        "edit",
                        edit(i),
                        &format!("cd '{}' && echo '// {i}  ' >> a.go && echo {i} > 'new file {i}.ts'", checkout.display()),
                        "Successfully replaced 1 block(s) in a.go.",
                        0,
                    );
                    step(&mut trace, i + 10, "bash", json!({ "command": "npm test" }), "", failing, 1);
                }
                for i in 20..24 {
                    step(&mut trace, i, "edit", edit(0), "", "Could not find the exact text in a.go.", 1);
                }
                step(&mut trace, 30, "bash", json!({ "command": "sed -i s/a/b/ a.go" }), "", "", 0);
                let finish = |report: &str| json!(["finish", { "report": report, "requirements": "Change a.go" }]);
                trace.push(finish("Done."));
                step(&mut trace, 31, "bash", json!({ "command": "go test ./..." }), "", "ok", 0);
                step(&mut trace, 32, "bash", json!({ "command": "npm test" }), "", passing, 0);
                step(&mut trace, 33, "bash", json!({ "command": "npx tsc --noEmit" }), "", "", 0);
                let findings = json!([{ "severity": "blocking", "summary": "Wrong \u{1f600}", "path": "a.go", "line": 1 }]);
                trace.extend([
                    finish("Done."),
                    json!(["reviewed", { "verdict": "needs-fix", "summary": "One problem", "findings": findings }]),
                    finish("Done."),
                    finish("Rejected 1: Change a.go"),
                    json!(["cancel", { "kind": "cancelled", "reason": "Stop" }]),
                ]);
                json!(trace).to_string()
            }
        };
        fs::write(root.join("trace.json"), &trace).unwrap();

        prepare();
        let mut node = Command::new("node");
        for (name, _) in std::env::vars().filter(|(name, _)| !Identity::default().env().iter().any(|(kept, _)| kept == name)) {
            node.env_remove(name);
        }
        let node =
            node.arg(root.join("driver.mjs")).arg(&bundle).arg(root.join("trace.json")).current_dir(&checkout).output().expect("Node.js");
        assert!(node.status.success(), "{}", String::from_utf8_lossy(&node.stderr));
        let expected = String::from_utf8(node.stdout).unwrap();
        let mut expected = expected.lines();

        prepare();
        let engine = Engine::load(Identity::default(), &checkout).unwrap();
        let mut acted = BTreeSet::new();
        for (index, step) in serde_json::from_str::<Vec<Json>>(&trace).unwrap().iter().enumerate() {
            let name = step[0].as_str().unwrap();
            if name == "sh" {
                assert!(Command::new("bash").arg("-c").arg(step[1].as_str().unwrap()).status().unwrap().success());
                continue;
            }
            let result = json!([engine.call(name, &step[1]).unwrap(), engine.call("drain", &Json::Null).unwrap()]);
            for delivery in result[1]["deliveries"].as_array().unwrap() {
                for action in delivery["actions"].as_array().unwrap() {
                    acted.insert(action["rule_id"].to_string());
                }
            }
            assert_eq!(stable(&result.to_string()), stable(expected.next().expect("a result from Node")), "step {index}: {name}");
        }
        assert!(acted.len() >= 5 || std::env::var("ENGINE_TRACE").is_ok(), "the trace must make several rules act: {acted:?}");
        println!("Rules that acted: {acted:?}");
    }
}

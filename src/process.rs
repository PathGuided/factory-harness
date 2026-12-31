//! Every program the harness starts: as the shell user, in its own process
//! group, without credentials in its environment.
use serde_json::Value;
use std::ffi::{CStr, OsString};
use std::io::{Read, Write};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

#[cfg(target_os = "macos")]
const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";
#[cfg(target_os = "linux")]
const BUBBLEWRAP: &str = "/usr/bin/bwrap";

/// Validated Linux bubblewrap sandbox specification.
#[derive(Debug, PartialEq, Eq)]
pub struct BwrapSpec {
    pub config_path: PathBuf,
    pub home: PathBuf,
    pub unshare_net: bool,
    pub writable_paths: Vec<PathBuf>,
    pub readonly_paths: Vec<PathBuf>,
}

impl BwrapSpec {
    fn load(path: &Path) -> Result<Self, String> {
        let meta = std::fs::metadata(path).map_err(|error| format!("cannot read {}: {error}", path.display()))?;
        if !meta.is_file() || meta.len() == 0 {
            return Err(format!("{} must be a non-empty regular file", path.display()));
        }
        let canonical = path.canonicalize().map_err(|error| format!("cannot canonicalize {}: {error}", path.display()))?;
        let raw = std::fs::read_to_string(&canonical).map_err(|error| format!("cannot read {}: {error}", canonical.display()))?;
        let parsed: Value = serde_json::from_str(&raw).map_err(|error| format!("invalid bwrap config {}: {error}", canonical.display()))?;
        let version = parsed["version"].as_u64().unwrap_or(0);
        if version != 1 {
            return Err(format!("unsupported bwrap config version {version} (expected 1)"));
        }
        let home = parsed["home"]
            .as_str()
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .ok_or_else(|| "bwrap config home must be an absolute path".to_string())?;
        let unshare_net = match parsed.get("unshare_net") {
            None => false,
            Some(Value::Bool(value)) => *value,
            Some(_) => return Err("bwrap config unshare_net must be a boolean".into()),
        };
        let parse_paths = |key: &str| -> Result<Vec<PathBuf>, String> {
            match &parsed[key] {
                Value::Null => Ok(Vec::new()),
                Value::Array(items) => items
                    .iter()
                    .map(|item| {
                        item.as_str()
                            .map(PathBuf::from)
                            .filter(|p| p.is_absolute())
                            .ok_or_else(|| format!("bwrap config {key} entries must be absolute path strings"))
                    })
                    .collect(),
                _ => Err(format!("bwrap config {key} must be an array")),
            }
        };
        let writable_paths = parse_paths("writable_paths")?;
        let readonly_paths = parse_paths("readonly_paths")?;
        Ok(Self { config_path: canonical, home, unshare_net, writable_paths, readonly_paths })
    }
}

/// OS-native process sandbox attached to an `Identity`.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug)]
pub enum Sandbox {
    Seatbelt(&'static Path),
    Bwrap(&'static BwrapSpec),
}

/// The user and optional OS sandbox profile that runs commands.
#[derive(Clone, Copy, Debug, Default)]
pub struct Identity {
    pub user: Option<(u32, u32)>,
    pub sandbox: Option<Sandbox>,
    pub allow_env: &'static [String],
}

impl Identity {
    pub fn parse(text: &str) -> Result<Self, String> {
        let ids = text.split_once(':').and_then(|(u, g)| Some((u.parse().ok()?, g.parse().ok()?)));
        let (uid, gid) = ids.ok_or("use <uid>:<gid>, such as 1000:1000")?;
        if unsafe { libc::geteuid() } != 0 {
            return Err("only root can run commands as another user".into());
        }
        if uid == 0 {
            return Err("the shell user must not be root".into());
        }
        Ok(Self { user: Some((uid, gid)), sandbox: None, allow_env: &[] })
    }

    /// Attach a validated Seatbelt `.sb` profile (macOS only; fails closed on other platforms).
    pub fn with_sandbox_profile(self, path: &Path) -> Result<Self, String> {
        #[cfg(not(target_os = "macos"))]
        {
            let _ = path;
            return Err("requires macOS (/usr/bin/sandbox-exec)".into());
        }
        #[cfg(target_os = "macos")]
        {
            if !Path::new(SANDBOX_EXEC).is_file() {
                return Err(format!("{SANDBOX_EXEC} is not available on this host"));
            }
            let meta = std::fs::metadata(path).map_err(|error| format!("cannot read {}: {error}", path.display()))?;
            if !meta.is_file() || meta.len() == 0 {
                return Err(format!("{} must be a non-empty regular file", path.display()));
            }
            let canonical = path.canonicalize().map_err(|error| format!("cannot canonicalize {}: {error}", path.display()))?;
            let interned = intern_path(canonical);
            Ok(Self { sandbox: Some(Sandbox::Seatbelt(interned)), ..self })
        }
    }

    /// Attach a validated Linux bubblewrap JSON config (Linux only; fails closed on other platforms).
    pub fn with_sandbox_bwrap(self, path: &Path) -> Result<Self, String> {
        let spec = BwrapSpec::load(path)?;
        #[cfg(not(target_os = "linux"))]
        {
            let _ = spec;
            return Err("requires Linux (/usr/bin/bwrap)".into());
        }
        #[cfg(target_os = "linux")]
        {
            if !Path::new(BUBBLEWRAP).is_file() {
                return Err(format!("{BUBBLEWRAP} is not available on this host"));
            }
            let interned = intern_bwrap(spec);
            Ok(Self { sandbox: Some(Sandbox::Bwrap(interned)), ..self })
        }
    }

    /// Allow specific opted-in environment variable names (e.g. scoped workspace test
    /// credentials) through `hidden()` filtering. Hard-hidden harness/Git variables
    /// (`OPENROUTER_API_KEY`, `FACTORY_OPENROUTER_URL`, `GIT_*`) are never allowed.
    pub fn with_allow_env(self, names: &[String]) -> Self {
        let mut normalized: Vec<String> =
            names.iter().map(|n| n.trim().to_uppercase()).filter(|n| !n.is_empty() && !hard_hidden(n)).collect();
        normalized.sort();
        normalized.dedup();
        if normalized.is_empty() {
            return Self { allow_env: &[], ..self };
        }
        Self { allow_env: intern_allow_env(normalized), ..self }
    }

    fn is_allowed_env(&self, name: &str) -> bool {
        let upper = name.to_uppercase();
        self.allow_env.iter().any(|allowed| allowed == &upper)
    }

    /// CLI arguments to forward this sandbox profile and env allowlist to internal/subagent invocations.
    pub fn sandbox_args(&self) -> Vec<OsString> {
        let mut args = match self.sandbox {
            Some(Sandbox::Seatbelt(path)) => vec![OsString::from("--sandbox-profile"), path.as_os_str().to_os_string()],
            Some(Sandbox::Bwrap(spec)) => vec![OsString::from("--sandbox-bwrap"), spec.config_path.as_os_str().to_os_string()],
            None => Vec::new(),
        };
        for name in self.allow_env {
            args.push(OsString::from("--allow-env"));
            args.push(OsString::from(name));
        }
        args
    }

    /// The environment for a command. It keeps credentials out of `env` output, and
    /// drops variables that point Git at another repository.
    pub fn env(&self) -> Vec<(String, String)> {
        let mut env: Vec<_> =
            std::env::vars().filter(|(name, _)| !hard_hidden(name) && (!hidden(name) || self.is_allowed_env(name))).collect();
        if let Some(home) = self.user.and_then(|(uid, _)| home_of(uid)) {
            env.retain(|(name, _)| name != "HOME" && !name.starts_with("XDG_"));
            env.push(("HOME".into(), home));
        }
        env
    }

    pub fn command(&self, program: &str) -> Command {
        let mut command = self.command_in_group(program);
        command.process_group(0);
        command
    }

    /// The same in the process group of this program, for one that only starts another.
    pub fn command_in_group(&self, program: &str) -> Command {
        let mut command = match self.sandbox {
            #[cfg(target_os = "macos")]
            Some(Sandbox::Seatbelt(profile)) => {
                let mut cmd = Command::new(SANDBOX_EXEC);
                cmd.arg("-f").arg(profile).arg("--").arg(program);
                cmd
            }
            #[cfg(target_os = "linux")]
            Some(Sandbox::Bwrap(spec)) => {
                let mut cmd = Command::new(BUBBLEWRAP);
                cmd.args(["--die-with-parent", "--ro-bind", "/", "/", "--dev", "/dev", "--proc", "/proc"]);
                cmd.arg("--tmpfs").arg(&spec.home);
                for ro in &spec.readonly_paths {
                    cmd.arg("--ro-bind").arg(ro).arg(ro);
                }
                for rw in &spec.writable_paths {
                    // Early Git checks precede the run's scratch and workbench directories.
                    // Missing paths stay under the read-only root until a later invocation.
                    cmd.arg("--bind-try").arg(rw).arg(rw);
                }
                if spec.unshare_net {
                    cmd.arg("--unshare-net");
                }
                cmd.arg("--").arg(program);
                cmd
            }
            _ => Command::new(program),
        };

        command.env_clear().envs(self.env());
        if let Some((uid, gid)) = self.user {
            // As root, `uid` also drops root's supplementary groups.
            command.uid(uid).gid(gid);
        }
        command
    }
}

#[cfg(target_os = "macos")]
fn intern_path(path: PathBuf) -> &'static Path {
    static INTERNED: OnceLock<Mutex<Vec<&'static Path>>> = OnceLock::new();
    let mut table = INTERNED.get_or_init(|| Mutex::new(Vec::new())).lock().expect("sandbox profile lock");
    if let Some(&existing) = table.iter().find(|&&entry| entry == path.as_path()) {
        return existing;
    }
    let leaked: &'static Path = Box::leak(path.into_boxed_path());
    table.push(leaked);
    leaked
}

#[cfg(target_os = "linux")]
fn intern_bwrap(spec: BwrapSpec) -> &'static BwrapSpec {
    static INTERNED: OnceLock<Mutex<Vec<&'static BwrapSpec>>> = OnceLock::new();
    let mut table = INTERNED.get_or_init(|| Mutex::new(Vec::new())).lock().expect("bwrap spec lock");
    if let Some(&existing) = table.iter().find(|&&entry| *entry == spec) {
        return existing;
    }
    let leaked: &'static BwrapSpec = Box::leak(Box::new(spec));
    table.push(leaked);
    leaked
}

fn intern_allow_env(names: Vec<String>) -> &'static [String] {
    static INTERNED: OnceLock<Mutex<Vec<&'static [String]>>> = OnceLock::new();
    let mut table = INTERNED.get_or_init(|| Mutex::new(Vec::new())).lock().expect("allow_env lock");
    if let Some(&existing) = table.iter().find(|&&entry| entry == names.as_slice()) {
        return existing;
    }
    let leaked: &'static [String] = Box::leak(names.into_boxed_slice());
    table.push(leaked);
    leaked
}

fn hard_hidden(name: &str) -> bool {
    let upper = name.to_uppercase();
    upper == "OPENROUTER_API_KEY" || upper == "FACTORY_OPENROUTER_URL" || upper.starts_with("GIT_")
}

fn hidden(name: &str) -> bool {
    let upper = name.to_uppercase();
    ["KEY", "TOKEN", "SECRET", "PASSWORD", "CREDENTIALS"].iter().any(|end| upper.ends_with(end)) || hard_hidden(name)
}

fn home_of(uid: u32) -> Option<String> {
    let entry = unsafe { libc::getpwuid(uid) };
    if entry.is_null() {
        return None;
    }
    Some(unsafe { CStr::from_ptr((*entry).pw_dir) }.to_string_lossy().into_owned())
}

/// As process 1 of a container, the harness inherits every program that outlives its
/// parent, and each one that ended keeps its process ID until someone collects it. So
/// process 1 only does that and passes signals on. The run continues in its child, for
/// which this function returns. Call it before any thread starts.
pub fn serve_as_init() {
    if std::process::id() != 1 {
        return;
    }
    unsafe {
        let mut awaited: libc::sigset_t = std::mem::zeroed();
        let mut before: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut awaited);
        for signal in [libc::SIGCHLD, libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            libc::sigaddset(&mut awaited, signal);
        }
        libc::pthread_sigmask(libc::SIG_BLOCK, &awaited, &mut before);
        let harness = libc::fork();
        if harness <= 0 {
            // The child, or no second process was possible. Either way, this one runs the harness.
            libc::pthread_sigmask(libc::SIG_SETMASK, &before, std::ptr::null_mut());
            return;
        }
        loop {
            let mut signal = 0;
            libc::sigwait(&awaited, &mut signal);
            if signal != libc::SIGCHLD {
                libc::kill(harness, signal);
                continue;
            }
            let mut status = 0;
            loop {
                match libc::waitpid(-1, &mut status, libc::WNOHANG) {
                    ended if ended == harness => {
                        std::process::exit(std::process::ExitStatus::from_raw(status).code().unwrap_or(128 + (status & 0x7f)))
                    }
                    ended if ended <= 0 => break,
                    _ => {}
                }
            }
        }
    }
}

/// Kills a process group when dropped, so a cancelled command cannot survive.
pub struct Group(pub i32);

impl Group {
    pub fn alive(&self) -> bool {
        unsafe { libc::kill(-self.0, 0) == 0 }
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        unsafe { libc::kill(-self.0, libc::SIGKILL) };
    }
}

pub struct Output {
    /// The exit code, or 128 plus the signal number.
    pub code: i32,
    pub stdout: Vec<u8>,
    pub stderr: String,
}

/// Run a short program and wait. Used for Git, the file tools and the engine.
pub fn run(command: Command, input: Option<&[u8]>, timeout: Duration) -> std::io::Result<Output> {
    run_with_capture(command, input, timeout, Capture::default())
}

#[derive(Default)]
pub struct Capture {
    /// Both pipes share the limit. Zero leaves capture unlimited.
    pub max_bytes: usize,
    pub ignore_stdout: bool,
    pub ignore_stderr: bool,
}

fn read_pipe(pipe: Option<impl Read>, total: &AtomicUsize, limit: usize) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let Some(mut pipe) = pipe else { return Ok(bytes) };
    if limit == 0 {
        pipe.read_to_end(&mut bytes)?;
        return Ok(bytes);
    }
    let mut chunk = [0; 8192];
    loop {
        let n = match pipe.read(&mut chunk) {
            Ok(0) => return Ok(bytes),
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if total.fetch_add(n, Ordering::Relaxed) + n > limit {
            return Err(std::io::Error::from_raw_os_error(libc::ENOBUFS));
        }
        bytes.extend_from_slice(&chunk[..n]);
    }
}

pub fn run_with_capture(mut command: Command, input: Option<&[u8]>, timeout: Duration, capture: Capture) -> std::io::Result<Output> {
    command.stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() });
    command.stdout(if capture.ignore_stdout { Stdio::null() } else { Stdio::piped() });
    command.stderr(if capture.ignore_stderr { Stdio::null() } else { Stdio::piped() });
    let mut child = command.spawn()?;
    let group = Group(child.id() as i32);
    let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
    let stdin = child.stdin.take();
    let total = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        let out = scope.spawn(|| read_pipe(stdout, &total, capture.max_bytes));
        let err = scope.spawn(|| read_pipe(stderr, &total, capture.max_bytes));
        scope.spawn(move || {
            // A program may exit without reading its input.
            stdin.zip(input).map(|(mut pipe, input)| pipe.write_all(input))
        });
        let deadline = Instant::now() + timeout;
        let mut pause = Duration::from_micros(200);
        let status = loop {
            match child.try_wait()? {
                Some(status) => break status,
                None if total.load(Ordering::Relaxed) > capture.max_bytes || Instant::now() >= deadline => {
                    drop(group);
                    child.wait()?;
                    let error = if total.load(Ordering::Relaxed) > capture.max_bytes { libc::ENOBUFS } else { libc::ETIMEDOUT };
                    return Err(std::io::Error::from_raw_os_error(error));
                }
                None => std::thread::sleep(pause),
            }
            pause = (pause * 2).min(Duration::from_millis(10));
        };
        // Anything it left running would hold the pipes open.
        drop(group);
        Ok(Output {
            code: status.code().unwrap_or_else(|| 128 + status.signal().unwrap_or(0)),
            stdout: out.join().expect("reader")?,
            stderr: String::from_utf8_lossy(&err.join().expect("reader")?).into_owned(),
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn with_sandbox_profile_rejects_missing_or_empty_files() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("does-not-exist.sb");
        assert!(Identity::default().with_sandbox_profile(&missing).is_err());

        let empty = tmp.path().join("empty.sb");
        std::fs::write(&empty, "").unwrap();
        assert!(Identity::default().with_sandbox_profile(&empty).is_err());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_seatbelt_enforces_write_jail_and_read_denies_and_strips_keys() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let allowed = root.join("checkout");
        let denied_write = root.join("outside");
        let secret_dir = root.join("secret-dir");
        std::fs::create_dir_all(&allowed).unwrap();
        std::fs::create_dir_all(&denied_write).unwrap();
        std::fs::create_dir_all(&secret_dir).unwrap();
        std::fs::write(secret_dir.join("id_rsa"), "PRIVATE-KEY-CONTENT").unwrap();

        let profile_path = root.join("test.sb");
        let profile = format!(
            concat!(
                "(version 1)\n",
                "(deny default)\n",
                "(allow process-exec process-fork signal)\n",
                "(allow sysctl-read mach-lookup)\n",
                "(allow file-read*)\n",
                "(deny file-read* (subpath \"{}\"))\n",
                "(allow file-write* (subpath \"{}\") (literal \"/dev/null\"))\n"
            ),
            secret_dir.display(),
            allowed.display()
        );
        std::fs::write(&profile_path, profile).unwrap();

        let identity = Identity::default().with_sandbox_profile(&profile_path).unwrap();

        // 1. Writing inside the allowed checkout succeeds
        let mut ok_cmd = identity.command("bash");
        ok_cmd.args(["-c", &format!("printf ok > '{}/hello.txt'", allowed.display())]);
        let ok_out = run(ok_cmd, None, Duration::from_secs(10)).unwrap();
        assert_eq!(ok_out.code, 0, "stderr: {}", ok_out.stderr);
        assert_eq!(std::fs::read_to_string(allowed.join("hello.txt")).unwrap(), "ok");

        // 2. Writing outside the allowed checkout is blocked by Seatbelt
        let mut bad_write = identity.command("bash");
        bad_write.args(["-c", &format!("printf nope > '{}/escape.txt'", denied_write.display())]);
        let bad_write_out = run(bad_write, None, Duration::from_secs(10)).unwrap();
        assert_ne!(bad_write_out.code, 0);
        assert!(!denied_write.join("escape.txt").exists());

        // 3. Reading a denied sensitive directory is blocked by Seatbelt
        let mut bad_read = identity.command("bash");
        bad_read.args(["-c", &format!("cat '{}/id_rsa'", secret_dir.display())]);
        let bad_read_out = run(bad_read, None, Duration::from_secs(10)).unwrap();
        assert_ne!(bad_read_out.code, 0);
        assert!(!String::from_utf8_lossy(&bad_read_out.stdout).contains("PRIVATE-KEY-CONTENT"));

        // 4. Secret env vars and FACTORY_OPENROUTER_URL stay stripped from child processes
        std::env::set_var("TEST_SEATBELT_API_KEY", "should-not-leak");
        std::env::set_var("FACTORY_OPENROUTER_URL", "http://127.0.0.1:4000/internal/inference/v1");
        let mut env_cmd = identity.command("bash");
        env_cmd.args(["-c", "echo \"KEY=${TEST_SEATBELT_API_KEY:-unset} URL=${FACTORY_OPENROUTER_URL:-unset}\""]);
        let env_out = run(env_cmd, None, Duration::from_secs(10)).unwrap();
        assert_eq!(env_out.code, 0);
        assert_eq!(String::from_utf8_lossy(&env_out.stdout).trim(), "KEY=unset URL=unset");
    }

    #[test]
    fn bwrap_spec_parses_and_validates_and_fails_closed_off_linux() {
        let tmp = tempfile::tempdir().unwrap();
        let bad = tmp.path().join("bad.json");
        std::fs::write(&bad, r#"{"version": 2, "home": "/home/dev"}"#).unwrap();
        assert!(BwrapSpec::load(&bad).is_err());

        let relative = tmp.path().join("rel.json");
        std::fs::write(&relative, r#"{"version": 1, "home": "relative/home"}"#).unwrap();
        assert!(BwrapSpec::load(&relative).is_err());

        std::fs::write(&bad, r#"{"version": 1, "home": "/home/dev", "unshare_net": "true"}"#).unwrap();
        assert!(BwrapSpec::load(&bad).unwrap_err().contains("unshare_net"));
        std::fs::write(&bad, r#"{"version": 1, "home": "/home/dev"}"#).unwrap();
        assert!(!BwrapSpec::load(&bad).unwrap().unshare_net);

        let good = tmp.path().join("good.json");
        std::fs::write(&good, r#"{"version": 1, "home": "/home/dev", "unshare_net": true, "writable_paths": ["/tmp/work"]}"#).unwrap();
        let spec = BwrapSpec::load(&good).unwrap();
        assert!(spec.unshare_net);
        assert_eq!(spec.writable_paths, vec![PathBuf::from("/tmp/work")]);

        #[cfg(not(target_os = "linux"))]
        assert!(Identity::default().with_sandbox_bwrap(&good).is_err());
    }

    #[test]
    fn allow_env_passes_opted_in_secret_while_keeping_hard_hidden_stripped() {
        std::env::set_var("TEST_OPTED_IN_RUN_TOKEN", "allowed-run-value");
        std::env::set_var("TEST_AMBIENT_SECRET_TOKEN", "ambient-must-stay-hidden");
        std::env::set_var("TEST_GIT_CHECK_VAR", "ok");
        std::env::set_var("GIT_FACTORY_HARNESS_TEST_ONLY", "git-must-stay-hidden");
        std::env::set_var("FACTORY_OPENROUTER_URL", "http://127.0.0.1:4000/internal/inference/v1");

        assert!(hard_hidden("OPENROUTER_API_KEY"));
        assert!(hard_hidden("FACTORY_OPENROUTER_URL"));
        assert!(hard_hidden("GIT_DIR"));
        assert!(hard_hidden("GIT_FACTORY_HARNESS_TEST_ONLY"));

        let identity = Identity::default().with_allow_env(&[
            "TEST_OPTED_IN_RUN_TOKEN".into(),
            "OPENROUTER_API_KEY".into(),
            "FACTORY_OPENROUTER_URL".into(),
            "GIT_FACTORY_HARNESS_TEST_ONLY".into(),
        ]);

        let env_map: std::collections::HashMap<String, String> = identity.env().into_iter().collect();
        assert_eq!(env_map.get("TEST_OPTED_IN_RUN_TOKEN").map(String::as_str), Some("allowed-run-value"));
        assert!(!env_map.contains_key("TEST_AMBIENT_SECRET_TOKEN"));
        assert!(!env_map.contains_key("OPENROUTER_API_KEY"));
        assert!(!env_map.contains_key("FACTORY_OPENROUTER_URL"));
        assert!(!env_map.contains_key("GIT_FACTORY_HARNESS_TEST_ONLY"));

        std::env::remove_var("TEST_OPTED_IN_RUN_TOKEN");
        std::env::remove_var("TEST_AMBIENT_SECRET_TOKEN");
        std::env::remove_var("TEST_GIT_CHECK_VAR");
        std::env::remove_var("GIT_FACTORY_HARNESS_TEST_ONLY");
    }
}

//! Every program the harness starts: as the shell user, in its own process
//! group, without credentials in its environment.
use std::ffi::{CStr, OsString};
use std::io::{Read, Write};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

#[cfg(target_os = "macos")]
const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";

/// The user and optional OS sandbox profile that runs commands.
#[derive(Clone, Copy, Debug, Default)]
pub struct Identity {
    pub user: Option<(u32, u32)>,
    pub sandbox_profile: Option<&'static Path>,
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
        Ok(Self { user: Some((uid, gid)), sandbox_profile: None })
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
            Ok(Self { sandbox_profile: Some(interned), ..self })
        }
    }

    /// CLI arguments to forward this sandbox profile to internal/subagent invocations.
    pub fn sandbox_profile_args(&self) -> Vec<OsString> {
        match self.sandbox_profile {
            Some(path) => vec![OsString::from("--sandbox-profile"), path.as_os_str().to_os_string()],
            None => Vec::new(),
        }
    }

    /// The environment for a command. It keeps credentials out of `env` output, and
    /// drops variables that point Git at another repository.
    pub fn env(&self) -> Vec<(String, String)> {
        let mut env: Vec<_> = std::env::vars().filter(|(name, _)| !hidden(name)).collect();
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
        #[cfg(target_os = "macos")]
        let mut command = if let Some(profile) = self.sandbox_profile {
            let mut cmd = Command::new(SANDBOX_EXEC);
            cmd.arg("-f").arg(profile).arg("--").arg(program);
            cmd
        } else {
            Command::new(program)
        };
        #[cfg(not(target_os = "macos"))]
        let mut command = Command::new(program);

        command.env_clear().envs(self.env());
        if let Some((uid, gid)) = self.user {
            // As root, `uid` also drops root's supplementary groups.
            command.uid(uid).gid(gid);
        }
        command
    }
}

#[cfg(target_os = "macos")]
fn intern_path(path: std::path::PathBuf) -> &'static Path {
    static INTERNED: OnceLock<Mutex<Vec<&'static Path>>> = OnceLock::new();
    let mut table = INTERNED.get_or_init(|| Mutex::new(Vec::new())).lock().expect("sandbox profile lock");
    if let Some(&existing) = table.iter().find(|&&entry| entry == path.as_path()) {
        return existing;
    }
    let leaked: &'static Path = Box::leak(path.into_boxed_path());
    table.push(leaked);
    leaked
}

fn hidden(name: &str) -> bool {
    let upper = name.to_uppercase();
    ["KEY", "TOKEN", "SECRET", "PASSWORD", "CREDENTIALS"].iter().any(|end| upper.ends_with(end)) || upper.starts_with("GIT_")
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

        // 4. Secret env vars stay stripped while HTTP_PROXY passes through
        std::env::set_var("TEST_SEATBELT_API_KEY", "should-not-leak");
        let mut env_cmd = identity.command("bash");
        env_cmd.args(["-c", "echo \"KEY=${TEST_SEATBELT_API_KEY:-unset}\""]);
        let env_out = run(env_cmd, None, Duration::from_secs(10)).unwrap();
        assert_eq!(env_out.code, 0);
        assert_eq!(String::from_utf8_lossy(&env_out.stdout).trim(), "KEY=unset");
    }
}

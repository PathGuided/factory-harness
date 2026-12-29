//! Every program the harness starts: as the shell user, in its own process
//! group, without credentials in its environment.
use std::ffi::CStr;
use std::io::{Read, Write};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// The user that runs commands. `None` is the user running the harness.
#[derive(Clone, Copy, Debug, Default)]
pub struct Identity(pub Option<(u32, u32)>);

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
        Ok(Self(Some((uid, gid))))
    }

    /// The environment for a command. It keeps credentials out of `env` output, and
    /// drops variables that point Git at another repository.
    pub fn env(&self) -> Vec<(String, String)> {
        let mut env: Vec<_> = std::env::vars().filter(|(name, _)| !hidden(name)).collect();
        if let Some(home) = self.0.and_then(|(uid, _)| home_of(uid)) {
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
        let mut command = Command::new(program);
        command.env_clear().envs(self.env());
        if let Some((uid, gid)) = self.0 {
            // As root, `uid` also drops root's supplementary groups.
            command.uid(uid).gid(gid);
        }
        command
    }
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

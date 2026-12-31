//! A private layer over the checkout: a subagent sees all its files, at the same path, and
//! what it changes goes to a folder of its own. Linux does this with OverlayFS, in a mount
//! namespace that only the subagent is in, so nothing is left to unmount.
use crate::process::Identity;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Not looked up on the `PATH`: the agent may be able to write to a folder on it, and this
/// program can run as root and passes on the API key.
const BUBBLEWRAP: &str = "/usr/bin/bwrap";

/// The way in which this machine allows such a mount.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Mount {
    /// By this program.
    Own,
    /// By bubblewrap. Some systems, such as Ubuntu, allow it where they refuse others.
    Bubblewrap,
}

/// Where the Git objects of the checkout are inside the layer, which hides their own place.
pub fn objects(upper: &Path) -> PathBuf {
    upper.with_extension("objects")
}

/// The empty folder that OverlayFS needs on the same file system.
pub fn work(upper: &Path) -> PathBuf {
    upper.with_extension("work")
}

/// Run this program with `args` on the checkout with the layer `upper` over it.
pub fn command(
    mount: Mount,
    checkout: &Path,
    git_objects: &Path,
    upper: &Path,
    args: &[OsString],
    identity: Identity,
) -> Result<Command, String> {
    let program = std::env::current_exe().map_err(|error| error.to_string())?;
    let (work, objects) = (work(upper), objects(upper));
    let mut command;
    match mount {
        Mount::Own => {
            command = Command::new(program);
            command.arg("in-layer").args([checkout, git_objects, upper]).args(args);
        }
        Mount::Bubblewrap => {
            command = Command::new(BUBBLEWRAP);
            command.args(["--die-with-parent", "--dev-bind", "/", "/", "--bind"]).args([git_objects, &objects]);
            command.arg("--overlay-src").arg(checkout);
            command.arg("--overlay").args([upper, &work, checkout]).arg("--chdir").arg(checkout);
            command.arg("--").arg(program).args(args);
        }
    }
    // Bubblewrap stays, and other programs of the same user can read its environment.
    // Keep the coordinator's HOME until it launches tools as the shell user.
    let coordinator = Identity { user: None, ..identity };
    command.env_clear().envs(coordinator.env()).current_dir(checkout);
    Ok(command)
}

/// Mount the layer and become this program with `args`. Returns only if that fails.
#[cfg(target_os = "linux")]
pub fn enter(checkout: &Path, git_objects: &Path, upper: &Path, args: &[OsString]) -> String {
    use std::os::unix::process::CommandExt;
    let failed = |what: &str| format!("Cannot {what}: {}", std::io::Error::last_os_error());
    let paths = [checkout, upper, &work(upper)].map(|path| path.to_string_lossy().into_owned());
    if paths.iter().any(|path| path.contains([',', ':', '\\'])) {
        return "Cannot mount a layer on a path with a comma, colon or backslash.".into();
    }
    let options = format!("userxattr,lowerdir={},upperdir={},workdir={}", paths[0], paths[1], paths[2]);
    let text = |text: &str| std::ffi::CString::new(text).expect("a path without a zero byte");
    let [git_objects, objects] = [git_objects, &objects(upper)].map(|path| text(&path.to_string_lossy()));
    unsafe {
        if libc::unshare(libc::CLONE_NEWNS) != 0 {
            if let Err(problem) = own_user_namespace() {
                return problem;
            }
        }
        let (none, root, overlay) = (std::ptr::null(), text("/"), text("overlay"));
        if libc::mount(none, root.as_ptr(), none, libc::MS_REC | libc::MS_PRIVATE, std::ptr::null()) != 0 {
            return failed("make the mounts private");
        }
        if libc::mount(git_objects.as_ptr(), objects.as_ptr(), none, libc::MS_BIND | libc::MS_REC, std::ptr::null()) != 0 {
            return failed("show the Git objects");
        }
        if libc::mount(overlay.as_ptr(), text(&paths[0]).as_ptr(), overlay.as_ptr(), 0, text(&options).as_ptr().cast()) != 0 {
            return failed("mount the layer");
        }
    }
    // The current directory is still the one below the mount.
    if let Err(error) = std::env::set_current_dir(checkout) {
        return error.to_string();
    }
    match std::env::current_exe() {
        Ok(program) => Command::new(program).args(args).exec().to_string(),
        Err(error) => error.to_string(),
    }
}

#[cfg(not(target_os = "linux"))]
pub fn enter(_: &Path, _: &Path, _: &Path, _: &[OsString]) -> String {
    "Layers need Linux.".into()
}

/// In its own user namespace, a program may mount without being privileged. All users keep their IDs.
#[cfg(target_os = "linux")]
unsafe fn own_user_namespace() -> Result<(), String> {
    use std::io::{Read, Write};
    let error = |error: std::io::Error| format!("Cannot create a user namespace: {error}");
    let (uid, gid) = (libc::geteuid(), libc::getegid());
    let maps = if uid == 0 {
        // The shell user must exist in it too.
        ["uid_map", "gid_map"].map(|name| {
            let map = std::fs::read_to_string(format!("/proc/self/{name}")).unwrap_or_default();
            let same = |line: &str| {
                let fields: Vec<_> = line.split_whitespace().collect();
                format!("{} {} {}\n", fields[0], fields[0], fields[2])
            };
            map.lines().map(same).collect::<String>()
        })
    } else {
        [format!("{uid} {uid} 1\n"), format!("{gid} {gid} 1\n")]
    };
    let own = std::process::id();
    let write = |maps: &[String; 2]| {
        std::fs::write(format!("/proc/{own}/uid_map"), &maps[0])?;
        std::fs::write(format!("/proc/{own}/gid_map"), &maps[1])
    };
    if uid != 0 {
        if libc::unshare(libc::CLONE_NEWUSER | libc::CLONE_NEWNS) != 0 {
            return Err(error(std::io::Error::last_os_error()));
        }
        return std::fs::write("/proc/self/setgroups", "deny").and_then(|()| write(&maps)).map_err(error);
    }
    // Only a process outside the new namespace may give it more than one user.
    let (mut wait, mut go) = std::io::pipe().map_err(error)?;
    let helper = libc::fork();
    if helper < 0 {
        return Err(error(std::io::Error::last_os_error()));
    }
    if helper == 0 {
        drop(go);
        let ready = wait.read_exact(&mut [0]);
        libc::_exit(ready.and_then(|()| write(&maps)).is_err() as i32);
    }
    drop(wait);
    let result = match libc::unshare(libc::CLONE_NEWUSER | libc::CLONE_NEWNS) {
        0 => go.write_all(&[1]),
        _ => Err(std::io::Error::last_os_error()),
    };
    drop(go);
    let mut status = 0;
    libc::waitpid(helper, &mut status, 0);
    result.map_err(error)?;
    if status != 0 {
        return Err("Cannot create a user namespace: its users could not be set.".into());
    }
    Ok(())
}

//! The Git checkout: what changed, and copies of it that survive the container.
use crate::layer;
use crate::process::{self, Group, Identity};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

const GIT_TIMEOUT: Duration = Duration::from_secs(300);
/// How much of the conflicts in one file the agent is shown.
const MAX_CONFLICT: usize = 4000;

#[derive(Clone)]
pub struct Workspace {
    pub root: PathBuf,
    identity: Identity,
    git_dir: PathBuf,
    run_id: String,
}

/// Each path with the seconds and nanoseconds of its last change, and its inode.
pub type ChangeTimes = Vec<(PathBuf, Option<(i64, i64, u64)>)>;

/// A commit that holds the files, on top of the checkout's `HEAD`.
#[derive(Clone, Debug, PartialEq)]
pub struct Snapshot {
    pub head: String,
    pub tree: String,
    pub commit: String,
}

/// The name of a file without its folder and its last extension.
fn stem(path: &str) -> &str {
    let name = path.rsplit('/').next().unwrap_or(path);
    // `.gitignore` has no extension.
    name.rsplit_once('.').map(|(stem, _)| stem).filter(|stem| !stem.is_empty()).unwrap_or(name)
}

/// What a test file tests, going by its name. `None` if it is not a test that can run on its own.
fn tested(path: &str) -> Option<&str> {
    let known = ["js", "cjs", "mjs", "jsx", "ts", "cts", "mts", "tsx", "py", "rb", "exs"];
    let (_, extension) = path.rsplit_once('.')?;
    let stem = stem(path);
    let name = [".test", ".spec", "_test", "_spec"].iter().find_map(|end| stem.strip_suffix(end)).or_else(|| stem.strip_prefix("test_"));
    name.filter(|_| known.contains(&extension))
}

/// Patterns for `git grep` that find the files which name this one: at the end of a text such as
/// `"../src/export.mjs"`, or in an import of Python. The names of variables do not count.
fn mentions(path: &str) -> Vec<String> {
    let escape =
        |name: &str| name.chars().flat_map(|c| (r".[]()*+?{}|^$\".contains(c)).then_some('\\').into_iter().chain([c])).collect::<String>();
    let folder = path.rsplit('/').nth(1);
    let extension = path.rsplit('/').next().and_then(|name| name[stem(path).len()..].strip_prefix('.')).unwrap_or("");
    // TypeScript is imported under the name of the JavaScript that it becomes.
    let others = if ["ts", "tsx", "mts", "cts"].contains(&extension) { "|[cm]?jsx?" } else { "" };
    let end = if extension.is_empty() { r#"["'`]"#.into() } else { format!(r#"(\.({}{others}))?["'`]"#, escape(extension)) };
    let name = escape(stem(path));
    let mut patterns = vec![format!(r#"["'`/.]{name}{end}"#)];
    if ["index", "__init__"].contains(&stem(path)) {
        // Many files have this name, so the folder must be there too, or the test is in it.
        patterns = vec![format!(r#"["'`]\./{name}{end}"#)];
        if let Some(folder) = folder {
            patterns.push(format!(r#"["'`/.]{}(/{name})?{end}"#, escape(folder)));
        }
    }
    if extension == "py" {
        // Python imports a package by the name of its folder.
        let name = folder.filter(|_| stem(path) == "__init__").map_or(name, escape);
        patterns.push(format!(r"^[[:space:]]*(from|import)[[:space:]](.*[^[:alnum:]_])?{name}([^[:alnum:]_]|$)"));
    }
    patterns
}

pub struct Conflict {
    pub path: String,
    /// Both versions, as Git marks them. Empty if one deleted the file or it is not text.
    pub text: String,
}

impl Workspace {
    pub fn open(cwd: &Path, identity: Identity, run_id: &str) -> Result<Self, String> {
        let mut workspace = Self { root: cwd.into(), identity, git_dir: PathBuf::new(), run_id: run_id.into() };
        let root = workspace.git(&["rev-parse", "--show-toplevel"]).map_err(|error| format!("Run this inside a Git checkout. {error}"))?;
        workspace.root = root.into();
        workspace.git_dir = workspace.git(&["rev-parse", "--absolute-git-dir"])?.into();
        Ok(workspace)
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = self.identity.command("git");
        command.current_dir(&self.root).args(["-c", "core.hooksPath=/dev/null", "-c", "commit.gpgSign=false"]).args(args);
        command.env("GIT_OPTIONAL_LOCKS", "0");
        for role in ["AUTHOR", "COMMITTER"] {
            command.env(format!("GIT_{role}_NAME"), "factory-harness").env(format!("GIT_{role}_EMAIL"), "factory-harness@localhost");
        }
        command
    }

    fn output(&self, command: Command) -> Result<Vec<u8>, String> {
        self.output_of(command, None)
    }

    fn output_of(&self, command: Command, input: Option<&[u8]>) -> Result<Vec<u8>, String> {
        let args: Vec<_> = command.get_args().skip(4).map(|arg| arg.to_string_lossy().into_owned()).collect();
        match process::run(command, input, GIT_TIMEOUT) {
            Ok(run) if run.code == 0 => Ok(run.stdout),
            Ok(run) => Err(format!("git {} failed: {}", args.join(" "), run.stderr.trim())),
            Err(error) => Err(format!("git {} failed: {error}", args.join(" "))),
        }
    }

    pub fn git(&self, args: &[&str]) -> Result<String, String> {
        self.output(self.command(args)).map(|out| String::from_utf8_lossy(&out).trim().to_string())
    }

    pub fn head(&self) -> Result<String, String> {
        self.git(&["rev-parse", "HEAD"])
    }

    pub fn clean(&self) -> Result<bool, String> {
        Ok(self.git(&["status", "--porcelain"])?.is_empty())
    }

    pub fn reference(&self) -> String {
        format!("refs/factory/{}", self.run_id)
    }

    /// Whether this checkout is the one the run worked in.
    pub fn is_original(&self) -> bool {
        self.git(&["rev-parse", "--verify", "--quiet", &self.reference()]).is_ok()
    }

    /// Save all files that Git does not ignore. The checkout and its index stay as they are.
    pub fn working_tree(&self) -> Result<String, String> {
        // A separate index, kept between snapshots so Git reads only changed files again.
        let index = self.index();
        if !index.exists() {
            let mut copy = self.identity.command("cp");
            copy.arg("-p").arg(self.git_dir.join("index")).arg(&index);
            // Without a copy, Git reads every file once.
            let _ = process::run(copy, None, GIT_TIMEOUT);
        }
        let with_index = |args: &[&str]| {
            let mut command = self.command(args);
            command.env("GIT_INDEX_FILE", &index);
            self.output(command).map(|out| String::from_utf8_lossy(&out).trim().to_string())
        };
        with_index(&["add", "--all", "--", "."])?;
        with_index(&["write-tree"])
    }

    fn index(&self) -> PathBuf {
        self.git_dir.join(format!("factory-{}.index", self.run_id))
    }

    pub fn snapshot(&self, last: Option<&Snapshot>) -> Result<Snapshot, String> {
        let tree = self.working_tree()?;
        let head = self.head()?;
        if let Some(last) = last.filter(|last| last.tree == tree && last.head == head) {
            return Ok(last.clone());
        }
        let commit = self.git(&["commit-tree", &tree, "-p", &head, "-m", "factory-harness snapshot"])?;
        self.git(&["update-ref", &self.reference(), &commit])?;
        Ok(Snapshot { head, tree, commit })
    }

    /// When the files that Git does not ignore, and their folders, changed last. A file that was
    /// changed and restored has the same content, but not the same time.
    pub fn change_times(&self) -> Result<ChangeTimes, String> {
        let listed = self.output(self.command(&["ls-files", "-z", "--cached", "--others", "--exclude-standard"]))?;
        let mut paths = std::collections::BTreeSet::from([self.root.clone()]);
        for name in listed.split(|byte| *byte == 0).filter(|name| !name.is_empty()) {
            let path = self.root.join(std::ffi::OsStr::from_bytes(name));
            paths.extend(path.ancestors().take_while(|path| *path != self.root).map(PathBuf::from));
        }
        let time = |path: &PathBuf| std::fs::symlink_metadata(path).ok().map(|file| (file.ctime(), file.ctime_nsec(), file.ino()));
        Ok(paths.into_iter().map(|path| (path.clone(), time(&path))).collect())
    }

    /// The changes between two commits, as text. `diff-tree` ignores most of the user's settings for
    /// diffs, so the text is the same for everyone.
    pub fn diff(&self, from: &str, to: &str) -> Result<String, String> {
        let quiet = ["-c", "core.quotePath=false", "-c", "diff.suppressBlankEmpty=false"];
        let mut command = self.command(&quiet);
        command.args(["diff-tree", "-p", "--full-index", "--no-ext-diff", "--no-textconv", from, to]);
        Ok(String::from_utf8_lossy(&self.output(command)?).into_owned())
    }

    /// Everything after `start` that a clone of the project needs to restore a snapshot.
    pub fn bundle(&self, start: &str) -> Result<Vec<u8>, String> {
        self.output(self.command(&["bundle", "create", "-q", "-", &self.reference(), &format!("^{start}")]))
    }

    pub fn restore(&self, bundle: &[u8], snapshot: &Snapshot) -> Result<(), String> {
        if !self.clean()? {
            return Err("The checkout has uncommitted changes. Resume in a fresh clone.".into());
        }
        // The shell user may not be able to read the run folder, so write a copy as that user.
        let copy = self.git_dir.join(format!("factory-{}.bundle", self.run_id));
        let mut write = self.identity.command("sh");
        write.args(["-c", "cat > \"$1\"", "sh"]).arg(&copy);
        let written = process::run(write, Some(bundle), GIT_TIMEOUT).map_err(|error| format!("Cannot copy the saved files: {error}"))?;
        if written.code != 0 {
            return Err(format!("Cannot copy the saved files: {}", written.stderr.trim()));
        }
        let reference = self.reference();
        let fetched = self.git(&["fetch", "-q", "--no-tags", &copy.to_string_lossy(), &reference]);
        let _ = std::fs::remove_file(&copy);
        fetched.map_err(|error| format!("Cannot restore the saved files. The clone needs the commit the run started from. {error}"))?;
        if self.head()? != snapshot.head {
            self.git(&["checkout", "-q", "--detach", &snapshot.head])?;
        }
        self.git(&["read-tree", "--reset", "-u", &snapshot.commit])?;
        self.git(&["reset", "-q", "--mixed", &snapshot.head])?;
        // Last, because `is_original` trusts the files of a checkout that has it.
        self.git(&["update-ref", &reference, &snapshot.commit])?;
        Ok(())
    }

    /// A repository of its own at `path`, with the changes of `snapshot` uncommitted. It
    /// borrows the objects of the checkout, so nothing is fetched and the history is there.
    pub fn copy(&self, snapshot: &Snapshot, path: &Path) -> Result<(), String> {
        const COPY: &str = r#"set -e
            objects=$(git rev-parse --path-format=absolute --git-path objects)
            shallow=$(git rev-parse --path-format=absolute --git-path shallow)
            exclude=$(git rev-parse --path-format=absolute --git-path info/exclude)
            git init -q --template= --object-format="$(git rev-parse --show-object-format)" "$1"
            cd "$1"
            printf '%s\n' "$objects" > .git/objects/info/alternates
            if [ -s "$shallow" ]; then cp "$shallow" .git/shallow; fi
            if [ -s "$exclude" ]; then mkdir -p .git/info; cp "$exclude" .git/info/exclude; fi
            git update-ref --no-deref HEAD "$2"
            git read-tree --reset -u "$3"
            git reset -q --mixed "$2"
            git add --intent-to-add --all --force"#;
        let failed = |problem: String| format!("Cannot copy the work: {problem}");
        std::fs::DirBuilder::new().mode(0o700).create(path).map_err(|error| failed(error.to_string()))?;
        if let Some((uid, gid)) = self.identity.user {
            std::os::unix::fs::chown(path, Some(uid), Some(gid)).map_err(|error| failed(error.to_string()))?;
        }
        let mut command = self.identity.command("sh");
        command.current_dir(&self.root).args(["-c", COPY, "sh"]).arg(path).args([&snapshot.head, &snapshot.commit]);
        match process::run(command, None, GIT_TIMEOUT) {
            Ok(run) if run.code == 0 => Ok(()),
            Ok(run) => Err(failed(run.stderr.trim().into())),
            Err(error) => Err(failed(error.to_string())),
        }
    }

    /// Give an empty layer over the checkout its own Git data, with the `HEAD` of `snapshot`,
    /// which was just saved. The files come from the checkout.
    pub fn layer(&self, snapshot: &Snapshot, path: &Path) -> Result<(), String> {
        const LAYER: &str = r#"set -e
            at() { git rev-parse --path-format=absolute --git-path "$1"; }
            objects=$(at objects) shallow=$(at shallow) exclude=$(at info/exclude)
            git init -q --template= --object-format="$(git rev-parse --show-object-format)" "$1"
            cd "$1"
            # The first path is hidden inside the layer, and the second one is empty outside it.
            printf '%s\n' "$objects" "$4" > .git/objects/info/alternates
            if [ -s "$shallow" ]; then cp "$shallow" .git/shallow; fi
            if [ -s "$exclude" ]; then mkdir -p .git/info; cp "$exclude" .git/info/exclude; fi
            git update-ref --no-deref HEAD "$2"
            # With the times of the files in it, Git need not read them all again.
            cp -p "$3" .git/index
            [ "$(git write-tree 2>/dev/null)" = "$(git rev-parse "$2^{tree}")" ] || git read-tree -m "$2" || git read-tree "$2""#;
        let failed = |problem: String| format!("Cannot prepare the layer: {problem}");
        let checkout = std::fs::metadata(&self.root).map_err(|error| failed(error.to_string()))?;
        std::fs::create_dir(layer::work(path))
            .and_then(|()| std::fs::create_dir(layer::objects(path)))
            .and_then(|()| std::fs::create_dir(path))
            .and_then(|()| std::fs::set_permissions(path, checkout.permissions()))
            .and_then(|()| std::os::unix::fs::chown(path, Some(checkout.uid()), Some(checkout.gid())))
            .map_err(|error| failed(error.to_string()))?;
        let mut command = self.identity.command("sh");
        command.current_dir(&self.root).args(["-c", LAYER, "sh"]).arg(path).arg(&snapshot.head).arg(self.index()).arg(layer::objects(path));
        match process::run(command, None, GIT_TIMEOUT) {
            Ok(run) if run.code == 0 => {}
            Ok(run) => return Err(failed(run.stderr.trim().into())),
            Err(error) => return Err(failed(error.to_string())),
        }
        // Without this mark, the Git data of the checkout would show through.
        #[cfg(target_os = "linux")]
        {
            let git =
                std::ffi::CString::new(path.join(".git").as_os_str().as_encoded_bytes()).map_err(|error| failed(error.to_string()))?;
            if unsafe { libc::setxattr(git.as_ptr(), c"user.overlay.opaque".as_ptr(), c"y".as_ptr().cast(), 1, 0) } != 0 {
                return Err(failed(std::io::Error::last_os_error().to_string()));
            }
        }
        Ok(())
    }

    /// Copy installed dependencies into a copy of the checkout, for programs that must run there.
    /// Nothing else that Git ignores goes with them, because it can hold secrets, such as `.env`.
    pub fn copy_dependencies(&self, path: &Path) -> std::process::Command {
        const COPY: &str = r#"
            copy="cp -RpH"
            if [ "$(uname)" = Darwin ]; then
                copy="cp -RpcH"
            elif cp --reflink=auto --version >/dev/null 2>&1; then
                copy="cp -RpH --reflink=auto"
            fi
            git ls-files --others --ignored --exclude-standard --directory -z | while IFS= read -r -d '' name; do
                name=${name%/}
                case "${name##*/}" in
                    node_modules | .venv | venv | vendor | deps | _build) ;;
                    *) continue ;;
                esac
                # It can also be a link to the folder of another checkout, which the copy must not change.
                { [ -d "$name" ] && [ ! -e "$1/$name" ]; } || continue
                mkdir -p "$(dirname "$1/$name")" && $copy "$name" "$1/$name" || exit 1
            done"#;
        let mut command = self.identity.command("bash");
        command.current_dir(&self.root).args(["-o", "pipefail", "-c", COPY, "bash"]).arg(path);
        command
    }

    /// Put the copy's own folders first on `PYTHONPATH` when its virtual environment has an editable
    /// install (see `editable_copy_paths`). Layers need nothing: there, the checkout's path is the copy.
    pub fn python_path(&self, command: &mut Command, copy: &Path) {
        // The checkout controls the files we inspect. Give the scan the shell user's permissions
        // and its own deadline, since the command's timeout has not started yet.
        let Ok(program) = std::env::current_exe() else { return };
        let mut scan = self.identity.command(&program.to_string_lossy());
        scan.arg("editable-paths").arg(copy);
        let Ok(run) = process::run(scan, None, Duration::from_secs(2)) else { return };
        if run.code == 0 {
            if let Ok(paths) = serde_json::from_slice(&run.stdout) {
                Self::prepend_python_path(command, paths);
            }
        }
    }

    fn prepend_python_path(command: &mut Command, paths: Vec<PathBuf>) {
        if paths.is_empty() {
            return;
        }
        let inherited = command.get_envs().find(|(name, _)| *name == "PYTHONPATH").map(|(_, value)| value.map(ToOwned::to_owned));
        let inherited = inherited.unwrap_or_else(|| std::env::var_os("PYTHONPATH"));
        let joined = std::env::join_paths(paths.into_iter().chain(inherited.iter().flat_map(std::env::split_paths)));
        if let Ok(joined) = joined {
            command.env("PYTHONPATH", joined);
        }
    }

    pub fn objects(&self) -> Result<PathBuf, String> {
        self.git(&["rev-parse", "--path-format=absolute", "--git-path", "objects"]).map(PathBuf::from)
    }

    /// Delete a layer or a copy.
    pub fn remove_layer(&self, path: &Path) -> Result<(), String> {
        // Always empty here. Only inside the layer does it show the objects of the checkout.
        let _ = std::fs::remove_dir(layer::objects(path));
        self.remove_copy(&layer::work(path))?;
        self.remove_copy(path)
    }

    pub fn remove_copy(&self, path: &Path) -> Result<(), String> {
        if !path.exists() || std::fs::remove_dir_all(path).is_ok() {
            return Ok(());
        }
        // Some package managers write folders that even their owner cannot change.
        let mut unlock = self.identity.command("chmod");
        unlock.args(["-R", "u+rwX"]).arg(path);
        let _ = process::run(unlock, None, GIT_TIMEOUT);
        std::fs::remove_dir_all(path).map_err(|error| format!("Cannot delete {}: {error}", path.display()))
    }

    /// Whether Git can merge without a checkout, which merging subagents needs.
    pub fn can_merge(&self) -> bool {
        self.git(&["merge-tree", "--write-tree", "HEAD", "HEAD"]).is_ok()
    }

    /// Fetch what a subagent saved in its copy, and keep it. `None` if it changed nothing since `base`.
    pub fn collect(&self, base: &Snapshot, copy: &Path, result: &Value, number: u64) -> Result<Option<String>, String> {
        let (Some(run), Some(commit)) = (result["run_id"].as_str(), result["snapshot"].as_str()) else { return Ok(None) };
        let kept = format!("{}-subagent-{number}", self.reference());
        self.git(&["fetch", "-q", "--no-tags", &copy.to_string_lossy(), &format!("refs/factory/{run}:{kept}")])?;
        Ok((!self.changed(&base.commit, commit).is_empty()).then(|| commit.into()))
    }

    pub fn changed(&self, from: &str, to: &str) -> Vec<String> {
        let names = self.git(&["-c", "core.quotePath=false", "diff-tree", "-r", "--name-only", from, to]).unwrap_or_default();
        names.lines().map(String::from).collect()
    }

    /// The test files of the commit `start` that name a file which `tree` changed, or are one or have
    /// its name. The files that changed take turns, so one that many tests name does not push the
    /// tests of another to the end. The second list has the ones that the change deleted.
    /// This can take long after a large change. Dropping the future kills the search.
    pub async fn tests_around(&self, start: &str, tree: &str) -> Result<(Vec<String>, Vec<String>), String> {
        const QUIET: [&str; 2] = ["-c", "core.quotePath=false"];
        let lines = |args: &[&str]| self.git(&[&QUIET, args].concat()).map(|text| text.lines().map(String::from).collect::<Vec<_>>());
        let mut changed = lines(&["diff-tree", "-r", "--no-renames", "--name-only", "--diff-filter=MDT", start, tree])?;
        let added = lines(&["diff-tree", "-r", "--no-renames", "--name-only", "--diff-filter=A", start, tree])?;
        let left: HashSet<_> = lines(&["ls-tree", "-r", "--name-only", tree])?.into_iter().collect();
        let mut tests = lines(&["ls-tree", "-r", "--name-only", start])?;
        // A new file can take the place of one that a test imports, such as `cart.js` beside `cart/index.js`.
        // Any other test with the name of a new file means another file.
        let mut modules: HashSet<_> = tests.iter().map(|path| Path::new(path).with_extension("")).collect();
        modules.extend(tests.iter().flat_map(|path| Path::new(path).ancestors().skip(1)).map(PathBuf::from));
        changed.extend(added.into_iter().filter(|path| modules.contains(&Path::new(path).with_extension(""))));
        tests.retain(|path| tested(path).is_some());

        let mut turns: HashMap<&String, usize> = HashMap::new();
        for path in &changed {
            let mut search = self.command(&QUIET);
            search.args(["grep", "--no-color", "-l", "-I", "-E"]);
            for pattern in mentions(path) {
                search.args(["-e", &pattern]);
            }
            search.arg(start);
            search.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
            let child = tokio::process::Command::from(search).spawn().map_err(|error| error.to_string())?;
            let _group = Group(child.id().expect("a running child") as i32);
            let run = tokio::time::timeout(GIT_TIMEOUT, child.wait_with_output()).await;
            let run = run.unwrap_or_else(|_| Err(std::io::Error::from_raw_os_error(libc::ETIMEDOUT))).map_err(|error| error.to_string())?;
            // Exit code 1 means that nothing was found.
            if !matches!(run.status.code(), Some(0 | 1)) {
                return Err(format!("git grep failed: {}", String::from_utf8_lossy(&run.stderr).trim()));
            }
            let found = String::from_utf8_lossy(&run.stdout);
            let found: HashSet<_> = found.lines().filter_map(|line| line.split_once(':')).map(|(_, path)| path).collect();
            let is_near = |test: &&String| *test == path || tested(test) == Some(stem(path)) || found.contains(test.as_str());
            let mut near: Vec<_> = tests.iter().filter(is_near).collect();
            near.sort_by_key(|test| std::cmp::Reverse(test.split('/').zip(path.split('/')).take_while(|(a, b)| a == b).count()));
            for (turn, test) in near.into_iter().enumerate() {
                let first = turns.entry(test).or_insert(turn);
                *first = turn.min(*first);
            }
        }
        let mut found: Vec<_> = turns.into_iter().map(|(test, turn)| (turn, test.clone())).collect();
        found.sort();
        Ok(found.into_iter().map(|(_, test)| test).partition(|test| left.contains(test)))
    }

    /// Add `commit`, which was made on `base`, to `merged`. Files that conflict stay as they are in `merged`.
    pub fn merge(&self, base: &Snapshot, merged: &Snapshot, commit: &str) -> Result<(Snapshot, Vec<Conflict>), String> {
        let merge = |driver: &[String]| {
            let mut args = vec!["-c", "merge.conflictStyle=zdiff3"];
            args.extend(driver.iter().map(String::as_str));
            args.extend(["merge-tree", "--write-tree", "-z", "--no-messages", &merged.commit, commit]);
            process::run(self.command(&args), None, GIT_TIMEOUT).map_err(|error| error.to_string())
        };
        let first = |run: &process::Output| String::from_utf8_lossy(&run.stdout).split('\0').next().unwrap_or_default().to_string();
        let driver = self.mergiraf();
        let mut run = merge(&driver)?;
        let mut marked = first(&run);
        if run.code != 0 && !driver.is_empty() {
            // Mergiraf may have crashed on a file, and then nothing marks the conflict.
            let plain = merge(&[])?;
            marked = first(&plain);
            if run.code > 1 {
                run = plain;
            }
        }
        if run.code > 1 {
            return Err(run.stderr.trim().into());
        }
        let out = String::from_utf8_lossy(&run.stdout).into_owned();
        let mut fields = out.split('\0').filter(|field| !field.is_empty());
        let mut tree = fields.next().unwrap_or_default().to_string();
        // Each field is "<mode> <object> <stage>\t<path>". Stage 2 is the file in `merged`.
        let mut ours = std::collections::BTreeMap::new();
        for (entry, path) in fields.filter_map(|field| field.split_once('\t')) {
            let file = ours.entry(path).or_insert(None);
            if let Some(entry) = entry.strip_suffix(" 2") {
                *file = Some(entry);
            }
        }
        let conflicts: Vec<_> =
            ours.keys().map(|path| Conflict { path: path.to_string(), text: self.conflict_text(&marked, path) }).collect();
        if !conflicts.is_empty() {
            let gone = format!("0 {}", "0".repeat(tree.len()));
            let entries: String = ours.iter().map(|(path, file)| format!("{}\t{path}\0", file.unwrap_or(&gone))).collect();
            let index = self.git_dir.join(format!("factory-{}.merge-index", self.run_id));
            let with_index = |args: &[&str], input: Option<&[u8]>| {
                let mut command = self.command(args);
                command.env("GIT_INDEX_FILE", &index);
                self.output_of(command, input).map(|out| String::from_utf8_lossy(&out).trim().to_string())
            };
            with_index(&["read-tree", &tree], None)?;
            with_index(&["update-index", "-z", "--index-info"], Some(entries.as_bytes()))?;
            tree = with_index(&["write-tree"], None)?;
            // Git gives some conflicts, such as a file against a folder, new paths that nobody asked for.
            let own = self.changed(&base.commit, commit);
            let changed = self.changed(&merged.tree, &tree);
            if changed.iter().any(|path| !own.contains(path)) {
                let paths: Vec<_> = conflicts.into_iter().map(|conflict| conflict.path).collect();
                return Err(format!("conflicts in {}", paths.join(", ")));
            }
            // When the incoming task renamed a file, stage 2 can hold our bytes at
            // their new path. Undo that exact move in the temporary index.
            if changed.iter().any(|path| ours.contains_key(path.as_str())) {
                let moves = self.git(&["diff-tree", "-r", "-M100%", "--diff-filter=R", "--name-status", "-z", &merged.tree, &tree])?;
                let mut undo = String::new();
                let mut fields = moves.split_terminator('\0');
                while let (Some(_), Some(from), Some(to)) = (fields.next(), fields.next(), fields.next()) {
                    if let Some(Some(entry)) = ours.get(to) {
                        undo += &format!("{gone}\t{to}\0{entry}\t{from}\0");
                    }
                }
                with_index(&["update-index", "-z", "--index-info"], Some(undo.as_bytes()))?;
                tree = with_index(&["write-tree"], None)?;
                if self.changed(&merged.tree, &tree).iter().any(|path| ours.contains_key(path.as_str())) {
                    return Err("a conflict would move or replace an earlier file".into());
                }
            }
        }
        // On `merged`, so work that starts from this can be merged the same way later.
        let commit = self.git(&["commit-tree", &tree, "-p", &merged.commit, "-m", "factory-harness merge"])?;
        Ok((Snapshot { head: base.head.clone(), tree, commit }, conflicts))
    }

    /// Git options that let Mergiraf merge the languages it knows. None if it is not installed.
    fn mergiraf(&self) -> Vec<String> {
        let mut command = self.identity.command("mergiraf");
        command.args(["languages", "--gitattributes"]);
        let Some(languages) = process::run(command, None, GIT_TIMEOUT).ok().filter(|run| run.code == 0) else { return vec![] };
        // The checkout's own .gitattributes still come first.
        let path = self.git_dir.join("factory-mergiraf.attributes");
        let mut write = self.identity.command("tee");
        write.arg(&path);
        if !process::run(write, Some(&languages.stdout), GIT_TIMEOUT).is_ok_and(|run| run.code == 0) {
            return vec![];
        }
        let attributes = format!("core.attributesFile={}", path.display());
        // Git treats exit 1 as a content conflict even if the driver failed before
        // writing a result. Keep the original input for a per-file Git fallback.
        let driver = r#"merge.mergiraf.driver=trial=$(mktemp) || exit 129
            trap 'rm -f "$trial"' EXIT
            if cp %A "$trial" && mergiraf merge --git -t 10000 %O "$trial" %B -p %P -l %L; then
                cat "$trial" > %A
            else
                git merge-file --zdiff3 --marker-size=%L -L first -L base -L second %A %O %B
            fi"#;
        ["-c", &attributes, "-c", driver].map(String::from).into()
    }

    /// The parts of a file in which Git marked a conflict.
    fn conflict_text(&self, tree: &str, path: &str) -> String {
        let file = self.output(self.command(&["cat-file", "blob", &format!("{tree}:{path}")])).unwrap_or_default();
        let mut inside = false;
        let mut text = String::new();
        for line in String::from_utf8_lossy(&file).lines() {
            inside |= line.starts_with("<<<<<<< ");
            if inside {
                text += &format!("{line}\n");
            }
            inside &= !line.starts_with(">>>>>>> ");
        }
        if text.len() > MAX_CONFLICT {
            let cut = (0..=MAX_CONFLICT).rev().find(|at| text.is_char_boundary(*at)).unwrap_or(0);
            text.truncate(cut);
            text += "\n[cut]\n";
        }
        text
    }

    /// Bring the files from `base` to `merged`. Changes nothing if a file no longer fits.
    pub fn apply(&self, base: &Snapshot, merged: &Snapshot) -> Result<(), String> {
        let patch = self.output(self.command(&[
            "diff-tree",
            "-r",
            "-p",
            "--binary",
            "--full-index",
            "--no-renames",
            &base.commit,
            &merged.commit,
        ]))?;
        if patch.is_empty() {
            return Ok(());
        }
        // A patch can still apply after a concurrent edit outside its context lines.
        if self.working_tree()? != base.tree || self.head()? != base.head {
            return Err("the files or HEAD no longer match the starting snapshot".into());
        }
        let run =
            process::run(self.command(&["apply", "--whitespace=nowarn"]), Some(&patch), GIT_TIMEOUT).map_err(|error| error.to_string())?;
        if run.code == 0 {
            Ok(())
        } else {
            Err(run.stderr.trim().into())
        }
    }

    /// Commits on the remote's default branch that the run does not have.
    pub fn commits_behind(&self) -> Option<u64> {
        self.git(&["rev-list", "--count", "HEAD..refs/remotes/origin/HEAD"]).ok()?.parse().ok()
    }
}

/// Read only small, regular files. Opening a pipe must not wait for a writer, even if the file
/// changes between discovery and opening it.
fn venv_text(path: &Path) -> Option<String> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;

    const LIMIT: u64 = 64 * 1024;
    let file = std::fs::File::options().read(true).custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_NOCTTY).open(path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut text = String::new();
    let size = file.take(LIMIT + 1).read_to_string(&mut text).ok()?;
    (size <= LIMIT as usize).then_some(text)
}

/// Folders of `copy` that its copied virtual environment's editable installs name. The `.pth` files of
/// an editable install name folders of the checkout the environment was created in, so Python in the
/// copy would import the checkout's code. The top folder is left out: `PYTHONPATH` precedes the
/// standard library, so a project file there could hide one of its modules, and Python already starts
/// in that folder.
pub fn editable_copy_paths(copy: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let mut remaining = 64 * 1024;
    for venv in [".venv", "venv"] {
        let dir = copy.join(venv);
        let Some(activate) = venv_text(&dir.join("bin/activate")) else { continue };
        let created = activate.lines().find_map(|line| {
            let value = line.trim().strip_prefix("export ").unwrap_or(line.trim()).strip_prefix("VIRTUAL_ENV=")?;
            // Python's venv leaves plain paths unquoted. Skip expressions such as $(cygpath ...).
            let path = match value.chars().next()? {
                quote @ ('\'' | '"') => value[1..].strip_suffix(quote)?,
                _ => value,
            };
            Path::new(path).is_absolute().then(|| PathBuf::from(path))
        });
        let Some(origin) = created.as_deref().and_then(Path::parent) else { continue };
        if origin == copy {
            continue;
        }
        let Ok(versions) = std::fs::read_dir(dir.join("lib")) else { continue };
        for site in versions.flatten().map(|version| version.path().join("site-packages")) {
            let Ok(entries) = std::fs::read_dir(&site) else { continue };
            for entry in entries.flatten().filter(|entry| entry.path().extension().is_some_and(|ext| ext == "pth")) {
                let Some(text) = venv_text(&entry.path()) else { continue };
                for line in text.lines().map(str::trim).filter(|line| line.starts_with('/')) {
                    let Ok(inside) = Path::new(line).strip_prefix(origin) else { continue };
                    if inside.as_os_str().is_empty() || inside.components().any(|part| part == std::path::Component::ParentDir) {
                        continue;
                    }
                    let mapped = copy.join(inside);
                    if mapped.exists() && !paths.contains(&mapped) {
                        // Keep the helper's reply and the resulting environment variable bounded.
                        let size = mapped.as_os_str().len() + 1;
                        if size > remaining {
                            return Vec::new();
                        }
                        remaining -= size;
                        paths.push(mapped);
                    }
                }
            }
        }
    }
    paths.sort();
    paths
}

#[cfg(test)]
mod tests {
    use super::*;

    // cargo test editable_python_installs
    #[test]
    fn editable_python_installs_in_a_copied_venv_lead_to_the_copy() {
        let root = tempfile::tempdir().unwrap();
        let (checkout, copy) = (root.path().join("checkout"), root.path().join("copy"));
        let site = copy.join(".venv/lib/python3.12/site-packages");
        for dir in [copy.join("src"), copy.join("packages/two/src"), copy.join(".venv/bin"), site.clone()] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(
            copy.join(".venv/bin/activate"),
            format!("VIRTUAL_ENV='{}'\nexport VIRTUAL_ENV\n", checkout.join(".venv").display()),
        )
        .unwrap();
        std::fs::write(site.join("_editable_impl_one.pth"), format!("{}\n", checkout.join("src").display())).unwrap();
        // The top folder, a folder missing from the copy and a path outside the checkout are not named.
        let other = [checkout.join("packages/two/src"), checkout.clone(), checkout.join("gone"), root.path().join("elsewhere")];
        let other: Vec<_> = other.iter().map(|path| path.display().to_string()).chain(["import _virtualenv".into()]).collect();
        std::fs::write(site.join("_editable_impl_two.pth"), other.join("\n")).unwrap();

        let mut command = Command::new("true");
        command.env("PYTHONPATH", "/kept");
        Workspace::prepend_python_path(&mut command, editable_copy_paths(&copy));
        let set = command.get_envs().find(|(name, _)| *name == "PYTHONPATH").and_then(|(_, value)| value).unwrap();
        let set: Vec<_> = std::env::split_paths(set).collect();
        assert_eq!(set, [copy.join("packages/two/src"), copy.join("src"), PathBuf::from("/kept")]);
        assert!(editable_copy_paths(&root.path().join("no-venv")).is_empty());
    }

    #[tokio::test]
    async fn tests_around_a_change_name_a_changed_file() {
        let root = tempfile::tempdir().unwrap();
        let run = |script: &str| {
            let run = Command::new("sh").current_dir(root.path()).args(["-ec", script]).output().unwrap();
            assert!(run.status.success(), "{}", String::from_utf8_lossy(&run.stderr));
        };
        run(r#"git init -q; git config user.name t; git config user.email t@example.com; git config commit.gpgSign false
            git config color.ui always; mkdir -p app/stock; echo old > app/stock/__init__.py; echo old > .gitignore; echo old > Makefile
            mkdir -p src/deep app/shop test
            for file in src/deep/export.mjs src/menu.a+b.ts src/list/index.ts app/shop/prices.py app/cart.ex src/unused.js; do
                mkdir -p "$(dirname $file)"; echo old > $file; done
            echo "import { x } from '../src/deep/export.mjs';" > test/path.test.mjs
            echo 'import x from "./export"' > src/deep/short.spec.ts
            echo "import x from '../menu.a+b'" > src/list/escaped.test.ts
            echo "import x from '../src/list';" > test/folder.test.ts
            echo 'from app.shop.prices import total' > test/test_total.py
            echo 'from app.shop import prices' > test/test_module.py
            echo 'defmodule CartTest do' > test/cart_test.exs
            echo 'const prices_export = "exports or an export"; exports(prices)' > test/variable.test.js
            echo "import x from '../src/menu.aab'" > test/dots.test.ts
            echo "import x from '../src/unused.js'" > test/unchanged.test.js
            mkdir -p src/payment src/refund.v2; echo old > src/payment/index.js; echo old > src/refund.v2/index.js
            echo "require('../src/refund.v2')" > test/version.test.js
            echo "require('../src/payment')" > test/checkout.test.js
            echo "import x from './export'" > test/helper.js
            echo "import x from './export'" > test/deleted.test.js
            echo 'from app.stock import count' > test/test_package.py
            echo "x = ''; y = 'Hello.'" > test/empty.test.js
            echo "read('../Makefile')" > test/plain.test.js
            echo 'nothing' > test/edited.test.js
            echo "import x from '../other/index.ts'; read('export.json')" > test/namesakes.test.ts
            for n in 1 2 3; do echo "import x from './export'" > src/deep/more$n.test.ts; done
            git add .; git commit -qm start"#);
        run("for file in src/deep/export.mjs src/menu.a+b.ts src/list/index.ts app/shop/prices.py app/cart.ex app/stock/__init__.py .gitignore Makefile test/edited.test.js; do echo new > $file; done
            echo new > src/payment.js; echo new > src/refund.v2.js; mkdir src/more; echo new > src/more/unused.js
            rm test/deleted.test.js; echo \"import x from './export'\" > test/added.test.js");
        let workspace = Workspace::open(root.path(), Identity::default(), "id").unwrap();
        let start = workspace.head().unwrap();
        let tree = workspace.working_tree().unwrap();
        let (mut found, deleted) = workspace.tests_around(&start, &tree).await.unwrap();
        assert_eq!(deleted, ["test/deleted.test.js"]);
        let place = |name: &str| found.iter().position(|path| path == name).unwrap();
        assert!(place("src/list/escaped.test.ts") < place("src/deep/more3.test.ts"), "{found:?}");
        assert!(place("src/deep/more3.test.ts") < place("test/path.test.mjs"), "{found:?}");
        found.sort();
        let expected = [
            "src/deep/more1.test.ts",
            "src/deep/more2.test.ts",
            "src/deep/more3.test.ts",
            "src/deep/short.spec.ts",
            "src/list/escaped.test.ts",
            "test/cart_test.exs",
            "test/checkout.test.js",
            "test/edited.test.js",
            "test/folder.test.ts",
            "test/path.test.mjs",
            "test/plain.test.js",
            "test/test_module.py",
            "test/test_package.py",
            "test/test_total.py",
            "test/version.test.js",
        ];
        assert_eq!(found, expected);
        let same = workspace.git(&["rev-parse", "HEAD^{tree}"]).unwrap();
        assert_eq!(workspace.tests_around(&start, &same).await.unwrap(), (vec![], vec![]));
    }
}

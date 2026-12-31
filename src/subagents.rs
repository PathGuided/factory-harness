//! Subagents: parts of the work that run at the same time. Each one is another process
//! of this program, with its own copy of the checkout, run folder and limits.
use crate::layer::{self, Mount};
use crate::openrouter::Model;
use crate::process;
use crate::saved::{self, Saved};
use crate::session::{broken, Session, Stop};
use crate::tools::{failed, Outcome};
use crate::workspace::{Conflict, Snapshot};
use serde_json::{json, Value};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// How long an interrupted subagent may take to stop its programs and save its log.
pub const GRACE: Duration = Duration::from_secs(10);
/// How long a check of the machine may take. The first program of a new container can be slow to load.
const CHECK: Duration = Duration::from_secs(60);

pub struct Part {
    pub number: u64,
    pub title: String,
    pub copy: PathBuf,
    pub run_dir: PathBuf,
}

/// What a part has to do, and with what.
pub struct Order<'a> {
    pub task: String,
    pub model: &'a Model,
    pub budget: f64,
    /// For a witness: the folder where it saves its probes.
    pub probes: Option<&'a Path>,
    /// The run folder of a finished part. This one continues its conversation.
    pub after: Option<PathBuf>,
}

pub struct Running {
    pub child: tokio::process::Child,
    /// It ends when this closes.
    pub input: Option<tokio::process::ChildStdin>,
    pub errors: tokio::task::JoinHandle<std::io::Result<String>>,
}

/// What became of the files that a part changed.
enum Work {
    Nothing,
    Unsaved(PathBuf),
    /// This commit has them, but they were not merged.
    Left(String, String),
    Merged {
        commit: String,
        applied: Vec<String>,
        conflicts: Vec<Conflict>,
    },
}

impl Session {
    /// Run the parts and merge what they changed. The agent waits meanwhile.
    pub async fn delegate(&mut self, input: &Value) -> Result<Outcome, Stop> {
        let text = |value: &Value| value.as_str().map(str::trim).filter(|text| !text.is_empty()).map(String::from);
        let tasks: Option<Vec<_>> = input["tasks"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|task| Some((text(&task["title"])?, text(&task["instructions"])?)))
            .collect();
        let Some(tasks) = tasks.filter(|tasks| !tasks.is_empty()) else {
            return Ok(failed("Not run. Give one or more tasks, each with a title and instructions."));
        };
        if tasks.len() > self.limits.subagents {
            return Ok(failed(format!("Not run. At most {} tasks can run at once.", self.limits.subagents)));
        }
        if let Some(problem) = self.save_files() {
            return Ok(failed(format!("Not run. The files could not be saved. {problem}")));
        }
        let base = self.snapshot.clone().expect("the snapshot that was just saved");
        let (parent, mut copies) = self.places().map_err(broken)?;
        let mut mount = None;

        // An equal share each, and one for the agent to finish with.
        let budget = (self.limits.budget_usd - self.cost) / (tasks.len() + 1) as f64;
        // For a part, the work so far is the starting commit. What differs from it is its own.
        let start = Snapshot { head: base.commit.clone(), ..base.clone() };
        let mut parts = vec![];
        let mut running = vec![];
        let model = self.agent.model.clone();
        for (title, instructions) in tasks {
            let part = self.new_part(&parent, title);
            if parts.is_empty() {
                mount = self.find_mount(&part.copy, &start)?;
            }
            let files = if mount.is_some() { "layer" } else { "copy" };
            self.log
                .event(
                    "subagent_start",
                    json!({ "number": part.number, "title": part.title, "run_dir": part.run_dir, "files": files, "budget_usd": budget }),
                )
                .map_err(broken)?;
            let order = Order {
                task: format!(
                    "Do this part of a larger task.\n\n# {}\n\n{instructions}\n\n# The complete task\n\nThis is here so that your part fits. Others do the rest, so change only what your part needs.\n\n{}",
                    part.title,
                    self.requirements()
                ),
                model: &model,
                budget,
                probes: None,
                after: None,
            };
            running.push(match self.prepare(&part.copy, &start, mount) {
                Ok(()) => self.start_part(&part, mount, order).await,
                Err(problem) => Err(problem),
            });
            parts.push(part);
        }
        let (ended, stopped) = self.wait_for_parts(running).await;

        let mut merged = base.clone();
        let mut results = vec![];
        for (part, errors) in parts.iter().zip(ended) {
            let mut result = self.settle_part(part, errors);
            let collected = if result["resumable"] == false {
                // The reported snapshot may be an earlier checkpoint.
                Err("The final files could not be saved.".into())
            } else {
                self.workspace.collect(&base, &part.copy, &result, part.number)
            };
            let work = match collected {
                Ok(None) => Work::Nothing,
                Err(problem) => {
                    // Keep the actual files, outside the path that resume cleans up after an interrupted run.
                    let recovered = part.copy.with_file_name(format!("{}-unsaved", part.number));
                    let path = if std::fs::rename(&part.copy, &recovered).is_ok() { recovered } else { part.copy.clone() };
                    if let Some(dir) = copies.take() {
                        let _ = dir.keep();
                    }
                    result["outcome"] = json!("error");
                    result["reason"] = json!(problem);
                    Work::Unsaved(path)
                }
                Ok(Some(commit)) if result["outcome"] != "finished" => Work::Left(commit, "it did not finish".into()),
                Ok(Some(commit)) => match self.workspace.merge(&base, &merged, &commit) {
                    Ok((both, conflicts)) => {
                        // Git can report a conflict under a different name after a rename.
                        let applied = self.workspace.changed(&merged.tree, &both.tree);
                        merged = both;
                        Work::Merged { commit, applied, conflicts }
                    }
                    Err(problem) => Work::Left(commit, format!("Git could not merge them ({problem})")),
                },
            };
            results.push((part, result, work));
        }
        let applied = if stopped.is_some() {
            Err("the operator interrupted".to_string())
        } else {
            self.workspace.apply(&base, &merged).map_err(|problem| format!("your checkout changed meanwhile ({problem})"))
        };

        let mut reports = vec![];
        let mut finished = false;
        for (part, result, work) in results {
            finished |= result["outcome"] == "finished";
            let left = |commit: &str, why: &str| {
                format!(
                    "Its changes are NOT in your checkout, because {why}. See them with `git diff {} {commit}`, and take over what you need.",
                    base.commit
                )
            };
            let changes = match (&work, &applied) {
                (Work::Nothing, _) => "It changed no files.".into(),
                (Work::Unsaved(path), _) => format!("Its changes were not merged. Recover the files in {}.", path.display()),
                (Work::Left(commit, why), _) => left(commit, why),
                (Work::Merged { commit, .. }, Err(why)) => left(commit, why),
                (Work::Merged { commit, applied, conflicts }, Ok(())) => {
                    let left_out: Vec<_> = conflicts.iter().map(|conflict| conflict.path.as_str()).collect();
                    let mut text = match (applied.is_empty(), left_out.is_empty()) {
                        (true, true) => "Its changes were already in your checkout.".into(),
                        (true, false) => String::new(),
                        (false, _) => format!("Its changes are in your checkout: {}. ", applied.join(", ")),
                    };
                    if !left_out.is_empty() {
                        text += &format!(
                            "Its changes to these files are NOT in your checkout, because they conflict with another task: {}. See them with `git diff {} {commit}`, and add what is missing.",
                            left_out.join(", "),
                            base.commit
                        );
                    }
                    text.trim_end().into()
                }
            };
            self.log
                .event(
                    "subagent_end",
                    json!({
                        "number": part.number, "outcome": result["outcome"], "reason": result["reason"],
                        "turns": result["turns"], "cost_usd": result["cost_usd"], "changes": changes,
                    }),
                )
                .map_err(broken)?;
            let reason = result["reason"].as_str().map(|reason| format!(": {reason}")).unwrap_or_default();
            let mut conflicts = String::new();
            if let (Work::Merged { conflicts: files, .. }, Ok(())) = (&work, &applied) {
                for file in files.iter().filter(|file| !file.text.is_empty()) {
                    conflicts += &format!("\n\nThe conflict in {}. Your checkout has the first version:\n\n{}", file.path, file.text);
                }
            }
            reports.push(format!(
                "## {}\n\nEnded as {}{reason}. {changes}{conflicts}\n\n{}",
                part.title,
                result["outcome"].as_str().unwrap_or("error"),
                result["report"].as_str().unwrap_or(""),
            ));
            if matches!(work, Work::Unsaved(_)) {
                continue;
            }
            if let Err(problem) = self.workspace.remove_layer(&part.copy) {
                self.log.event("warning", json!({ "message": problem })).map_err(broken)?;
            }
        }
        if let Some(stop) = stopped {
            return Err(stop);
        }
        reports.push("Nobody has checked the result as a whole. Read the changes and run the checks yourself.".into());
        Ok(Outcome { text: reports.join("\n\n"), is_error: !finished })
    }

    /// Where parts work, and the folder that holds it if that is not the run folder.
    pub fn places(&self) -> Result<(PathBuf, Option<tempfile::TempDir>), String> {
        let parent = self.run_dir.join("subagents");
        std::fs::create_dir_all(&parent)
            .and_then(|()| std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o711)))
            .map_err(|error| error.to_string())?;
        // Sandboxes can traverse the run folder but cannot write copies there.
        let copies = if self.identity.sandbox.is_some() {
            self.place_for_copies()?
        } else {
            let mut reach = self.identity.command("test");
            reach.arg("-x").arg(&parent);
            let reachable = process::run(reach, None, CHECK).is_ok_and(|run| run.code == 0);
            if reachable {
                None
            } else {
                self.place_for_copies()?
            }
        };
        Ok((copies.as_ref().map_or(parent, |dir| dir.path().into()), copies))
    }

    pub fn new_part(&mut self, parent: &Path, title: String) -> Part {
        self.subagents += 1;
        self.part_at(parent, self.subagents, title)
    }

    pub fn part_at(&self, parent: &Path, number: u64, title: String) -> Part {
        let run_dir = self.run_dir.join(format!("subagents/{number}"));
        Part { number, title, copy: parent.join(format!("{number}-copy")), run_dir }
    }

    /// How a layer can be mounted here, tried with one at `path`. `None` means copies.
    pub fn find_mount(&mut self, path: &Path, start: &Snapshot) -> Result<Option<Mount>, Stop> {
        if !cfg!(target_os = "linux") {
            return Ok(None);
        }
        let found = self.try_mounts(path, start).and_then(|mount| self.workspace.remove_layer(path).map(|()| mount));
        let Err(problem) = found else { return Ok(found.ok()) };
        let message = format!("Subagents get copies of the files instead of layers. {problem}");
        self.log.event("warning", json!({ "message": message })).map_err(broken)?;
        self.workspace.remove_layer(path).map_err(broken)?;
        Ok(None)
    }

    fn try_mounts(&self, path: &Path, start: &Snapshot) -> Result<Mount, String> {
        self.workspace.layer(&Snapshot { head: start.commit.clone(), ..start.clone() }, path)?;
        let mut args = vec!["check-layer".into(), start.commit.clone().into()];
        args.extend(self.shell_user_arg().map(Into::into));
        args.extend(self.sandbox_profile_args());
        let mut problems = vec![];
        for mount in [Mount::Own, Mount::Bubblewrap] {
            let check = layer::command(mount, &self.workspace.root, &self.workspace.objects()?, path, &args, self.identity)?;
            match process::run(check, None, CHECK) {
                Ok(run) if run.code == 0 => return Ok(mount),
                Ok(run) => problems.push(run.stderr.trim().lines().last().unwrap_or("It failed.").to_string()),
                Err(error) => problems.push(format!("{mount:?}: {error}")),
            }
        }
        Err(problems.join(" "))
    }

    pub fn shell_user_arg(&self) -> Option<String> {
        self.identity.user.map(|(uid, gid)| format!("--shell-user={uid}:{gid}"))
    }

    pub fn sandbox_profile_args(&self) -> Vec<std::ffi::OsString> {
        self.identity.sandbox_args()
    }

    /// Make a layer or a copy at `path`.
    pub fn prepare(&self, path: &Path, start: &Snapshot, mount: Option<Mount>) -> Result<(), String> {
        match mount {
            Some(_) => self.workspace.layer(start, path),
            None => self.workspace.copy(start, path),
        }
    }

    /// Start a part in the layer or copy that was prepared for it.
    pub async fn start_part(&mut self, part: &Part, mount: Option<Mount>, order: Order<'_>) -> Result<Running, String> {
        let root = &self.workspace.root;
        // An agent that knows its own path uses it in instructions. Followed literally, they
        // would send every part to work in the main checkout instead of its copy.
        // A layer is at the same path.
        let task = if mount.is_some() { order.task } else { move_path(&order.task, root, &part.copy) };
        let spec = part.run_dir.with_extension("md");
        std::fs::write(&spec, task).map_err(|error| format!("Cannot write {}: {error}", spec.display()))?;

        let model = order.model;
        let mut command = std::process::Command::new("");
        command.arg("run").arg(&spec).arg("--run-dir").arg(&part.run_dir).arg("--part-of").arg(root);
        command.args(["--model", &model.id]).args(model.pins.iter().flat_map(|pin| ["--provider", pin]));
        command.args(model.reasoning.iter().flat_map(|effort| ["--reasoning", effort]));
        command.args(self.stacks.iter().flat_map(|stack| ["--stack", stack]));
        command.arg(format!("--budget={}", order.budget));
        command.args(self.shell_user_arg());
        command.args(self.sandbox_profile_args());
        if let Some(probes) = order.probes {
            command.arg("--probes").arg(probes);
        }
        if let Some(after) = &order.after {
            command.arg("--after").arg(after);
        }
        let args: Vec<_> = command.get_args().map(Into::into).collect();
        let mut command = match mount {
            Some(mount) => layer::command(mount, root, &self.workspace.objects()?, &part.copy, &args, self.identity)?,
            None => {
                let mut command = std::process::Command::new(std::env::current_exe().map_err(|error| error.to_string())?);
                command.args(&args).current_dir(&part.copy).env_remove("OPENROUTER_API_KEY").env_remove("FACTORY_OPENROUTER_URL");
                self.workspace.python_path(&mut command, &part.copy);
                command
            }
        };
        if order.probes.is_some() {
            // An installed Python package can lead from a copy to the checkout.
            command.env("PYTHONDONTWRITEBYTECODE", "1");
        }
        // Its events are in its own run folder. A signal from the terminal reaches only this process.
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        command.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped());
        let mut child = tokio::process::Command::from(command).kill_on_drop(true).spawn().map_err(|error| error.to_string())?;
        if let Some(steps) = &mut self.steps {
            steps.unsettled.insert(part.number);
        }
        let mut input = child.stdin.take().expect("piped stdin");
        // If it has already ended, that shows when it is waited for.
        let connection = json!([self.client.key, self.client.url]);
        let _ = input.write_all(format!("{connection}\n").as_bytes()).await;
        // Drain stderr concurrently, but keep ownership of the child until it is reaped.
        let mut stderr = child.stderr.take().expect("piped stderr");
        let errors = tokio::spawn(async move {
            let mut bytes = Vec::new();
            stderr.read_to_end(&mut bytes).await?;
            Ok::<_, std::io::Error>(String::from_utf8_lossy(&bytes).into_owned())
        });
        Ok(Running { child, input: Some(input), errors })
    }

    /// Wait until all have ended. Returns what each wrote to stderr, and what stopped them early.
    pub async fn wait_for_parts(&mut self, mut parts: Vec<Result<Running, String>>) -> (Vec<String>, Option<Stop>) {
        let mut inputs: Vec<_> = parts.iter_mut().flatten().map(|part| part.input.take()).collect();
        let mut ended: Vec<Option<String>> = parts.iter().map(|part| part.as_ref().err().cloned()).collect();
        let stopped;
        {
            let wait = async {
                for (part, ended) in parts.iter_mut().zip(&mut ended) {
                    if let Ok(Running { child, errors, .. }) = part {
                        *ended = Some(match child.wait().await {
                            Ok(_) => match errors.await {
                                Ok(Ok(text)) => text,
                                Ok(Err(error)) => error.to_string(),
                                Err(error) => error.to_string(),
                            },
                            Err(error) => error.to_string(),
                        });
                    }
                }
            };
            tokio::pin!(wait);
            stopped = self.attend(&mut wait).await.err();
            if stopped.is_some() {
                inputs.clear();
                let _ = tokio::time::timeout(GRACE, wait).await;
            }
        }
        for (part, result) in parts.into_iter().zip(&ended) {
            if let (Ok(Running { mut child, errors, .. }), None) = (part, result) {
                let _ = child.kill().await;
                errors.abort();
            }
        }
        (ended.into_iter().map(Option::unwrap_or_default).collect(), stopped)
    }

    /// The result of an ended part. What it spent counts for this run.
    pub fn settle_part(&mut self, part: &Part, errors: String) -> Value {
        let (events, may_have_worked) = match std::fs::read(part.run_dir.join("events.jsonl")) {
            Ok(log) => (saved::complete_events(&log), !log.is_empty()),
            // Only a missing or empty log tells us the part never started work.
            Err(error) => (Vec::new(), error.kind() != std::io::ErrorKind::NotFound),
        };
        let mut result = match events.last() {
            Some(last) if last["type"] == "run_end" => last["result"].clone(),
            // It was killed, or it could not start.
            _ => json!({
                "resumable": !may_have_worked, "outcome": "error", "reason": errors.trim().lines().last().unwrap_or("It stopped without a result."),
                "cost_usd": Saved::read(&events).map_or(0., |saved| saved.total_cost),
            }),
        };
        if result["report"].as_str().is_none_or(str::is_empty) {
            result["report"] = json!("It gave no report.");
        }
        self.cost += result["cost_usd"].as_f64().unwrap_or(0.);
        if let Some(steps) = &mut self.steps {
            steps.unsettled.remove(&part.number);
        }
        for (total, name) in self.usage.iter_mut().zip(["input", "output", "cache_read", "cache_write"]) {
            *total += result["usage"][name].as_u64().unwrap_or(0);
        }
        result
    }

    /// Where copies of the checkout go. The run folder can be out of reach for the shell user,
    /// so for them it is a folder that only the harness can change.
    pub fn place_for_copies(&self) -> Result<Option<tempfile::TempDir>, String> {
        let dir = if self.identity.sandbox.is_some() {
            tempfile::tempdir()
        } else if self.identity.user.is_some() {
            tempfile::tempdir_in("/tmp")
        } else {
            return Ok(None);
        }
        .map_err(|error| error.to_string())?;
        if self.identity.user.is_some() {
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o711)).map_err(|error| error.to_string())?;
        }
        Ok(Some(dir))
    }
}

/// Name the folder `to` wherever `text` names `from` or something in it, but not where the same
/// characters are part of another path or a URL, such as `/work` in `/workers` or `http://work`.
pub fn move_path(text: &str, from: &Path, to: &Path) -> String {
    let (from, to) = (from.to_string_lossy(), to.to_string_lossy());
    let in_name = |char: char| char.is_alphanumeric() || matches!(char, '_' | '-');
    let mut moved = String::new();
    let mut done = 0;
    for (at, _) in text.match_indices(&*from) {
        let before = &text[..at];
        let word = before.trim_end_matches(|char: char| char.is_ascii_alphabetic());
        let starts = match before.chars().next_back() {
            None => true,
            Some('/') => before.ends_with("://"),
            Some('_') => !before.trim_end_matches('_').ends_with(char::is_alphanumeric),
            // An option can touch its path, as in `-I/work`, and so can the `\n` in a string.
            Some(char) if char.is_ascii_alphabetic() => match word.strip_suffix('-') {
                Some(rest) => !rest.ends_with(|char| in_name(char) || matches!(char, '.' | '/')),
                None => word.ends_with('\\') && before.len() == word.len() + 1 && matches!(char, 'n' | 'r' | 't'),
            },
            Some(char) => !char.is_alphanumeric() && !".-~$})".contains(char),
        };
        let mut after = text[at + from.len()..].chars();
        let ends = match after.next() {
            Some('.') => !after.next().is_some_and(in_name),
            next => !next.is_some_and(in_name),
        };
        if starts && ends {
            moved += &text[done..at];
            moved += &to;
            done = at + from.len();
        }
    }
    moved + &text[done..]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_is_moved_only_as_a_whole() {
        let moved = |text: &str| move_path(text, Path::new("/work"), Path::new("/copy"));
        for text in [
            "cd /work && ls '/work/src'. In /work.",
            "file:///work/a -I/work/b -isystem/work/c PATH=/work/bin:/work",
            r#"**/work/a.txt** “/work/b” _/work/c_ • /work "x\n/work/d""#,
        ] {
            assert_eq!(moved(text), text.replace("/work", "/copy"));
        }
        let others = "/workers /work-old /work.bak /srv/work src/work ./work ~/work $HOME/work ${X}/work my-old/work é/work \
                      http://host/work http://work:8080/a postgres://work:pw@db";
        assert_eq!(moved(others), others);
    }
}

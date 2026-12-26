//! Subagents: parts of the work that run at the same time. Each one is another process
//! of this program, with its own copy of the checkout, run folder and limits.
use crate::layer::{self, Mount};
use crate::process;
use crate::saved::Saved;
use crate::session::{broken, Session, Stop};
use crate::tools::{failed, Outcome};
use crate::workspace::{Conflict, Snapshot};
use serde_json::{json, Value};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// How long an interrupted subagent may take to stop its programs and save its log.
const GRACE: Duration = Duration::from_secs(10);
/// How long a check of the machine may take. The first program of a new container can be slow to load.
const CHECK: Duration = Duration::from_secs(60);

struct Part {
    number: u64,
    title: String,
    copy: PathBuf,
    run_dir: PathBuf,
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
        let parent = self.run_dir.join("subagents");
        std::fs::create_dir_all(&parent)
            .and_then(|()| std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o711)))
            .map_err(|error| broken(error.to_string()))?;
        // The shell user must be able to reach the files.
        let mut reach = self.identity.command("test");
        reach.arg("-x").arg(&parent);
        let reachable = process::run(reach, None, CHECK).is_ok_and(|run| run.code == 0);
        let mut copies = if reachable { None } else { self.place_for_copies()? };

        // An equal share each, and one for the agent to finish with.
        let budget = (self.limits.budget_usd - self.cost) / (tasks.len() + 1) as f64;
        let mut parts = vec![];
        let mut inputs = vec![];
        let mut running = vec![];
        let mut mount = None;
        for (index, (title, instructions)) in tasks.into_iter().enumerate() {
            self.subagents += 1;
            let number = self.subagents;
            let part = Part {
                number,
                title,
                copy: copies.as_ref().map_or(parent.as_path(), |dir| dir.path()).join(format!("{number}-copy")),
                run_dir: parent.join(number.to_string()),
            };
            if index == 0 && cfg!(target_os = "linux") {
                match self.find_mount(&part, &base) {
                    Ok(found) => mount = Some(found),
                    Err(problem) => {
                        let message = format!("Subagents get copies of the files instead of layers. {problem}");
                        self.log.event("warning", json!({ "message": message })).map_err(broken)?;
                        self.workspace.remove_layer(&part.copy).map_err(broken)?;
                    }
                }
            }
            let files = if mount.is_some() { "layer" } else { "copy" };
            self.log
                .event(
                    "subagent_start",
                    json!({ "number": number, "title": part.title, "run_dir": part.run_dir, "files": files, "budget_usd": budget }),
                )
                .map_err(broken)?;
            let mut child = self.start_part(&part, &instructions, &base, budget, mount);
            parts.push(part);
            if let Ok(child) = &mut child {
                let mut input = child.stdin.take().expect("piped stdin");
                // If it has already ended, that shows below.
                let _ = input.write_all(format!("{}\n", self.client.key).as_bytes()).await;
                inputs.push(input);
            }
            running.push(child.map(|mut child| {
                // Drain stderr concurrently, but keep ownership of the child until it is reaped.
                let mut stderr = child.stderr.take().expect("piped stderr");
                let errors = tokio::spawn(async move {
                    let mut bytes = Vec::new();
                    stderr.read_to_end(&mut bytes).await?;
                    Ok::<_, std::io::Error>(String::from_utf8_lossy(&bytes).into_owned())
                });
                (child, errors)
            }));
        }

        let mut ended: Vec<Option<String>> = running.iter().map(|part| part.as_ref().err().cloned()).collect();
        let stopped;
        {
            let wait = async {
                for (part, ended) in running.iter_mut().zip(&mut ended) {
                    if let Ok((child, errors)) = part {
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
        for (part, result) in running.into_iter().zip(&ended) {
            if let (Ok((mut child, errors)), None) = (part, result) {
                let _ = child.kill().await;
                errors.abort();
            }
        }

        let mut merged = base.clone();
        let mut results = vec![];
        for (part, errors) in parts.iter().zip(ended) {
            let mut result = self.settle_part(part, errors.unwrap_or_default());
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

    /// How a layer can be mounted here, tried with the one for this part.
    fn find_mount(&self, part: &Part, base: &Snapshot) -> Result<Mount, String> {
        self.workspace.layer(base, &part.copy)?;
        let mut args = vec!["check-layer".into(), base.commit.clone().into()];
        args.extend(self.identity.0.map(|(uid, gid)| format!("--shell-user={uid}:{gid}").into()));
        let mut problems = vec![];
        for mount in [Mount::Own, Mount::Bubblewrap] {
            let check = layer::command(mount, &self.workspace.root, &self.workspace.objects()?, &part.copy, &args)?;
            match process::run(check, None, CHECK) {
                Ok(run) if run.code == 0 => return Ok(mount),
                Ok(run) => problems.push(run.stderr.trim().lines().last().unwrap_or("It failed.").to_string()),
                Err(error) => problems.push(format!("{mount:?}: {error}")),
            }
        }
        Err(problems.join(" "))
    }

    fn start_part(
        &self,
        part: &Part,
        instructions: &str,
        base: &Snapshot,
        budget: f64,
        mount: Option<Mount>,
    ) -> Result<tokio::process::Child, String> {
        let root = &self.workspace.root;
        // In the copy, the work so far is the starting commit. What differs from it is the part's own.
        match mount {
            // The first one was already used to find out how to mount.
            Some(_) if part.copy.exists() => {}
            Some(_) => self.workspace.layer(base, &part.copy)?,
            None => self.workspace.copy(&Snapshot { head: base.commit.clone(), ..base.clone() }, &part.copy)?,
        }
        let task = format!(
            "Do this part of a larger task.\n\n# {}\n\n{instructions}\n\n# The complete task\n\nThis is here so that your part fits. Others do the rest, so change only what your part needs.\n\n{}",
            part.title,
            self.requirements()
        );
        // An agent that knows its own path uses it in instructions. Followed literally, they
        // would send every part to work in the main checkout instead of its copy.
        // A layer is at the same path.
        let task = if mount.is_some() { task } else { task.replace(&*root.to_string_lossy(), &part.copy.to_string_lossy()) };
        let spec = part.run_dir.with_extension("md");
        std::fs::write(&spec, task).map_err(|error| format!("Cannot write {}: {error}", spec.display()))?;

        let model = &self.agent.model;
        let mut command = std::process::Command::new("");
        command.arg("run").arg(&spec).arg("--run-dir").arg(&part.run_dir).arg("--part-of").arg(root);
        command.args(["--model", &model.id]).args(model.pins.iter().flat_map(|pin| ["--provider", pin]));
        command.args(model.reasoning.iter().flat_map(|effort| ["--reasoning", effort]));
        command.args(self.stacks.iter().flat_map(|stack| ["--stack", stack]));
        command.arg(format!("--budget={budget}")).arg(format!("--minutes={}", self.time_left().as_secs_f64() / 60.));
        command.arg(format!("--turns={}", self.limits.turns));
        if let Some((uid, gid)) = self.identity.0 {
            command.arg(format!("--shell-user={uid}:{gid}"));
        }
        let args: Vec<_> = command.get_args().map(Into::into).collect();
        let mut command = match mount {
            Some(mount) => layer::command(mount, root, &self.workspace.objects()?, &part.copy, &args)?,
            None => {
                let mut command = std::process::Command::new(std::env::current_exe().map_err(|error| error.to_string())?);
                command.args(&args).current_dir(&part.copy).env_remove("OPENROUTER_API_KEY");
                command
            }
        };
        // Its events are in its own run folder. A signal from the terminal reaches only this process.
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        command.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped());
        tokio::process::Command::from(command).kill_on_drop(true).spawn().map_err(|error| error.to_string())
    }

    /// The result of an ended part. What it spent counts for this run.
    fn settle_part(&mut self, part: &Part, errors: String) -> Value {
        let (events, may_have_worked) = match std::fs::read(part.run_dir.join("events.jsonl")) {
            Ok(log) => {
                // A kill can split a UTF-8 character in the last line. Keep the complete events.
                let events: Vec<Value> = log
                    .split_inclusive(|&byte| byte == b'\n')
                    .filter(|line| line.ends_with(b"\n"))
                    .filter_map(|line| serde_json::from_slice(line).ok())
                    .collect();
                (events, !log.is_empty())
            }
            // Only a missing or empty log tells us the part never started work.
            Err(error) => (Vec::new(), error.kind() != std::io::ErrorKind::NotFound),
        };
        let mut result = match events.last() {
            Some(last) if last["type"] == "run_end" => last["result"].clone(),
            // It was killed, or it could not start.
            _ => json!({
                "resumable": !may_have_worked, "outcome": "error", "reason": errors.trim().lines().last().unwrap_or("It stopped without a result."),
                "cost_usd": Saved::read(&events).map_or(0., |saved| saved.cost),
            }),
        };
        if result["report"].as_str().is_none_or(str::is_empty) {
            result["report"] = json!("It gave no report.");
        }
        self.cost += result["cost_usd"].as_f64().unwrap_or(0.);
        for (total, name) in self.usage.iter_mut().zip(["input", "output", "cache_read", "cache_write"]) {
            *total += result["usage"][name].as_u64().unwrap_or(0);
        }
        result
    }

    /// Where copies of the checkout go. The run folder can be out of reach for the shell user,
    /// so for them it is a folder that only the harness can change.
    pub fn place_for_copies(&self) -> Result<Option<tempfile::TempDir>, Stop> {
        if self.identity.0.is_none() {
            return Ok(None);
        }
        let dir = tempfile::tempdir_in("/tmp").map_err(|error| broken(error.to_string()))?;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o711)).map_err(|error| broken(error.to_string()))?;
        Ok(Some(dir))
    }
}

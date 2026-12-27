//! The witness check: another model tries to prove that the finished work breaks the task. Each
//! proof is a small program, a probe. The harness runs it again in a fresh layer or copy, and
//! shows the agent only those that fail there. Modulator decides what a run of a probe means.
use crate::layer::{self, Mount};
use crate::openrouter::Model;
use crate::process;
use crate::session::{broken, Session, Stop};
use crate::subagents::{move_path, Order, Part};
use crate::tools;
use crate::workspace::{Snapshot, Workspace};
use serde_json::{json, Value};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

/// Time that a search leaves for the agent to repair what it finds.
const REPAIR: Duration = Duration::from_secs(60);
/// The witness is told that a probe must end within a minute.
const PROBE_SECONDS: u64 = 90;
const COPY_SECONDS: u64 = 300;
const MAX_PROBE_BYTES: usize = 256 * 1024;
const SHORT: Duration = Duration::from_secs(60);

pub struct Witness {
    pub model: Model,
    /// The task and instructions that the last search used. A new instruction allows a new search.
    searched: Option<String>,
    /// All probes that the agent was told about, with their last run.
    probes: Vec<Value>,
    /// The files that they ran on last, or that were searched last.
    tree: Option<String>,
    /// How often the agent was told about failures since all probes passed last.
    told: u8,
    /// Why the last search is not complete.
    search_skipped: Option<String>,
    /// Why the last repetition is not complete.
    repeat_skipped: Option<String>,
    /// Kept until the run ends, because the agent can read the probes there.
    folder: Option<(PathBuf, Option<tempfile::TempDir>)>,
    /// Layers and copies made so far, for their names.
    places: u64,
}

/// What a phase found, for its event.
enum Phase {
    Search,
    Repeat,
}

impl Witness {
    pub fn new(model: Model) -> Self {
        let search_skipped = Some("The run ended first.".into());
        Self { model, searched: None, probes: vec![], tree: None, told: 0, search_skipped, repeat_skipped: None, folder: None, places: 0 }
    }

    /// What is known about the files `tree`. A failure stays known until its probe passes.
    /// `requirements` are the task and instructions that the run ends with.
    pub fn result(&self, tree: Option<&str>, requirements: Option<&str>) -> Value {
        let status = |probe: &Value| probe["run"]["status"].as_str().unwrap_or("").to_string();
        let mut reason = self.repeat_skipped.clone().or_else(|| self.search_skipped.clone());
        if reason.is_none() && requirements.is_some_and(|now| self.searched.as_deref() != Some(now)) {
            reason = Some("There was no search for the last instruction.".into());
        }
        if reason.is_none() && (tree.is_none() || self.tree.as_deref() != tree) {
            reason = Some("The files changed after the check.".into());
        }
        if reason.is_none() && self.probes.iter().any(|probe| !fails(probe) && status(probe) != "passed") {
            reason = Some("A probe that failed before could not run again.".into());
        }
        let outcome = match &reason {
            _ if self.probes.iter().any(fails) => "failing",
            Some(_) => "skipped",
            None if self.probes.is_empty() => "none",
            None => "passed",
        };
        let short = |probe: &Value| json!({ "summary": probe["summary"], "requirement": probe["quote"], "command": probe["runCmd"], "status": probe["run"]["status"] });
        json!({ "model": self.model.id, "outcome": outcome, "reason": reason, "probes": self.probes.iter().map(short).collect::<Vec<_>>() })
    }
}

fn fails(probe: &Value) -> bool {
    matches!(probe["run"]["status"].as_str(), Some("failed" | "timeout"))
}

fn text<'a>(value: &'a Value, name: &str) -> &'a str {
    value[name].as_str().unwrap_or("")
}

/// Whether this names something below the folder that it is relative to.
fn is_below(path: &Path) -> bool {
    path.file_name().is_some() && path.components().all(|part| matches!(part, Component::Normal(_) | Component::CurDir))
}

impl Session {
    /// Check the finished work. Returns what the agent must be told, or `None` if the run can end.
    pub async fn witness_check(&mut self) -> Result<Option<String>, Stop> {
        let Some(mut witness) = self.witness.take() else { return Ok(None) };
        let message = self.check_with(&mut witness).await;
        self.witness = Some(witness);
        message
    }

    async fn check_with(&mut self, witness: &mut Witness) -> Result<Option<String>, Stop> {
        if let Some(problem) = self.save_files() {
            return self.end_phase(witness, Phase::Search, Some(format!("The files could not be saved. {problem}")), &[]).map(|()| None);
        }
        let snapshot = self.snapshot.clone().expect("the snapshot that was just saved");
        // Without a change the result is known: the agent decided that its work is right.
        let untold = witness.told == 0 && witness.probes.iter().any(fails);
        if untold || (!witness.probes.is_empty() && witness.tree.as_ref() != Some(&snapshot.tree)) {
            if let Some(message) = self.repeat(witness, &snapshot).await? {
                return Ok(Some(message));
            }
        }
        let requirements = self.requirements();
        if witness.searched.as_ref() == Some(&requirements) {
            return Ok(None);
        }
        witness.searched = Some(requirements.clone());
        self.search(witness, &requirements, &snapshot).await
    }

    /// `probes` are those of this phase, also the ones that say nothing about the work.
    fn end_phase(&mut self, witness: &mut Witness, phase: Phase, skipped: Option<String>, probes: &[Value]) -> Result<(), Stop> {
        let phase = match phase {
            Phase::Search => {
                witness.search_skipped = skipped;
                "search"
            }
            Phase::Repeat => {
                witness.repeat_skipped = skipped;
                "repeat"
            }
        };
        let result = witness.result(witness.tree.as_deref(), None);
        self.log
            .event(
                "witness",
                json!({ "phase": phase, "model": witness.model.id, "outcome": result["outcome"], "reason": result["reason"], "probes": probes }),
            )
            .map_err(broken)
    }

    /// Let the witness look for violations, and run its probes again.
    async fn search(&mut self, witness: &mut Witness, requirements: &str, snapshot: &Snapshot) -> Result<Option<String>, Stop> {
        let time = self.time_left().saturating_sub(REPAIR) / 2;
        let budget = (self.limits.budget_usd - self.cost) / 2.;
        if time < REPAIR || budget <= 0. {
            let what = if budget <= 0. { "spending" } else { "time" };
            let reason = format!("The {what} limit leaves too little for a search.");
            return self.end_phase(witness, Phase::Search, Some(reason), &[]).map(|()| None);
        }
        let mut probes = vec![];
        witness.search_skipped = Some("The run ended during the search.".into());
        let ended = self.look_for_violations(witness, requirements, snapshot, budget, time, &mut probes).await;
        // What was already proved stays proved, also if the rest was skipped or interrupted.
        let failing: Vec<_> = probes.iter().filter(|probe| fails(probe)).cloned().collect();
        witness.probes.extend(failing.iter().cloned());
        witness.tree = Some(snapshot.tree.clone());
        if !failing.is_empty() {
            witness.told = 0;
        }
        self.end_phase(witness, Phase::Search, ended?.err(), &probes)?;
        self.tell(witness, &failing, None)
    }

    /// Run the same probes on the repaired work. The agent hears once more about those that still fail.
    async fn repeat(&mut self, witness: &mut Witness, snapshot: &Snapshot) -> Result<Option<String>, Stop> {
        let mut probes = witness.probes.clone();
        let mut skipped = None;
        let mount = match self.witness_folder(witness) {
            Ok(parent) => self.find_mount(&parent.join("probe-copy"), snapshot)?,
            Err(problem) => {
                skipped = Some(problem);
                None
            }
        };
        for probe in &mut probes {
            if skipped.is_none() {
                skipped = self.run_probe(witness, probe, snapshot, mount, false).await?.err();
            }
        }
        if skipped.is_none() {
            witness.tree = Some(snapshot.tree.clone());
        }
        witness.probes = probes.clone();
        // A probe that did not run again keeps its last result, so nobody knows whether it still fails.
        let known = skipped.is_none();
        self.end_phase(witness, Phase::Repeat, skipped, &probes)?;
        let failing: Vec<_> = probes.iter().filter(|probe| fails(probe)).cloned().collect();
        if known && failing.is_empty() {
            witness.told = 0;
        }
        if !known || witness.told > 1 {
            return Ok(None);
        }
        let total = (witness.told > 0).then_some(probes.len());
        self.tell(witness, &failing, total)
    }

    /// The message for the agent, if something fails and the limits allow a repair.
    fn tell(&mut self, witness: &mut Witness, failing: &[Value], total: Option<usize>) -> Result<Option<String>, Stop> {
        if failing.is_empty() {
            return Ok(None);
        }
        let limit = match () {
            _ if self.time_left() < REPAIR => Some("time"),
            _ if self.cost >= self.limits.budget_usd => Some("spending"),
            _ if self.agent.turns >= self.limits.turns => Some("turn"),
            _ => None,
        };
        if let Some(limit) = limit {
            witness.repeat_skipped = Some(format!("The {limit} limit left too little for a repair."));
            return Ok(None);
        }
        witness.told += 1;
        let message = self.engine("witnessMessage", json!({ "model": witness.model.id, "witnesses": failing, "total": total }))?;
        Ok(message.as_str().map(String::from))
    }

    /// Where the witness and its probes work, and where the probes are saved.
    fn witness_folder(&self, witness: &mut Witness) -> Result<PathBuf, String> {
        if witness.folder.is_none() {
            witness.folder = Some(self.places()?);
        }
        Ok(witness.folder.as_ref().expect("the folder that was just set").0.clone())
    }

    /// Fill `probes` with what the witness found and what became of it here. The inner error
    /// says why that is not everything.
    async fn look_for_violations(
        &mut self,
        witness: &mut Witness,
        requirements: &str,
        snapshot: &Snapshot,
        budget: f64,
        time: Duration,
        probes: &mut Vec<Value>,
    ) -> Result<Result<(), String>, Stop> {
        let parent = match self.witness_folder(witness) {
            Ok(parent) => parent,
            Err(problem) => return Ok(Err(problem)),
        };
        let part = self.new_part(&parent, "Witness".into());
        let folder = parent.join(format!("{}-probes", part.number));
        let made = std::fs::create_dir(&folder).and_then(|()| match self.identity.0 {
            Some((uid, gid)) => std::os::unix::fs::chown(&folder, Some(uid), Some(gid)),
            None => Ok(()),
        });
        if let Err(error) = made {
            return Ok(Err(format!("Cannot create {}: {error}", folder.display())));
        }
        let mount = self.find_mount(&part.copy, snapshot)?;
        let files = if mount.is_some() { "layer" } else { "copy" };
        self.log
            .event(
                "subagent_start",
                json!({
                    "number": part.number, "title": part.title, "model": witness.model.id, "run_dir": part.run_dir, "files": files, "budget_usd": budget,
                }),
            )
            .map_err(broken)?;
        let task = self.engine("witnessTask", json!({ "task": requirements, "witnessDir": folder }))?;
        let order = Order {
            task: task.as_str().unwrap_or_default().into(),
            model: &witness.model,
            budget,
            time,
            probes: Some(&folder),
            after: None,
        };
        let prepared = self.prepare_to_run(&part.copy, snapshot, mount).await;
        let running = match &prepared {
            Ok(Ok(())) => self.start_part(&part, mount, order).await,
            Ok(Err(problem)) => Err(problem.clone()),
            Err(_) => Err("The run was interrupted.".into()),
        };
        let (mut errors, mut stopped) = self.wait_for_parts(vec![running]).await;
        let result = self.settle_part(&part, errors.remove(0));
        self.log
            .event(
                "subagent_end",
                json!({
                    "number": part.number, "outcome": result["outcome"], "reason": result["reason"], "turns": result["turns"], "cost_usd": result["cost_usd"],
                }),
            )
            .map_err(broken)?;
        stopped = prepared.err().or(stopped);
        if stopped.is_none() && result["outcome"] == "finished" {
            let listed = self.engine("witnesses", result["report"].clone())?;
            for (index, mut probe) in listed.as_array().cloned().unwrap_or_default().into_iter().enumerate() {
                self.keep_probe(&mut probe, index + 1, &part, &folder);
                probes.push(probe);
            }
        }
        self.clear(&part.copy)?;
        if let Some(stop) = stopped {
            return limit(stop).map(Err);
        }
        if result["outcome"] != "finished" {
            let reason = result["reason"].as_str().or(result["outcome"].as_str()).unwrap_or("no reason");
            return Ok(Err(format!("The witness did not finish: {reason}")));
        }
        let mut skipped = Ok(());
        for probe in probes {
            if !probe["code"].is_string() {
                let problem = "The witness did not save a probe that it named, or it is too large.";
                probe["run"] = json!({ "status": "probe-invalid", "output": problem });
                skipped = Err(problem.into());
            } else if let Err(reason) = self.run_probe(witness, probe, snapshot, mount, true).await? {
                skipped = Err(reason);
                // The others may still run, unless the time is over.
                if self.time_left().is_zero() {
                    break;
                }
            }
        }
        Ok(skipped)
    }

    /// Read a probe while the files of the witness are still there. Paths in it name the checkout,
    /// also when the witness worked in a copy.
    fn keep_probe(&self, probe: &mut Value, number: usize, part: &Part, folder: &Path) {
        let root = &self.workspace.root;
        let local = |text: &str| move_path(text, &part.copy, root);
        let (file, dest) = (PathBuf::from(local(text(probe, "file"))), PathBuf::from(local(text(probe, "relDest"))));
        // The places where Modulator looks, in the same order.
        let within = |path: &Path, folder: &Path| path.strip_prefix(folder).unwrap_or(path).to_path_buf();
        let name = PathBuf::from(file.file_name().unwrap_or_default());
        let saved = [within(&file, folder), name].map(|path| (folder, path, false));
        let used = [within(&file, root), within(&dest, root)].map(|path| (part.copy.as_path(), path, true));
        for (base, path, in_checkout) in saved.into_iter().chain(used).filter(|(_, path, _)| is_below(path)) {
            // As the shell user, who can plant a link here but not read more through it than before.
            let mut read = self.identity.command("sh");
            read.args(["-c", "[ -f \"$1\" ] && [ ! -L \"$1\" ] && head -c \"$2\" \"$1\"", "sh"]).arg(base.join(&path));
            read.arg((MAX_PROBE_BYTES + 1).to_string());
            let Ok(run) = process::run(read, None, SHORT) else { continue };
            let Ok(code) = String::from_utf8(run.stdout) else { continue };
            if run.code != 0 || code.is_empty() || code.len() > MAX_PROBE_BYTES {
                continue;
            }
            let kept = if in_checkout {
                folder.join(format!("probe-{number}-{}", path.file_name().unwrap_or_default().to_string_lossy()))
            } else {
                folder.join(&path)
            };
            probe["code"] = json!(local(&code));
            probe["runCmd"] = json!(local(text(probe, "runCmd")));
            probe["relDest"] = match (dest.as_os_str().is_empty(), in_checkout) {
                (true, true) => json!(path),
                _ => json!(within(&dest, root)),
            };
            probe["path"] = json!(kept);
            return;
        }
    }

    /// Run one probe on the saved files, in a layer or copy that nothing has used before. The
    /// inner error says why the harness could not run it. Then its last result stays.
    async fn run_probe(
        &mut self,
        witness: &mut Witness,
        probe: &mut Value,
        snapshot: &Snapshot,
        mount: Option<Mount>,
        first: bool,
    ) -> Result<Result<(), String>, Stop> {
        witness.places += 1;
        let parent = match self.witness_folder(witness) {
            Ok(parent) => parent,
            Err(problem) => return Ok(Err(problem)),
        };
        // A program that the last one left running can still write to its files, so each has a new name, also after a resume.
        let copy = parent.join(format!("{}-{}-copy", self.subagents, witness.places));
        let mut run = match self.prepare_to_run(&copy, snapshot, mount).await {
            Ok(Ok(())) => match self.probe_command(probe, &parent, &copy, mount, first) {
                Ok(command) => self.attend(tools::capture(command, PROBE_SECONDS)).await.map(Ok),
                Err(problem) => Ok(Err(problem)),
            },
            Ok(Err(problem)) => Ok(Err(problem)),
            Err(stop) => Err(stop),
        };
        if let Ok(Ok(run)) = &mut run {
            // Ends what the probe left running, because it could still write to these files.
            run.background = None;
        }
        self.clear(&copy)?;
        let run = match run {
            Ok(Ok(run)) if run.started => run,
            Ok(Ok(run)) => return Ok(Err(run.text)),
            Ok(Err(problem)) => return Ok(Err(problem)),
            Err(stop) => return limit(stop).map(Err),
        };
        let output = move_path(&run.text, &copy, &self.workspace.root);
        let mut result = json!({ "code": run.exit_code, "timedOut": run.timed_out, "output": output });
        result["status"] = self.engine("judgeProbe", result.clone())?;
        probe["run"] = result;
        Ok(Ok(()))
    }

    fn probe_command(
        &self,
        probe: &Value,
        parent: &Path,
        copy: &Path,
        mount: Option<Mount>,
        first: bool,
    ) -> Result<std::process::Command, String> {
        // The agent and the witness can change or delete the saved probe, so write it again each time.
        // A link in its path must not lead to the checkout.
        const SAVE: &str = r#"
            folder=$(dirname -- "$1"); mkdir -p -- "$folder" || exit
            case "$(cd -- "$folder" && pwd -P)/" in "$(cd -- "$2" && pwd -P)"/*-probes/*) ;; *) echo "It is behind a link." >&2; exit 1 ;; esac
            new=$(mktemp "$1.XXXXXX") && cat > "$new" && chmod 755 "$new" && mv -f "$new" "$1""#;
        // Exit code 126 means that the probe could not run. On its first run, it must not replace a file.
        const RUN: &str = r#"
            if [ -n "$2" ]; then
                case "/$2/" in //* | */../* | */.git/*) exit 126 ;; esac
                if [ "$3" = first ] && { [ -e "$2" ] || [ -L "$2" ]; }; then exit 126; fi
                folder=$(dirname -- "$2")
                mkdir -p -- "$folder" || exit 126
                case "$(cd -- "$folder" && pwd -P)/" in "$(pwd -P)"/*) ;; *) exit 126 ;; esac
                new=$(mktemp "$folder/probe.XXXXXX") && cat -- "$1" > "$new" && chmod 755 "$new" && mv -f -- "$new" "$2" || exit 126
            fi
            exec bash -c "$4""#;
        let root = &self.workspace.root;
        let here = |text: &str| if mount.is_some() { text.into() } else { move_path(text, root, copy) };
        let mut save = self.identity.command("sh");
        save.args(["-c", SAVE, "sh", text(probe, "path")]).arg(parent);
        let saved = process::run(save, Some(here(text(probe, "code")).as_bytes()), SHORT).map_err(|error| error.to_string())?;
        if saved.code != 0 {
            return Err(format!("The probe could not be saved: {}", saved.stderr.trim()));
        }
        let when = if first { "first" } else { "again" };
        let args = ["-c", RUN, "bash", text(probe, "path"), text(probe, "relDest"), when, &here(text(probe, "runCmd"))]
            .map(std::ffi::OsString::from);
        let mut command = self.command_at(copy, mount, args.into())?;
        command.env("PYTHONDONTWRITEBYTECODE", "1");
        Ok(command)
    }

    /// Bash with these arguments in a prepared layer or copy.
    pub fn command_at(&self, copy: &Path, mount: Option<Mount>, args: Vec<std::ffi::OsString>) -> Result<std::process::Command, String> {
        let mut command = match mount {
            Some(mount) => {
                let mut inside = vec!["in-shell".into()];
                inside.extend(self.shell_user_arg().map(Into::into));
                inside.push("--".into());
                inside.extend(args);
                layer::command(mount, &self.workspace.root, &self.workspace.objects()?, copy, &inside)?
            }
            None => {
                let mut command = self.identity.command("bash");
                command.args(args).current_dir(copy);
                Workspace::python_path(&mut command, copy);
                command
            }
        };
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        Ok(command)
    }

    /// Prepare a layer or copy in which the project can run. A copy needs what is installed.
    pub async fn prepare_to_run(&mut self, path: &Path, start: &Snapshot, mount: Option<Mount>) -> Result<Result<(), String>, Stop> {
        if let Err(problem) = self.prepare(path, start, mount) {
            return Ok(Err(problem));
        }
        if mount.is_none() {
            let mut command = self.workspace.copy_dependencies(path);
            std::os::unix::process::CommandExt::process_group(&mut command, 0);
            let run = self.attend(tools::capture(command, COPY_SECONDS)).await?;
            if run.exit_code != Some(0) {
                return Ok(Err(format!("The dependencies could not be copied: {}", run.text.trim())));
            }
        }
        Ok(Ok(()))
    }

    pub fn clear(&mut self, path: &Path) -> Result<(), Stop> {
        match self.workspace.remove_layer(path) {
            Ok(()) => Ok(()),
            Err(problem) => self.log.event("warning", json!({ "message": problem })).map_err(broken),
        }
    }
}

/// The work already passed its checks. So a limit that ends this check does not end the run.
fn limit(stop: Stop) -> Result<String, Stop> {
    match stop {
        Stop::End(end) if end.is_limit() => Ok(end.why()),
        stop => Err(stop),
    }
}

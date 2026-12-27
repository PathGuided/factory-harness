//! Required checks: commands from the operator's plan. The harness runs them itself, on exactly the
//! files that the agent leaves, so a result cannot be claimed or belong to other files.
use crate::layer::Mount;
use crate::session::{broken, end, Session, Stop};
use crate::subagents::move_path;
use crate::tools;
use crate::workspace::{ChangeTimes, Snapshot};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::Instant;

/// How much of the output of a failed check the agent sees. The end usually says what failed.
const SHOWN: usize = 4000;

/// The results of one check, as its events have them.
#[derive(Default, Debug)]
pub struct Results {
    /// On the starting commit.
    pub before: Option<Value>,
    /// The last one on the agent's work.
    pub last: Option<Value>,
}

/// The saved files of the checkout, and when they changed last.
pub struct Files {
    pub saved: Snapshot,
    times: ChangeTimes,
}

pub struct Checks {
    /// The checks of the plan, with `id`, `title`, `command` and `timeout`. One that the harness
    /// does not run has the reason in `skipped`.
    pub plan: Vec<Value>,
    pub results: HashMap<String, Results>,
    /// Where the checks run, and how the files get there.
    place: Option<(PathBuf, Option<tempfile::TempDir>, Option<Mount>)>,
    runs: u64,
}

/// Read a plan in the format of github.com/PathGuided/verification-planning. Of its `gates`, only
/// `id` and `command` are needed here.
pub fn read_plan(path: &Path) -> Result<Vec<Value>, String> {
    let problem = |text: String| format!("{}: {text}", path.display());
    let plan = std::fs::read_to_string(path).map_err(|error| problem(error.to_string()))?;
    let plan: Value = serde_json::from_str(&plan).map_err(|error| problem(format!("not valid JSON: {error}")))?;
    let gates = plan["gates"].as_array().ok_or_else(|| problem("it needs a list `gates`".into()))?;
    let mut seen = HashSet::new();
    let mut checks = vec![];
    for gate in gates {
        let id = gate["id"].as_str().filter(|id| !id.is_empty()).ok_or_else(|| problem("each gate needs an `id`".into()))?;
        if !seen.insert(id) {
            return Err(problem(format!("two gates have the id {id}")));
        }
        if !gate["timeout"].is_null() && gate["timeout"].as_u64().is_none_or(|seconds| seconds == 0) {
            return Err(problem(format!("the timeout of {id} must be a number of seconds")));
        }
        let command = gate["command"].as_str().unwrap_or("").trim();
        let skipped = match gate["phase"].as_str() {
            Some(phase) if phase != "merge" => Some(format!("It belongs to the phase `{phase}`.")),
            _ if gate["required"] == false => Some("It is not required.".into()),
            _ if command.is_empty() => Some("It has no command.".into()),
            _ => None,
        };
        checks.push(json!({ "id": id, "title": gate["title"], "command": command, "timeout": gate["timeout"], "step": gate["ownerStep"], "skipped": skipped }));
    }
    if checks.iter().all(|check| check["skipped"].is_string()) {
        return Err(problem("no gate has a command that must pass before the merge".into()));
    }
    Ok(checks)
}

fn id(check: &Value) -> &str {
    check["id"].as_str().unwrap_or("")
}

/// What a person calls it, with its command.
fn line(check: &Value) -> String {
    let title = check["title"].as_str().map(|title| format!(" ({title})")).unwrap_or_default();
    format!("- {}{title}: `{}`", id(check), check["command"].as_str().unwrap_or(""))
}

impl Checks {
    pub fn new(plan: Vec<Value>, results: HashMap<String, Results>) -> Self {
        Self { plan, results, place: None, runs: 0 }
    }

    fn to_run(&self) -> impl Iterator<Item = &Value> {
        self.plan.iter().filter(|check| check["skipped"].is_null())
    }

    fn last(&self, check: &Value) -> Option<&Value> {
        self.results.get(id(check))?.last.as_ref()
    }

    fn passed(&self, check: &Value, tree: &str) -> bool {
        self.last(check).is_some_and(|last| last["status"] == "passed" && last["tree"] == tree)
    }

    pub fn all_passed(&self, tree: Option<&str>) -> bool {
        tree.is_some_and(|tree| self.to_run().all(|check| self.passed(check, tree)))
    }

    fn of_steps(&self, steps: &[u64]) -> impl Iterator<Item = &Value> {
        let steps = steps.to_vec();
        self.to_run().filter(move |check| check["step"].as_u64().is_some_and(|step| steps.contains(&step)))
    }

    /// The checks that belong to these steps, for their subagent.
    pub fn commands_of(&self, steps: &[u64]) -> String {
        self.of_steps(steps).map(line).collect::<Vec<_>>().join("\n")
    }

    /// For a reviewer, who sees the same files.
    pub fn summary(&self) -> String {
        let lines: Vec<_> = self.to_run().map(line).collect();
        format!("The harness ran these required checks on exactly these files, and they passed:\n{}", lines.join("\n"))
    }

    /// What is known about the files `tree`.
    pub fn result(&self, tree: Option<&str>) -> Value {
        let one = |check: &Value| {
            let last = self.last(check);
            let (status, reason) = match last {
                _ if check["skipped"].is_string() => (json!("not-run"), check["skipped"].clone()),
                None => (json!("not-run"), json!("The run ended first.")),
                Some(last) if tree.is_none_or(|tree| last["tree"] != tree) => (json!("stale"), json!("The files changed after it.")),
                Some(last) => (last["status"].clone(), Value::Null),
            };
            let field = |name: &str| last.map_or(Value::Null, |last| last[name].clone());
            json!({
                "id": check["id"], "title": check["title"], "command": check["command"], "status": status, "reason": reason,
                "exit_code": field("exit_code"), "seconds": field("seconds"),
                "before": self.results.get(id(check)).and_then(|results| results.before.as_ref()).map(|before| &before["status"]),
            })
        };
        self.plan.iter().map(one).collect()
    }
}

impl Session {
    /// Run the checks before the agent changes anything, and tell it about them. A check that passes
    /// already says less about the change than one that fails.
    pub async fn checks_before(&mut self) -> Result<(), Stop> {
        let Some(mut checks) = self.checks.take() else { return Ok(()) };
        let done = self.run_before(&mut checks).await;
        self.checks = Some(checks);
        done
    }

    async fn run_before(&mut self, checks: &mut Checks) -> Result<(), Stop> {
        let open: Vec<_> =
            checks.to_run().filter(|check| checks.results.get(id(check)).is_none_or(|results| results.before.is_none())).cloned().collect();
        if open.is_empty() || self.has_replied() {
            return Ok(());
        }
        let files = self.saved_files()?;
        for check in &open {
            let result = self.run_check(checks, check, &files, None, "before").await?;
            checks.results.entry(id(check).into()).or_default().before = Some(result);
        }
        let lines = checks.to_run().map(|check| {
            let before = checks.results[id(check)].before.as_ref();
            let now = if before.is_some_and(|before| before["status"] == "passed") { "passes" } else { "fails" };
            format!("{} It {now} now.", line(check))
        });
        let lines = lines.collect::<Vec<_>>().join("\n");
        self.say(&format!(
            "[required checks] When you finish, the harness runs these commands itself, on a fresh copy of your files. The work is finished only when each of them exits with 0.\n{lines}"
        ))
    }

    /// Run the checks that have not passed on these files. Returns what the agent must repair.
    pub async fn required_checks(&mut self) -> Result<Option<String>, Stop> {
        let Some(mut checks) = self.checks.take() else { return Ok(None) };
        let problem = self.run_required(&mut checks).await;
        self.checks = Some(checks);
        problem
    }

    async fn run_required(&mut self, checks: &mut Checks) -> Result<Option<String>, Stop> {
        let files = self.saved_files()?;
        let open: Vec<_> = checks.to_run().filter(|check| !checks.passed(check, &files.saved.tree)).cloned().collect();
        // The ones that failed before come first. The others wait until those pass.
        let failed_before = |check: &Value| checks.last(check).is_some_and(|last| last["status"] != "passed");
        let (first, rest): (Vec<_>, Vec<_>) = open.into_iter().partition(failed_before);
        let mut failing = vec![];
        for group in [first, rest] {
            for check in group {
                let result = self.run_check(checks, &check, &files, None, "finish").await?;
                if result["status"] != "passed" {
                    failing.push(describe(&check, &result, checks));
                }
                checks.results.entry(id(&check).into()).or_default().last = Some(result);
            }
            if !failing.is_empty() {
                let text = "[required checks] The harness ran the required checks on your files. These do not pass:";
                return Ok(Some(format!("{text}\n\n{}\n\nRepair the work, then finish again.", failing.join("\n\n"))));
            }
        }
        Ok(None)
    }

    /// Run the checks that belong to these steps on their merged work, which is not in the checkout
    /// yet. Returns what must be repaired.
    pub async fn checks_of_steps(&mut self, steps: &[u64], files: &Files, merged: &Snapshot) -> Result<Option<String>, Stop> {
        let Some(mut checks) = self.checks.take() else { return Ok(None) };
        let result = self.run_of_steps(&mut checks, steps, files, merged).await;
        self.checks = Some(checks);
        let failing = result?;
        Ok((!failing.is_empty()).then(|| format!("These required checks do not pass on the merged work:\n\n{}", failing.join("\n\n"))))
    }

    async fn run_of_steps(&mut self, checks: &mut Checks, steps: &[u64], files: &Files, merged: &Snapshot) -> Result<Vec<String>, Stop> {
        let mut failing = vec![];
        for check in checks.of_steps(steps).cloned().collect::<Vec<_>>() {
            let result = self.run_check(checks, &check, files, Some(merged), "step").await?;
            if result["status"] != "passed" {
                failing.push(describe(&check, &result, checks));
            }
            checks.results.entry(id(&check).into()).or_default().last = Some(result);
        }
        Ok(failing)
    }

    pub fn saved_files(&mut self) -> Result<Files, Stop> {
        // The times come first, so they also show a change while the files are saved.
        let times = self.workspace.change_times();
        match (times, self.save_files()) {
            (Ok(times), None) => Ok(Files { saved: self.snapshot.clone().expect("the snapshot that was just saved"), times }),
            (Err(problem), _) | (_, Some(problem)) => end("blocked", format!("The required checks need the saved files. {problem}")),
        }
    }

    /// Run one check on the saved files, or on the `merged` ones, in a layer or copy that nothing has used before.
    pub async fn run_check(
        &mut self,
        checks: &mut Checks,
        check: &Value,
        files: &Files,
        merged: Option<&Snapshot>,
        when: &str,
    ) -> Result<Value, Stop> {
        let (copy, running) = self.start_check(checks, check, files, merged).await?;
        let ran = match self.attend(running).await {
            Ok(ran) => ran,
            Err(stop) => {
                self.clear(&copy)?;
                return Err(stop);
            }
        };
        self.end_check(checks, check, files, merged, when, &copy, ran)
    }

    /// Prepare a check. It starts when the result is awaited.
    pub async fn start_check(
        &mut self,
        checks: &mut Checks,
        check: &Value,
        Files { saved, .. }: &Files,
        merged: Option<&Snapshot>,
    ) -> Result<(PathBuf, impl Future<Output = (tools::BashRun, f64)> + Send + 'static), Stop> {
        if checks.place.is_none() {
            let (folder, temporary) = match self.places() {
                Ok(places) => places,
                Err(problem) => return cannot(check, &problem),
            };
            let mount = self.find_mount(&folder.join("check-copy"), saved)?;
            checks.place = Some((folder, temporary, mount));
        }
        let (folder, _, mount) = checks.place.as_ref().expect("the place that was just set");
        let mount = *mount;
        checks.runs += 1;
        // Also new after a resume, because an old program can still write to the old files.
        let copy = folder.join(format!("check-{}-{}", crate::log::now_ms(), checks.runs));
        let command = match self.prepare_check(&copy, check, saved, merged, mount).await {
            Ok(Ok(command)) => command,
            Ok(Err(problem)) => {
                self.clear(&copy)?;
                return cannot(check, &problem);
            }
            Err(stop) => {
                self.clear(&copy)?;
                return Err(stop);
            }
        };
        // Without a timeout of its own, a check ends with the run at the latest.
        let timeout = check["timeout"].as_u64().unwrap_or(self.time_left().as_secs() + 1);
        let running = async move {
            let started = Instant::now();
            let mut run = tools::capture(command, timeout).await;
            let seconds = (started.elapsed().as_secs_f64() * 10.).round() / 10.;
            // Ends what the check left running, because it could still write to these files.
            run.background = None;
            (run, seconds)
        };
        Ok((copy, running))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn end_check(
        &mut self,
        checks: &Checks,
        check: &Value,
        Files { saved, times }: &Files,
        merged: Option<&Snapshot>,
        when: &str,
        copy: &Path,
        (run, seconds): (tools::BashRun, f64),
    ) -> Result<Value, Stop> {
        self.clear(copy)?;
        if !run.started {
            return cannot(check, &run.text);
        }
        // A layer shows the files of the checkout, which a program in the background can change.
        let in_layer = checks.place.as_ref().is_some_and(|(_, _, mount)| mount.is_some());
        let changed = in_layer && !self.workspace.change_times().is_ok_and(|now| now == *times);
        let status = match run.exit_code {
            _ if changed => "files-changed",
            _ if run.timed_out => "timeout",
            Some(0) => "passed",
            _ => "failed",
        };
        let result = json!({
            "id": check["id"], "when": when, "command": check["command"], "status": status, "exit_code": run.exit_code,
            "seconds": seconds, "tree": merged.unwrap_or(saved).tree, "output": move_path(&run.text, copy, &self.workspace.root),
        });
        self.log.event("check", result.clone()).map_err(broken)?;
        Ok(result)
    }

    async fn prepare_check(
        &mut self,
        copy: &Path,
        check: &Value,
        saved: &Snapshot,
        merged: Option<&Snapshot>,
        mount: Option<Mount>,
    ) -> Result<Result<std::process::Command, String>, Stop> {
        let prepared = match merged {
            Some(merged) => self.prepare_at(copy, saved, merged, mount).await?,
            None => self.prepare_to_run(copy, saved, mount).await?,
        };
        if let Err(problem) = prepared {
            return Ok(Err(problem));
        }
        let command = check["command"].as_str().unwrap_or("");
        let command = if mount.is_some() { command.into() } else { move_path(command, &self.workspace.root, copy) };
        Ok(self.command_at(copy, mount, vec!["-c".into(), command.into()]))
    }
}

fn cannot<T>(check: &Value, problem: &str) -> Result<T, Stop> {
    end("blocked", format!("The check {} could not run: {problem}", id(check)))
}

/// The command with its output, for the agent.
pub fn describe(check: &Value, result: &Value, checks: &Checks) -> String {
    let output = result["output"].as_str().unwrap_or("").trim_end();
    let cut = output.char_indices().rev().nth(SHOWN - 1).map_or(0, |(at, _)| at);
    let output = if cut > 0 { format!("[...]\n{}", &output[cut..]) } else { output.to_string() };
    let how = match result["exit_code"].as_i64() {
        _ if result["status"] == "files-changed" => {
            "Files in the checkout changed while it ran, so its result does not count. Stop the program that changes them.".into()
        }
        _ if result["status"] == "timeout" => "It did not end in time.".into(),
        Some(code) => format!("Exit code {code}."),
        None => "It was killed by a signal.".into(),
    };
    let before = checks.results.get(id(check)).and_then(|results| results.before.as_ref());
    let before = match before.map(|before| before["status"] == "passed") {
        Some(true) => " It passed before your changes.",
        Some(false) => " It failed before your changes too.",
        None => "",
    };
    format!("{}\n{how}{before}\n{output}", line(check)).trim_end().to_string()
}

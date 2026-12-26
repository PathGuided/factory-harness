//! Steps of a prepared plan. Each one starts as soon as the steps that it needs are merged, so
//! independent steps run at the same time. Subagents do them, and the main agent gets the merged work.
use crate::checks::Files;
use crate::layer::Mount;
use crate::log::now_ms;
use crate::saved::{complete_events, logged_cost, Saved};
use crate::session::{broken, end, Session, Stop};
use crate::subagents::{Order, Part, Running, GRACE};
use crate::tools;
use crate::workspace::Snapshot;
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::sync::watch;
use tokio::task::JoinSet;

/// How often the work of a step may fail before the main agent gets it.
const MAX_FAILURES: u64 = 3;
/// The end of the name of a folder with files that could not be saved.
const UNSAVED: &str = "-unsaved";
/// Why no subagent works on a step.
const OWN: &str = "The main agent does it.";
/// How long the merged work may take to appear in a layer.
const SWITCH_SECONDS: u64 = 300;
/// How often `status.json` is written when nothing changes.
pub const BEAT: Duration = Duration::from_secs(10);

struct Step {
    number: u64,
    name: String,
    text: String,
    requires: Vec<u64>,
    status: String,
    reason: Option<String>,
    attempts: u64,
    subagent: Option<u64>,
    /// What the subagent said about its finished work.
    report: String,
}

pub struct Steps {
    list: Vec<Step>,
    parallel: usize,
    /// The main agent has the work now.
    pub over: bool,
    /// Subagents whose cost is not in the cost of the run yet.
    pub unsettled: BTreeSet<u64>,
    written: Option<Instant>,
}

/// Steps that one subagent does in a row, because nothing else can run between them.
#[derive(Default)]
struct Unit {
    steps: Vec<u64>,
    /// Other units, by their place in the list.
    needs: Vec<usize>,
    /// How many steps wait for this one in the longest row.
    weight: usize,
    state: State,
    attempts: u64,
    /// Attempts whose own work was not good enough. A conflict is not one: it happens only after
    /// another step was merged, so it cannot go on for ever.
    failures: u64,
    /// The budget of the attempt that runs.
    budget: f64,
    /// For another attempt: what to repair, the files to start from, and the merged work in them.
    repair: Option<(String, (Snapshot, Snapshot))>,
}

#[derive(Clone, Copy, Default, PartialEq)]
enum State {
    #[default]
    Waiting,
    Running,
    Done,
    Failed,
}

struct Attempt {
    part: Part,
    start: Snapshot,
    /// The merged work that is in `start`.
    from: Snapshot,
}

/// Where the steps work.
struct Place<'a> {
    files: &'a Files,
    folder: &'a Path,
    mount: Option<Mount>,
}

/// Read the steps of a plan. The details of a step can be in a file beside the plan.
pub fn read_plan(path: &Path) -> Result<Vec<Value>, String> {
    let problem = |text: String| format!("{}: {text}", path.display());
    let plan = std::fs::read_to_string(path).map_err(|error| problem(error.to_string()))?;
    let plan: Value = serde_json::from_str(&plan).map_err(|error| problem(format!("not valid JSON: {error}")))?;
    let given = plan["steps"].as_array().filter(|steps| !steps.is_empty()).ok_or_else(|| problem("it needs a list `steps`".into()))?;
    let mut steps = vec![];
    let mut needs: HashMap<u64, Vec<u64>> = HashMap::new();
    for step in given {
        let number = step["step"].as_u64().ok_or_else(|| problem("each step needs a number `step`".into()))?;
        let requires = match &step["requires"] {
            Value::Null => Some(vec![]),
            requires => requires.as_array().and_then(|list| list.iter().map(Value::as_u64).collect()),
        };
        let requires = requires.ok_or_else(|| problem(format!("`requires` of step {number} must be a list of step numbers")))?;
        if needs.insert(number, requires.clone()).is_some() {
            return Err(problem(format!("two steps have the number {number}")));
        }
        let details = path.with_file_name(format!("step-{number:03}-subspec.md"));
        let text = match std::fs::read_to_string(&details) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => step["description"].as_str().unwrap_or("").into(),
            Err(error) => return Err(format!("{}: {error}", details.display())),
        };
        let name = step["name"].as_str().unwrap_or("").trim();
        if name.is_empty() && text.trim().is_empty() {
            return Err(problem(format!("step {number} needs a `name` or a `description`")));
        }
        steps.push(json!({ "step": number, "name": name, "text": text.trim(), "requires": requires }));
    }
    if let Some((number, missing)) =
        needs.iter().find_map(|(number, list)| Some((number, list.iter().find(|need| !needs.contains_key(need))?)))
    {
        return Err(problem(format!("step {number} requires step {missing}, which is not in the plan")));
    }
    // Whatever is left when nothing more can start waits for itself.
    let mut open: BTreeSet<u64> = needs.keys().copied().collect();
    while let Some(next) = open.iter().copied().find(|number| needs[number].iter().all(|need| !open.contains(need))) {
        open.remove(&next);
    }
    match open.first() {
        Some(number) => Err(problem(format!("step {number} waits for itself through `requires`"))),
        None => Ok(steps),
    }
}

impl Steps {
    /// `events` has the last event of each step.
    pub fn new(plan: &[Value], events: &HashMap<u64, Value>, parallel: usize, over: bool) -> Option<Self> {
        let text = |value: &Value| value.as_str().unwrap_or("").to_string();
        let step = |step: &Value| {
            let number = step["step"].as_u64().unwrap_or(0);
            let last = events.get(&number).unwrap_or(&Value::Null);
            Step {
                number,
                name: text(&step["name"]),
                text: text(&step["text"]),
                requires: step["requires"].as_array().into_iter().flatten().filter_map(Value::as_u64).collect(),
                status: last["status"].as_str().unwrap_or("waiting").into(),
                reason: last["reason"].as_str().map(String::from),
                attempts: last["attempt"].as_u64().unwrap_or(0),
                subagent: last["subagent"].as_u64(),
                report: text(&last["report"]),
            }
        };
        (!plan.is_empty()).then(|| Self {
            list: plan.iter().map(step).collect(),
            parallel,
            over,
            unsettled: BTreeSet::new(),
            written: None,
        })
    }

    fn get(&self, number: u64) -> &Step {
        self.list.iter().find(|step| step.number == number).expect("a step of the plan")
    }

    /// The steps that are not done, in an order that they can be done in, and what each one waits
    /// for. A step that is needed through another one is left out.
    fn open(&self) -> Vec<(u64, Vec<u64>)> {
        let mut left: Vec<_> = self.list.iter().filter(|step| step.status != "done").collect();
        let mut sorted: Vec<(u64, Vec<u64>)> = vec![];
        // For each step, all that must come before it.
        let mut before: HashMap<u64, BTreeSet<u64>> = HashMap::new();
        while !left.is_empty() {
            let at = left.iter().position(|step| step.requires.iter().all(|need| !left.iter().any(|other| other.number == *need)));
            let step = left.remove(at.expect("a plan without a circle"));
            let needs: BTreeSet<u64> = step.requires.iter().copied().filter(|need| before.contains_key(need)).collect();
            let through: BTreeSet<u64> = needs.iter().flat_map(|need| before[need].iter().copied()).collect();
            sorted.push((step.number, needs.difference(&through).copied().collect()));
            before.insert(step.number, needs.union(&through).copied().collect());
        }
        sorted
    }

    fn units(&self) -> Vec<Unit> {
        let open = self.open();
        let mut units: Vec<Unit> = vec![];
        for (number, needs) in &open {
            let of = |need: &u64| units.iter().position(|unit| unit.steps.contains(need)).expect("the steps are sorted");
            if let [only] = needs[..] {
                let waiting = open.iter().filter(|(_, needs)| needs.contains(&only)).count();
                let unit = of(&only);
                if waiting == 1 {
                    units[unit].steps.push(*number);
                    continue;
                }
            }
            let needs = needs.iter().map(of).collect();
            units.push(Unit { steps: vec![*number], needs, ..Unit::default() });
        }
        for at in (0..units.len()).rev() {
            let behind = units.iter().filter(|unit| unit.needs.contains(&at)).map(|unit| unit.weight).max().unwrap_or(0);
            units[at].weight = behind + units[at].steps.len();
        }
        units
    }

    pub fn result(&self) -> Value {
        let one = |step: &Step| json!({ "step": step.number, "name": step.name, "status": step.status, "reason": step.reason, "attempts": step.attempts });
        self.list.iter().map(one).collect()
    }
}

/// The unit to start next: first one to repair, then the one that the most others wait for.
fn next(units: &[Unit]) -> Option<usize> {
    let ready = |unit: &Unit| unit.state == State::Waiting && unit.needs.iter().all(|need| units[*need].state == State::Done);
    let ready = units.iter().enumerate().filter(|(_, unit)| ready(unit));
    ready.max_by_key(|(at, unit)| (unit.repair.is_some(), unit.weight, std::cmp::Reverse(*at))).map(|(at, _)| at)
}

/// For a subagent, the work so far is the starting commit.
fn committed(files: &Snapshot) -> Snapshot {
    Snapshot { head: files.commit.clone(), ..files.clone() }
}

fn title(step: &Step) -> String {
    format!("Step {}: {}", step.number, step.name)
}

fn list(numbers: &[u64]) -> String {
    let numbers: Vec<_> = numbers.iter().map(u64::to_string).collect();
    format!("step{} {}", if numbers.len() == 1 { "" } else { "s" }, numbers.join(", "))
}

/// Wait for a subagent, or stop it. Returns what it wrote to stderr.
async fn finish(Running { mut child, input, errors }: Running, mut stop: watch::Receiver<()>) -> String {
    tokio::select! {
        _ = child.wait() => {}
        _ = stop.changed() => {
            // It saves its work and ends when this closes.
            drop(input);
            if tokio::time::timeout(GRACE, child.wait()).await.is_err() {
                let _ = child.kill().await;
                errors.abort();
            }
        }
    }
    match errors.await {
        Ok(Ok(text)) => text,
        Ok(Err(error)) => error.to_string(),
        Err(error) => error.to_string(),
    }
}

impl Session {
    /// Do the steps of the plan, before the main agent's first turn.
    pub async fn run_steps(&mut self) -> Result<(), Stop> {
        let Some(steps) = &self.steps else { return Ok(()) };
        if steps.over {
            // After a resume, the main agent goes on with its steps.
            let own: Vec<u64> = steps.list.iter().filter(|step| step.status == "ready").map(|step| step.number).collect();
            return self.set_steps(&own, "working", Some(OWN.into()), json!({}));
        }
        let mut units = steps.units();
        if units.len() < 2 {
            // Nothing can run at the same time, so another agent would only have to read everything again.
            return self.hand_over(vec![]);
        }
        for unit in &units {
            let waits: Vec<_> = unit.needs.iter().flat_map(|need| units[*need].steps.last().copied()).collect();
            let (status, reason) =
                if waits.is_empty() { ("ready", None) } else { ("waiting", Some(format!("It waits for {}.", list(&waits)))) };
            self.set_steps(&unit.steps, status, reason, json!({ "waits_for": waits }))?;
        }
        let files = self.saved_files()?;
        let (folder, temporary) = self.places().map_err(broken)?;
        let mount = self.find_mount(&folder.join("step-copy"), &files.saved)?;
        let place = Place { files: &files, folder: &folder, mount };
        let mut merged = files.saved.clone();
        let mut left = vec![];
        let done = self.work_on(&mut units, &place, &mut merged, &mut left).await;
        let unsaved =
            |entry: std::io::Result<std::fs::DirEntry>| entry.is_ok_and(|entry| entry.file_name().to_string_lossy().ends_with(UNSAVED));
        if let Some(temporary) = temporary.filter(|dir| std::fs::read_dir(dir).is_ok_and(|mut entries| entries.any(unsaved))) {
            let _ = temporary.keep();
        }
        // Also when the run stops: what is merged is done.
        if let Err(problem) = self.workspace.apply(&files.saved, &merged) {
            for unit in units.iter().filter(|unit| unit.state == State::Done) {
                self.set_steps(&unit.steps, "ready", Some("Its work did not reach the checkout.".into()), json!({}))?;
            }
            let kept = format!("{}-steps", self.workspace.reference());
            self.workspace.git(&["update-ref", &kept, &merged.commit]).map_err(broken)?;
            return end("blocked", format!("The checkout changed while the steps ran ({problem}). Their merged work is in {kept}."));
        }
        self.log.event("steps_applied", json!({})).map_err(broken)?;
        done?;
        self.hand_over(left)
    }

    async fn work_on(&mut self, units: &mut [Unit], place: &Place<'_>, merged: &mut Snapshot, left: &mut Vec<String>) -> Result<(), Stop> {
        let (stop, stopped) = watch::channel(());
        let mut running = JoinSet::new();
        let mut attempts = HashMap::new();
        let result = self.schedule(units, place, merged, left, &mut running, &mut attempts, &stopped).await;
        // Only a run that stops early still has some.
        let _ = stop.send(());
        while let Some(ended) = running.join_next().await {
            let Some(attempt) = ended.ok().and_then(|(at, errors)| Some((attempts.remove(&at)?, errors))) else { continue };
            let (Attempt { part, .. }, errors) = attempt;
            let settled = self.settle_part(&part, errors);
            self.end_part(&part, &settled, "They were not merged.")?;
        }
        for unit in units.iter().filter(|unit| unit.state == State::Running) {
            self.set_steps(&unit.steps, "ready", Some("The run stopped before it was done.".into()), json!({}))?;
        }
        result
    }

    #[allow(clippy::too_many_arguments)]
    async fn schedule(
        &mut self,
        units: &mut [Unit],
        place: &Place<'_>,
        merged: &mut Snapshot,
        left: &mut Vec<String>,
        running: &mut JoinSet<(usize, String)>,
        attempts: &mut HashMap<usize, Attempt>,
        stopped: &watch::Receiver<()>,
    ) -> Result<(), Stop> {
        let slots = self.steps.as_ref().map_or(1, |steps| steps.parallel);
        let mut ended: Option<(usize, String)> = None;
        loop {
            // An ended one is merged and checked after this, so its slot is not empty meanwhile.
            while running.len() < slots {
                let Some(at) = next(units) else { break };
                self.check_limits()?;
                let (attempt, process) = self.start_unit(units, at, place, merged).await?;
                match process {
                    Ok(process) => {
                        let stopped = stopped.clone();
                        running.spawn(async move { (at, finish(process, stopped).await) });
                        attempts.insert(at, attempt);
                    }
                    Err(problem) => {
                        let settled = self.settle_part(&attempt.part, problem.clone());
                        self.end_part(&attempt.part, &settled, "It did not start.")?;
                        units[at].failures += 1;
                        self.again(units, at, format!("The subagent could not start: {problem}"), (attempt.start, attempt.from), left)?;
                    }
                }
            }
            if let Some((at, errors)) = ended.take() {
                let attempt = attempts.remove(&at).expect("the attempt that ended");
                self.merge_unit(units, at, attempt, errors, place, merged, left).await?;
                continue;
            }
            match self.attend(running.join_next()).await? {
                Some(one) => ended = Some(one.map_err(|error| broken(error.to_string()))?),
                None => return Ok(()),
            }
        }
    }

    async fn start_unit(
        &mut self,
        units: &mut [Unit],
        at: usize,
        place: &Place<'_>,
        merged: &Snapshot,
    ) -> Result<(Attempt, Result<Running, String>), Stop> {
        // An equal share for each one that is not done, and one for the main agent to finish with.
        let reserved: f64 = units.iter().filter(|unit| unit.state == State::Running).map(|unit| unit.budget).sum();
        let waiting = units.iter().filter(|unit| unit.state == State::Waiting).count();
        let unit = &mut units[at];
        unit.budget = (self.limits.budget_usd - self.cost - reserved) / (waiting + 1) as f64;
        unit.state = State::Running;
        unit.attempts += 1;
        let (problem, start, from) = match unit.repair.take() {
            Some((problem, (start, from))) => (Some(problem), start, from),
            None => (None, merged.clone(), merged.clone()),
        };
        let steps = self.steps.as_ref().expect("the steps of this run");
        let names: Vec<_> = unit.steps.iter().map(|number| title(steps.get(*number))).collect();
        let mut task = self.step_task(&unit.steps, problem.as_deref());
        let after = if problem.is_none() { self.earlier_part(&unit.steps) } else { None };
        if let Some((_, files)) = &after {
            task = format!("[next step] Your last part is done and merged. {} Now do this.\n\n{task}", self.news(files, &start));
        }
        let part = self.new_part(place.folder, names.join(", "));
        let files = if place.mount.is_some() { "layer" } else { "copy" };
        self.log
            .event(
                "subagent_start",
                json!({ "number": part.number, "title": part.title, "run_dir": part.run_dir, "files": files, "budget_usd": unit.budget }),
            )
            .map_err(broken)?;
        let status = if problem.is_some() { "repairing" } else { "working" };
        self.set_steps(&unit.steps, status, problem, json!({ "attempt": unit.attempts, "subagent": part.number }))?;
        let process = match self.prepare_at(&part.copy, &place.files.saved, &committed(&start), place.mount).await? {
            Ok(()) => {
                let model = self.agent.model.clone();
                let order = Order {
                    task,
                    model: &model,
                    budget: unit.budget,
                    time: self.time_left(),
                    probes: None,
                    after: after.map(|(dir, _)| dir),
                };
                self.start_part(&part, place.mount, order).await
            }
            Err(problem) => Err(problem),
        };
        Ok((Attempt { part, start, from }, process))
    }

    /// Make a layer or copy with the files of `target`. The checkout has the files of `base`. What
    /// `target` has beyond its `head` is an uncommitted change there.
    pub async fn prepare_at(
        &mut self,
        path: &Path,
        base: &Snapshot,
        target: &Snapshot,
        mount: Option<Mount>,
    ) -> Result<Result<(), String>, Stop> {
        if mount.is_none() {
            return self.prepare_to_run(path, target, None).await;
        }
        if let Err(problem) = self.prepare_to_run(path, &committed(base), mount).await? {
            return Ok(Err(problem));
        }
        // Inside the layer, Git changes only the files that differ.
        let switch = "git -c core.hooksPath=/dev/null checkout -q --detach \"$1\" && git reset -q --mixed \"$2\"";
        let switch = ["-c", switch, "bash", &target.commit, &target.head];
        let command = match self.command_at(path, mount, switch.map(Into::into).into()) {
            Ok(command) => command,
            Err(problem) => return Ok(Err(problem)),
        };
        let run = self.attend(tools::capture(command, SWITCH_SECONDS)).await?;
        Ok(if run.exit_code == Some(0) { Ok(()) } else { Err(format!("The merged work could not be shown: {}", run.text.trim())) })
    }

    /// The subagent that did a step which these need, with its last files. It knows the code already.
    /// Of several, the one that has seen the most.
    fn earlier_part(&self, numbers: &[u64]) -> Option<(PathBuf, Snapshot)> {
        let steps = self.steps.as_ref()?;
        let needed = numbers.iter().flat_map(|number| &steps.get(*number).requires).map(|number| steps.get(*number));
        // On resume, steps grouped together can still name their own interrupted subagent.
        let finished = needed.filter(|step| step.status == "done");
        let dirs = finished.filter_map(|step| step.subagent).map(|number| self.run_dir.join(format!("subagents/{number}")));
        let dir = dirs.max_by_key(|dir| std::fs::metadata(dir.join("events.jsonl")).map_or(0, |log| log.len()))?;
        let saved = Saved::read(&complete_events(&std::fs::read(dir.join("events.jsonl")).ok()?)).ok()?;
        saved.snapshot.map(|(files, ..)| (dir, files))
    }

    /// What changed since a subagent last saw the files.
    fn news(&self, seen: &Snapshot, now: &Snapshot) -> String {
        match self.workspace.git(&["-c", "core.quotePath=false", "diff-tree", "-r", "--name-only", &seen.tree, &now.tree]) {
            Ok(files) if files.is_empty() => "The files are as you left them.".into(),
            Ok(files) => format!("Others changed these files since you last saw them:\n\n{files}\n\nThe rest is as you left it."),
            Err(_) => "Others may have changed files since you last saw them.".into(),
        }
    }

    fn step_task(&self, numbers: &[u64], problem: Option<&str>) -> String {
        let steps = self.steps.as_ref().expect("the steps of this run");
        let mut text = String::from("Do this part of a larger task.");
        for step in numbers.iter().map(|number| steps.get(*number)) {
            text += &format!("\n\n# {}\n\n{}", title(step), step.text);
        }
        let commands = self.checks.as_ref().map(|checks| checks.commands_of(numbers)).unwrap_or_default();
        if !commands.is_empty() {
            text +=
                &format!("\n\n# Checks\n\nWhen you finish, the harness runs these commands itself. Each must exit with 0.\n\n{commands}");
        }
        if let Some(problem) = problem {
            text += &format!("\n\n# Repair\n\nAnother subagent worked on this, and its changes are in the last commits. {problem}");
        }
        let needed: BTreeSet<u64> = numbers.iter().flat_map(|number| steps.get(*number).requires.clone()).collect();
        for step in needed.iter().map(|number| steps.get(*number)).filter(|step| !step.report.is_empty()) {
            text += &format!("\n\n# Already done: {}\n\n{}", title(step), step.report);
        }
        let others: Vec<_> =
            steps.list.iter().filter(|step| !numbers.contains(&step.number)).map(|step| format!("- {}", title(step))).collect();
        text += &format!(
            "\n\n# The other steps\n\nOthers do these, some of them now. Change only what your part needs.\n\n{}\n\n# The complete task\n\nThis is here so that your part fits.\n\n{}",
            others.join("\n"),
            self.requirements()
        );
        text
    }

    #[allow(clippy::too_many_arguments)]
    async fn merge_unit(
        &mut self,
        units: &mut [Unit],
        at: usize,
        Attempt { part, start, from }: Attempt,
        errors: String,
        place: &Place<'_>,
        merged: &mut Snapshot,
        left: &mut Vec<String>,
    ) -> Result<(), Stop> {
        let numbers = units[at].steps.clone();
        let settled = self.settle_part(&part, errors);
        let report = settled["report"].as_str().unwrap_or("").to_string();
        // Files that were not saved are lost, so the next attempt starts where this one did.
        let saved = if settled["resumable"] == false {
            Err("The final files could not be saved.".to_string())
        } else {
            self.workspace.collect(&from, &part.copy, &settled, part.number)
        };
        self.end_part(&part, &settled, saved.as_ref().err().map_or("They are merged next.", String::as_str))?;
        if settled["outcome"] == "provider-unavailable" {
            // The next attempt and the main agent would end the same way. A resumed run tries again.
            return end("provider-unavailable", settled["reason"].as_str().unwrap_or("The provider did not answer."));
        }
        // A repair can also take everything back, and then its last files are the ones it was merged with.
        let last = settled["snapshot"].as_str().filter(|_| saved.is_ok());
        let commit = last.unwrap_or(&start.commit).to_string();
        self.set_steps(&numbers, "merging", None, json!({}))?;
        let (both, conflicts) = match self.workspace.merge(&from, merged, &commit) {
            Ok(both) => both,
            Err(problem) => {
                let problem = format!(
                    "Git could not merge its changes with the other steps ({problem}), so they are not in your files. See them with `git diff {} {commit}`, and add what is missing.",
                    from.commit
                );
                return self.again(units, at, problem, (merged.clone(), merged.clone()), left);
            }
        };
        let conflict = !conflicts.is_empty() && settled["outcome"] == "finished";
        let problem = if settled["outcome"] != "finished" || saved.is_err() {
            let reason = saved.err().or_else(|| settled["reason"].as_str().map(String::from)).unwrap_or_default();
            Some(format!(
                "It stopped before the work was done ({}): {reason}\n\nIts last report:\n\n{report}",
                settled["outcome"].as_str().unwrap_or("error")
            ))
        } else if !conflicts.is_empty() {
            let mut text = format!(
                "Its changes to these files conflict with another step and are not in your files. See them with `git diff {} {commit}`, and add what is missing without removing the work of the other step.",
                from.commit
            );
            for file in conflicts {
                text += &format!("\n\n{}\n\n{}", file.path, file.text);
            }
            Some(text)
        } else {
            self.set_steps(&numbers, "checking", None, json!({}))?;
            self.checks_of_steps(&numbers, place.files, &both).await?
        };
        if let Some(problem) = problem {
            units[at].failures += !conflict as u64;
            return self.again(units, at, problem, (both, merged.clone()), left);
        }
        let reference = self.workspace.reference();
        let kept = self.workspace.git(&["update-ref", &reference, &both.commit]).and_then(|_| self.store(both.clone(), false));
        if let Err(problem) = kept {
            // A resumed run would believe that it has this work.
            return end("blocked", format!("The merged work of {} could not be saved. {problem}", list(&numbers)));
        }
        *merged = both;
        units[at].state = State::Done;
        self.set_steps(&numbers, "done", None, json!({ "report": report, "commit": merged.commit }))
    }

    /// Try a unit again, or give up on it and on all that need it.
    fn again(
        &mut self,
        units: &mut [Unit],
        at: usize,
        problem: String,
        (start, from): (Snapshot, Snapshot),
        left: &mut Vec<String>,
    ) -> Result<(), Stop> {
        let numbers = units[at].steps.clone();
        if units[at].failures < MAX_FAILURES {
            self.set_steps(&numbers, "ready", Some(problem.clone()), json!({}))?;
            units[at].state = State::Waiting;
            units[at].repair = Some((problem, (start, from)));
            return Ok(());
        }
        units[at].state = State::Failed;
        left.push(format!(
            "After {} attempts, {} is still not done, and its changes are not in your checkout. See them with `git diff {} {}`. {problem}",
            units[at].attempts,
            list(&numbers),
            from.commit,
            start.commit
        ));
        self.set_steps(&numbers, "failed", Some(problem), json!({}))?;
        while let Some(at) =
            units.iter().position(|unit| unit.state == State::Waiting && unit.needs.iter().any(|need| units[*need].state == State::Failed))
        {
            units[at].state = State::Failed;
            self.set_steps(&units[at].steps, "skipped", Some(format!("It needs {}, which failed.", list(&numbers))), json!({}))?;
        }
        Ok(())
    }

    fn end_part(&mut self, part: &Part, settled: &Value, changes: &str) -> Result<(), Stop> {
        let mut changes = changes.to_string();
        if settled["resumable"] == false {
            // They are in no commit, so keep the files themselves.
            let kept = part.copy.with_file_name(format!("{}{UNSAVED}", part.number));
            if std::fs::rename(&part.copy, &kept).is_ok() {
                changes = format!("Its changes were not merged. Recover the files in {}.", kept.display());
            }
        }
        let event = json!({
            "number": part.number, "outcome": settled["outcome"], "reason": settled["reason"],
            "turns": settled["turns"], "cost_usd": settled["cost_usd"], "changes": changes,
        });
        self.log.event("subagent_end", event).map_err(broken)?;
        if let Err(problem) = self.workspace.remove_layer(&part.copy) {
            self.log.event("warning", json!({ "message": problem })).map_err(broken)?;
        }
        Ok(())
    }

    /// The main agent gets the merged work, and does what is left.
    fn hand_over(&mut self, left: Vec<String>) -> Result<(), Stop> {
        let steps = self.steps.as_ref().expect("the steps of this run");
        let (done, open): (Vec<_>, Vec<_>) = steps.list.iter().partition(|step| step.status == "done");
        let mut text = String::from("[steps]");
        if !done.is_empty() {
            text += " Subagents did these steps, and their work is merged in your checkout.";
            for step in done {
                text += &format!("\n\n## {}\n\n{}\n\n### Report of the subagent\n\n{}", title(step), step.text, step.report);
            }
            text +=
                "\n\nNobody has checked the result as a whole. Compare it with the task and with these steps, and repair what is wrong.";
        }
        let order: Vec<u64> = steps.open().into_iter().map(|(number, _)| number).collect();
        if !open.is_empty() {
            text += if left.is_empty() {
                " Do these steps of the plan yourself, in this order."
            } else {
                " Do these steps yourself, in this order. They are not done yet."
            };
            for step in order.iter().map(|number| steps.get(*number)) {
                text += &format!("\n\n## {}\n\n{}", title(step), step.text);
            }
        }
        for problem in left {
            text += &format!("\n\n{problem}");
        }
        self.set_steps(&order, "working", Some(OWN.into()), json!({}))?;
        self.say(&text)?;
        self.log.event("steps_end", json!({})).map_err(broken)?;
        self.steps.as_mut().expect("the steps of this run").over = true;
        Ok(())
    }

    /// Steps that the main agent had are done when the run is finished.
    pub fn end_steps(&mut self, outcome: &str) {
        let Some(steps) = &self.steps else { return };
        let own: Vec<u64> = steps.list.iter().filter(|step| step.status == "working").map(|step| step.number).collect();
        let _ = match outcome {
            "finished" => self.set_steps(&own, "done", None, json!({})),
            _ => self.set_steps(&own, "ready", Some(format!("The run ended as {outcome}.")), json!({})),
        };
        self.write_status(Some(outcome));
    }

    fn set_steps(&mut self, numbers: &[u64], status: &str, reason: Option<String>, more: Value) -> Result<(), Stop> {
        if numbers.is_empty() {
            return Ok(());
        }
        let steps = self.steps.as_mut().expect("the steps of this run");
        for step in steps.list.iter_mut().filter(|step| numbers.contains(&step.number)) {
            step.status = status.into();
            step.reason = reason.clone();
            step.attempts = more["attempt"].as_u64().unwrap_or(step.attempts);
            step.subagent = more["subagent"].as_u64().or(step.subagent);
            step.report = more["report"].as_str().map_or_else(|| step.report.clone(), String::from);
            let mut event = json!({
                "step": step.number, "name": step.name, "status": status, "reason": reason, "attempt": step.attempts, "subagent": step.subagent,
            });
            for name in ["waits_for", "commit", "report"] {
                if !more[name].is_null() {
                    event[name] = more[name].clone();
                }
            }
            self.log.event("step", event).map_err(broken)?;
        }
        self.write_status(None);
        Ok(())
    }

    /// Write `status.json` if the last one is old, so that a reader can tell a slow run from a dead one.
    pub fn beat(&mut self) {
        if self.steps.as_ref().is_some_and(|steps| steps.written.is_none_or(|written| written.elapsed() >= BEAT)) {
            self.write_status(None);
        }
    }

    fn write_status(&mut self, outcome: Option<&str>) {
        let Some(steps) = &mut self.steps else { return };
        steps.written = Some(Instant::now());
        // A log changes with every reply and tool call.
        let changed = |path: std::path::PathBuf| {
            let time = std::fs::metadata(path).and_then(|log| log.modified()).ok()?;
            Some(time.duration_since(std::time::UNIX_EPOCH).ok()?.as_millis() as u64)
        };
        let one = |step: &Step| {
            let log = match step.subagent {
                Some(number) if !steps.over => self.run_dir.join(format!("subagents/{number}/events.jsonl")),
                _ => self.run_dir.join("events.jsonl"),
            };
            let active = ["working", "repairing"].contains(&step.status.as_str());
            json!({
                "step": step.number, "name": step.name, "status": step.status, "reason": step.reason, "attempt": step.attempts,
                "requires": step.requires, "last_activity": active.then(|| changed(log)).flatten(),
            })
        };
        // Delegates and witnesses contribute to cost without occupying step slots.
        let busy: BTreeSet<_> = steps
            .list
            .iter()
            .filter(|step| !steps.over && ["working", "repairing"].contains(&step.status.as_str()))
            .filter_map(|step| step.subagent)
            .collect();
        let running: f64 = steps.unsettled.iter().map(|number| logged_cost(&self.run_dir, *number)).sum();
        let status = json!({
            "run_id": self.run_id, "time": now_ms(), "outcome": outcome, "total_cost_usd": self.earlier_cost + self.cost + running,
            "slots": { "total": steps.parallel, "free": steps.parallel.saturating_sub(busy.len()) },
            "steps": steps.list.iter().map(one).collect::<Vec<_>>(),
        });
        // A reader must never see half a file. Without it, the run and its log are still complete.
        let (path, new) = (self.run_dir.join("status.json"), self.run_dir.join("status.json.new"));
        let _ = std::fs::write(&new, format!("{status:#}\n")).and_then(|()| std::fs::rename(&new, &path));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steps_in_a_row_are_one_unit_and_the_longest_row_starts_first() {
        let step = |number: u64, requires: &[u64]| json!({ "step": number, "name": "x", "text": "", "requires": requires });
        // 2 and 5 can run beside each other. 6 needs 1 only through 5.
        let plan = [step(1, &[]), step(2, &[1]), step(3, &[2, 5, 6]), step(5, &[1]), step(6, &[1, 5]), step(7, &[])];
        let units = |done: &[u64]| {
            let done = done.iter().map(|number| (*number, json!({ "status": "done" }))).collect();
            let mut units = Steps::new(&plan, &done, 4, false).unwrap().units();
            let mut order = vec![];
            while let Some(at) = next(&units) {
                units[at].state = State::Done;
                order.push(units[at].steps.clone());
            }
            order
        };
        assert_eq!(units(&[]), [vec![1], vec![5, 6], vec![2], vec![3], vec![7]]);
        assert_eq!(units(&[1, 2, 7]), [[5, 6, 3]]);
    }
}

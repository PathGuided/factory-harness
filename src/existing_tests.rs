//! Existing tests around the change. The agent and its reviewer run the tests that they think of. The
//! harness runs the ones that name a changed file, and compares them with the starting commit.
use crate::checks::{describe, Checks, Files};
use crate::session::{end, Session, Stop};
use crate::tools::BashRun;
use crate::workspace::Snapshot;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use tokio::task::JoinSet;

/// How long one test file may take. One that needs longer does so on the starting commit too, and is left out.
const FILE_SECONDS: u64 = 60;
/// How many files run at the same time.
const AT_ONCE: usize = 4;
/// No other file starts after this time. The ones that failed until then still run again.
const TOTAL: Duration = Duration::from_secs(600);
/// The agent gets this many broken files at once.
const MAX_BROKEN: usize = 5;
const CHANGED: &str = "[existing tests] Files in the checkout changed while the harness ran the existing tests, so the results do not count. Stop the program that changes them, then finish again.";

pub struct ExistingTests {
    /// Runs the test file that is added to it.
    command: String,
    /// The files that the lists below are about. Empty while nothing is known.
    tree: String,
    passed: Vec<String>,
    /// Failed or did not end in time on the starting commit too, so they say nothing about the change.
    failed_before: Vec<String>,
    broken: Vec<String>,
    not_run: Vec<String>,
    /// Existed on the starting commit, and the change deleted them.
    deleted: Vec<String>,
    /// Where they run, and their results on the starting commit.
    checks: Checks,
}

impl ExistingTests {
    pub fn new(command: String) -> Self {
        let checks = Checks::new(vec![], Default::default());
        Self {
            command,
            tree: String::new(),
            passed: vec![],
            failed_before: vec![],
            broken: vec![],
            not_run: vec![],
            deleted: vec![],
            checks,
        }
    }

    fn check(&self, file: &str) -> Value {
        json!({ "id": file, "command": format!("{} '{}'", self.command, file.replace('\'', r"'\''")), "timeout": FILE_SECONDS })
    }

    pub fn none_broken(&self, tree: Option<&str>) -> bool {
        tree == Some(&self.tree) && self.broken.is_empty()
    }

    pub fn result(&self) -> Value {
        json!({ "command": self.command, "passed": self.passed, "broken": self.broken, "failed_before": self.failed_before, "not_run": self.not_run, "deleted": self.deleted })
    }
}

impl Session {
    /// Run the existing tests around the change. Returns what the agent must repair.
    pub async fn existing_tests(&mut self) -> Result<Option<String>, Stop> {
        let Some(mut tests) = self.existing_tests.take() else { return Ok(None) };
        let problem = self.run_existing_tests(&mut tests).await;
        self.existing_tests = Some(tests);
        problem
    }

    async fn run_existing_tests(&mut self, tests: &mut ExistingTests) -> Result<Option<String>, Stop> {
        let files = self.saved_files()?;
        if tests.none_broken(Some(&files.saved.tree)) {
            return Ok(None);
        }
        let commit = self.start_commit.clone();
        // `attend` needs the whole session, so the search has a workspace of its own.
        let workspace = self.workspace.clone();
        let search = async {
            let tree = workspace.git(&["rev-parse", &format!("{commit}^{{tree}}")])?;
            Ok::<_, String>((tree, workspace.tests_around(&commit, &files.saved.tree).await?))
        };
        let (tree, (mut open, deleted)) = match self.attend(search).await? {
            Ok(found) => found,
            Err(problem) => return end("blocked", format!("The existing tests could not be found. {problem}")),
        };
        let start = Snapshot { head: commit.clone(), tree, commit };
        open.retain(|file| !tests.failed_before.contains(file));
        // The ones to repair come first.
        open.sort_by_key(|file| !tests.broken.contains(file));
        // Until all of this is done, the lists are about no files. An instruction can interrupt it.
        tests.tree.clear();
        (tests.passed, tests.broken, tests.not_run, tests.deleted) = (vec![], vec![], vec![], deleted);

        let checks: Vec<_> = open.iter().map(|file| tests.check(file)).collect();
        let results = self.run_at_once(&mut tests.checks, &checks, &files, None).await?;
        let mut suspects = vec![];
        for (file, result) in open.into_iter().zip(results) {
            match result.as_ref().and_then(|result| result["status"].as_str()) {
                None => tests.not_run.push(file),
                Some("files-changed") => return Ok(Some(CHANGED.into())),
                Some("passed") => tests.passed.push(file),
                Some(_) => suspects.push(file),
            }
        }
        let new: Vec<_> = suspects.iter().filter(|file| !tests.checks.results.contains_key(*file)).map(|file| tests.check(file)).collect();
        let results = self.run_at_once(&mut tests.checks, &new, &files, Some(&start)).await?;
        for (check, before) in new.iter().zip(results.into_iter().flatten()) {
            let before = match before["status"].as_str() {
                // Another one that ran at the same time can be the reason, such as with the same port.
                Some("failed") => self.run_check(&mut tests.checks, check, &files, Some(&start), "existing-before").await?,
                _ => before,
            };
            let file = check["id"].as_str().unwrap_or("").to_string();
            match before["status"].as_str() {
                Some("files-changed") => return Ok(Some(CHANGED.into())),
                Some("passed") => tests.checks.results.entry(file).or_default().before = Some(before),
                _ => tests.failed_before.push(file),
            }
        }
        let mut failing = vec![];
        for file in suspects.into_iter().filter(|file| !tests.failed_before.contains(file)) {
            if failing.len() == MAX_BROKEN {
                tests.not_run.push(file);
                continue;
            }
            // Alone, because some tests fail now and then or while others run, whatever the change is.
            let check = tests.check(&file);
            let now = self.run_check(&mut tests.checks, &check, &files, None, "existing").await?;
            match now["status"].as_str() {
                Some("files-changed") => return Ok(Some(CHANGED.into())),
                Some("passed") => tests.passed.push(file),
                _ => {
                    failing.push(describe(&check, &now, &tests.checks));
                    tests.broken.push(file);
                }
            }
        }
        tests.tree = files.saved.tree.clone();
        let text = "[existing tests] The harness ran the existing tests that name a file you changed. These passed on the starting commit and fail now:";
        let advice = "Repair the work, then finish again. Change a test only if the task requires the new behavior.";
        Ok((!failing.is_empty()).then(|| format!("{text}\n\n{}\n\n{advice}", failing.join("\n\n"))))
    }

    /// Run these checks, some at the same time. One without a result did not start in time.
    async fn run_at_once(
        &mut self,
        place: &mut Checks,
        checks: &[Value],
        files: &Files,
        at: Option<&Snapshot>,
    ) -> Result<Vec<Option<Value>>, Stop> {
        let mut running = JoinSet::new();
        let mut copies = vec![];
        let results = self.run_all(place, checks, files, at, &mut running, &mut copies).await;
        if results.is_err() {
            // Ends the programs, which could otherwise outlive the harness.
            running.shutdown().await;
            for copy in copies {
                self.clear(&copy)?;
            }
        }
        results
    }

    async fn run_all(
        &mut self,
        place: &mut Checks,
        checks: &[Value],
        files: &Files,
        at: Option<&Snapshot>,
        running: &mut JoinSet<(usize, (BashRun, f64))>,
        copies: &mut Vec<PathBuf>,
    ) -> Result<Vec<Option<Value>>, Stop> {
        let when = if at.is_some() { "existing-before" } else { "existing" };
        let started = Instant::now();
        let mut results = vec![None; checks.len()];
        loop {
            // The ones that failed must all run on the starting commit, or nothing is known about them.
            while copies.len() < checks.len() && running.len() < AT_ONCE && (at.is_some() || started.elapsed() < TOTAL) {
                let number = copies.len();
                let (copy, check) = self.start_check(place, &checks[number], files, at).await?;
                copies.push(copy);
                running.spawn(async move { (number, check.await) });
            }
            let Some(ended) = self.attend(running.join_next()).await? else { return Ok(results) };
            let (number, ran) = ended.expect("a check that does not panic");
            results[number] = Some(self.end_check(place, &checks[number], files, at, when, &copies[number], ran)?);
        }
    }
}

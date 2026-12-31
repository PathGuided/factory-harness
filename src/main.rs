//! factory-harness: a coding agent for unattended work, with Modulator built in.
mod checks;
mod control;
mod engine;
mod existing_tests;
mod layer;
mod log;
mod openrouter;
mod process;
mod saved;
mod search;
mod second_look;
mod session;
mod steps;
mod subagents;
mod tools;
mod witness;
mod workspace;

use clap::{Args, Parser, Subcommand};
use engine::Engine;
use log::{now_ms, Log};
use openrouter::{Client, Model, Offer};
use process::Identity;
use saved::{check_answer, span, Saved};
use second_look::SecondLook;
use serde_json::{json, Value};
use session::{interrupted_results, system_prompt, Agent, Limits, Session};
use sha2::{Digest, Sha256};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::signal::unix::{signal, Signal, SignalKind};
use workspace::Workspace;

#[derive(Parser)]
#[command(version, about = "Run a coding agent on a spec, unattended, with Modulator's rules")]
struct Cli {
    #[command(subcommand)]
    command: Task,
}

#[derive(Subcommand)]
enum Task {
    /// Start a run in the current Git checkout
    Run {
        /// A file with the task
        spec: PathBuf,
        /// OpenRouter model ID, or a Pi model reference
        #[arg(long)]
        model: String,
        /// OpenRouter provider slug that must serve the model. Repeat to allow several
        #[arg(long)]
        provider: Vec<String>,
        /// Reasoning effort of all models, such as low, medium or high
        #[arg(long)]
        reasoning: Option<String>,
        /// Another model for the review of the finished work. The default is the same model
        #[arg(long)]
        review_model: Option<String>,
        /// OpenRouter provider slug that must serve the review model. Repeat to allow several
        #[arg(long, requires = "review_model")]
        review_provider: Vec<String>,
        /// Another model that tries to prove that the finished work breaks the spec. It takes the
        /// place of the review, unless you give --review-model too
        #[arg(long)]
        witness: Option<String>,
        /// OpenRouter provider slug that must serve the witness. Repeat to allow several
        #[arg(long, requires = "witness")]
        witness_provider: Vec<String>,
        /// Another model that names parts of the spec to check again after the review. Off by default
        #[arg(long)]
        second_look: Option<String>,
        /// OpenRouter provider slug that must serve the second look. Repeat to allow several
        #[arg(long, requires = "second_look")]
        second_look_provider: Vec<String>,
        /// A verification plan. The harness runs its checks itself, and they must pass
        #[arg(long)]
        checks: Option<PathBuf>,
        /// Runs one test file, such as "node --test". The harness runs the existing tests that name a
        /// changed file with it, and none may fail that passed before. Off by default
        #[arg(long)]
        test_command: Option<String>,
        /// The steps of a prepared plan. Subagents do independent ones at the same time
        #[arg(long)]
        steps: Option<PathBuf>,
        /// Modulator stack pack to turn on. Repeat for several
        #[arg(long)]
        stack: Vec<String>,
        /// Folder for the event log and saved files. It must be new or empty
        #[arg(long)]
        run_dir: Option<PathBuf>,
        #[command(flatten)]
        options: Box<Options>,
    },
    /// Continue a saved run, in the same checkout or in a fresh clone
    Resume {
        /// The run folder
        run_dir: PathBuf,
        /// A JSON file with the answer to the open decision request
        #[arg(long)]
        answer: Option<PathBuf>,
        /// An instruction to add to the task
        #[arg(long)]
        message: Option<String>,
        #[command(flatten)]
        options: Options,
    },
    /// Internal: run one file tool as the shell user
    #[command(hide = true)]
    FileTool,
    /// Internal: find a copy's editable Python packages as the shell user
    #[command(hide = true)]
    EditablePaths { copy: PathBuf },
    /// Internal: run this program with a private layer over the checkout
    #[command(hide = true)]
    InLayer {
        checkout: PathBuf,
        git_objects: PathBuf,
        upper: PathBuf,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<std::ffi::OsString>,
    },
    /// Internal: run bash as the shell user, in the process group of this program
    #[command(hide = true)]
    InShell {
        #[arg(long)]
        shell_user: Option<String>,
        #[arg(long)]
        sandbox_profile: Option<PathBuf>,
        #[arg(long)]
        sandbox_bwrap: Option<PathBuf>,
        #[arg(long)]
        allow_env: Vec<String>,
        #[arg(last = true)]
        args: Vec<std::ffi::OsString>,
    },
    /// Internal: check that a layer shows a clean checkout with its own Git data
    #[command(hide = true)]
    CheckLayer {
        commit: String,
        #[arg(long)]
        shell_user: Option<String>,
        #[arg(long)]
        sandbox_profile: Option<PathBuf>,
        #[arg(long)]
        sandbox_bwrap: Option<PathBuf>,
        #[arg(long)]
        allow_env: Vec<String>,
    },
}

#[derive(Args)]
struct Options {
    /// Stop after spending this many US dollars
    #[arg(long, default_value_t = 5.0)]
    budget: f64,
    /// Minutes to wait for a decision before saving the run and exiting (waits indefinitely if omitted)
    #[arg(long)]
    decision_wait: Option<f64>,
    /// Let the agent give parts of the work to this many subagents at once
    #[arg(long)]
    subagents: Option<usize>,
    /// How many steps of --steps can run at once [default: 4]
    #[arg(long, value_parser = clap::value_parser!(u8).range(1..))]
    parallel: Option<u8>,
    /// Internal: this run does a part of the work in that checkout
    #[arg(long, hide = true)]
    part_of: Option<PathBuf>,
    /// Internal: this run is a witness, and saves its probes in that folder
    #[arg(long, hide = true, requires = "part_of")]
    probes: Option<PathBuf>,
    /// Internal: continue the conversation of the finished part in that run folder
    #[arg(long, hide = true, requires = "part_of")]
    after: Option<PathBuf>,
    /// Run commands and file tools as <uid>:<gid>. Needs root
    #[arg(long)]
    shell_user: Option<String>,
    /// Wrap commands and file tools in a macOS Seatbelt (.sb) sandbox profile
    #[arg(long)]
    sandbox_profile: Option<PathBuf>,
    /// Wrap commands and file tools in a Linux bubblewrap JSON sandbox specification
    #[arg(long)]
    sandbox_bwrap: Option<PathBuf>,
    /// Explicitly allow a secret-named environment variable (e.g. a scoped workspace test token) into tool commands. Repeat for several
    #[arg(long, value_name = "NAME")]
    allow_env: Vec<String>,
    /// Keep running when stdin closes or SIGHUP arrives, and read commands from <run-dir>/control.jsonl
    #[arg(long)]
    detached: bool,
    /// Use the launcher's read-only local search service (disabled with --shell-user)
    #[arg(long)]
    local_search: bool,
}

pub struct Signals {
    term: Signal,
    int: Signal,
    hup: Option<Signal>,
}

impl Signals {
    fn new(ignore_hup: bool) -> Result<Self, String> {
        let on = |kind| signal(kind).map_err(|error| error.to_string());
        if ignore_hup {
            unsafe {
                libc::signal(libc::SIGHUP, libc::SIG_IGN);
            }
        }
        Ok(Self {
            term: on(SignalKind::terminate())?,
            int: on(SignalKind::interrupt())?,
            hup: (!ignore_hup).then(|| on(SignalKind::hangup())).transpose()?,
        })
    }

    pub async fn next(&mut self) -> &'static str {
        let hup = async {
            match &mut self.hup {
                Some(hup) => {
                    hup.recv().await;
                }
                None => std::future::pending::<()>().await,
            }
        };
        tokio::select! {
            _ = self.term.recv() => "SIGTERM",
            _ = self.int.recv() => "SIGINT",
            _ = hup => "SIGHUP",
        }
    }
}

/// A line for a person. Stderr can be closed, which must not stop a run.
pub fn note(text: &str) {
    let _ = writeln!(std::io::stderr(), "factory-harness: {text}");
}

// The UI installs its reader privately for the launching user. Never relax
// those permissions or run the reader as root on behalf of a separate user.
fn local_search_allowed(task: &Task) -> bool {
    let options = match task {
        Task::Run { options, .. } => options.as_ref(),
        Task::Resume { options, .. } => options,
        _ => return false,
    };
    options.local_search && options.part_of.is_none() && options.shell_user.is_none()
}

fn main() {
    let task = Cli::parse().command;
    if let Task::FileTool = task {
        std::process::exit(tools::file_tool_main());
    }
    if let Task::EditablePaths { copy } = &task {
        let paths = workspace::editable_copy_paths(copy);
        std::process::exit(serde_json::to_writer(std::io::stdout(), &paths).is_err() as i32);
    }
    if let Task::InLayer { checkout, git_objects, upper, args } = &task {
        note(&layer::enter(checkout, git_objects, upper, args));
        std::process::exit(1);
    }
    if let Task::InShell { shell_user, sandbox_profile, sandbox_bwrap, allow_env, args } = &task {
        note(&match build_identity(shell_user.as_deref(), sandbox_profile.as_deref(), sandbox_bwrap.as_deref(), allow_env) {
            Ok(identity) => {
                let mut bash = identity.command_in_group("bash");
                std::os::unix::process::CommandExt::exec(bash.args(args)).to_string()
            }
            Err(problem) => problem,
        });
        std::process::exit(126);
    }
    if let Task::CheckLayer { commit, shell_user, sandbox_profile, sandbox_bwrap, allow_env } = &task {
        let problem = build_identity(shell_user.as_deref(), sandbox_profile.as_deref(), sandbox_bwrap.as_deref(), allow_env)
            .and_then(|identity| check_layer(commit, identity))
            .err();
        problem.iter().for_each(|problem| note(problem));
        std::process::exit(problem.is_some() as i32);
    }
    if matches!(&task, Task::Run { options, .. } if options.part_of.is_some()) {
        // Neither the key nor the proxy URL belongs in a layer launcher's environment.
        let mut connection = String::new();
        let _ = std::io::stdin().read_line(&mut connection);
        let Ok([key, url]) = serde_json::from_str::<[String; 2]>(&connection) else {
            note("Missing inference settings from the parent run.");
            std::process::exit(1);
        };
        std::env::set_var("OPENROUTER_API_KEY", key);
        std::env::set_var("FACTORY_OPENROUTER_URL", url);
    }
    if matches!(&task, Task::Run { options, .. } if options.detached && options.part_of.is_none())
        || matches!(&task, Task::Resume { options, .. } if options.detached)
    {
        unsafe {
            libc::signal(libc::SIGHUP, libc::SIG_IGN);
        }
    }
    // Keeps other processes of the same user from reading the API key out of /proc.
    #[cfg(target_os = "linux")]
    unsafe {
        libc::prctl(libc::PR_SET_DUMPABLE, 0)
    };
    search::init(local_search_allowed(&task));
    process::serve_as_init();
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("an async runtime");
    let result = runtime.block_on(async {
        match task {
            Task::Run {
                spec,
                model,
                provider,
                reasoning,
                review_model,
                review_provider,
                witness,
                witness_provider,
                second_look,
                second_look_provider,
                checks,
                test_command,
                steps,
                stack,
                run_dir,
                options,
            } => {
                let pi = pi_dir();
                let resolve = |id: &str, pins| openrouter::resolve(id, pins, reasoning.clone(), pi.as_deref());
                let models = Models {
                    model: resolve(&model, provider)?,
                    review: review_model.map(|id| resolve(&id, review_provider)).transpose()?,
                    witness: witness.map(|id| resolve(&id, witness_provider)).transpose()?,
                    second_look: second_look.map(|id| resolve(&id, second_look_provider)).transpose()?,
                };
                start(&spec, models, [checks.as_deref(), steps.as_deref()], test_command, stack, run_dir, *options).await
            }
            Task::Resume { run_dir, answer, message, options } => resume(&run_dir, answer.as_deref(), message, options).await,
            Task::FileTool | Task::EditablePaths { .. } | Task::InLayer { .. } | Task::InShell { .. } | Task::CheckLayer { .. } => {
                unreachable!("handled above")
            }
        }
    });
    let code = match result {
        Ok(result) => {
            let outcome = result["outcome"].as_str().unwrap_or("error");
            note(&format!("{outcome}{}", result["reason"].as_str().map(|reason| format!(": {reason}")).unwrap_or_default()));
            session::exit_code(outcome)
        }
        Err(problem) => {
            note(&problem);
            2
        }
    };
    // The thread that reads stdin never ends by itself.
    std::process::exit(code);
}

fn home() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

fn pi_dir() -> Option<PathBuf> {
    std::env::var_os("PI_CODING_AGENT_DIR").map(PathBuf::from).or_else(|| Some(home()?.join(".pi/agent")))
}

fn limits(options: &Options) -> Result<(Limits, Identity), String> {
    if !options.budget.is_finite() || options.budget <= 0. {
        return Err("--budget must be a finite number greater than 0.".into());
    }
    let decision_wait = options
        .decision_wait
        .map(|value| {
            Duration::try_from_secs_f64(value * 60.).map_err(|_| "--decision-wait must be a number of minutes, 0 or more.".to_string())
        })
        .transpose()?;
    let limits = Limits {
        budget_usd: options.budget,
        subagents: options.subagents.unwrap_or(0),
        part_of: options.part_of.clone(),
        probes: options.probes.clone(),
        decision_wait,
    };
    let identity = build_identity(
        options.shell_user.as_deref(),
        options.sandbox_profile.as_deref(),
        options.sandbox_bwrap.as_deref(),
        &options.allow_env,
    )?;
    Ok((limits, identity))
}

fn build_identity(
    shell_user: Option<&str>,
    sandbox_profile: Option<&Path>,
    sandbox_bwrap: Option<&Path>,
    allow_env: &[String],
) -> Result<Identity, String> {
    if sandbox_profile.is_some() && sandbox_bwrap.is_some() {
        return Err("Cannot combine --sandbox-profile and --sandbox-bwrap.".into());
    }
    let identity = shell_user
        .map(Identity::parse)
        .transpose()
        .map_err(|error| format!("--shell-user: {error}."))?
        .unwrap_or_default()
        .with_allow_env(allow_env);
    if let Some(path) = sandbox_profile {
        identity.with_sandbox_profile(path).map_err(|error| format!("--sandbox-profile: {error}."))
    } else if let Some(path) = sandbox_bwrap {
        identity.with_sandbox_bwrap(path).map_err(|error| format!("--sandbox-bwrap: {error}."))
    } else {
        Ok(identity)
    }
}

struct Models {
    model: Model,
    review: Option<Model>,
    witness: Option<Model>,
    second_look: Option<Model>,
}

/// Check all models before spending anything.
async fn connect(model: &Model, review_model: &Model, others: [Option<&Model>; 2]) -> Result<(Client, [Offer; 2]), String> {
    let client = Client::new(openrouter::key(pi_dir().as_deref())?);
    let offer = client.offer(model).await.map_err(|failure| failure.reason)?;
    let review_offer =
        if review_model == model { offer.clone() } else { client.offer(review_model).await.map_err(|failure| failure.reason)? };
    for other in others.into_iter().flatten().filter(|other| *other != model && *other != review_model) {
        client.offer(other).await.map_err(|failure| failure.reason)?;
    }
    Ok((client, [offer, review_offer]))
}

fn check_layer(commit: &str, identity: Identity) -> Result<(), String> {
    let workspace = Workspace::open(&cwd()?, identity, "check")?;
    if workspace.head()? != commit {
        return Err("The layer shows the Git data of the checkout.".into());
    }
    match workspace.git(&["status", "--porcelain"])?.lines().next() {
        Some(first) => Err(format!("The layer shows other files than the last snapshot: {first}")),
        None => Ok(()),
    }
}

fn cwd() -> Result<PathBuf, String> {
    std::env::current_dir().and_then(|cwd| cwd.canonicalize()).map_err(|error| format!("Cannot read the current directory: {error}"))
}

/// What an earlier part said and saw, with its paths as they are in this checkout.
fn conversation_of(run_dir: &Path, root: &Path) -> Result<Vec<Value>, String> {
    let path = run_dir.join("events.jsonl");
    let text = |error: String| format!("Cannot continue from {}: {error}", path.display());
    let saved = Saved::read(&saved::complete_events(&std::fs::read(&path).map_err(|error| text(error.to_string()))?))?;
    let messages = json!(saved.conversation).to_string();
    serde_json::from_str(&subagents::move_path(&messages, &saved.cwd, root)).map_err(|error| text(error.to_string()))
}

async fn start(
    spec: &Path,
    Models { model, review, witness, second_look }: Models,
    [checks, steps]: [Option<&Path>; 2],
    test_command: Option<String>,
    stacks: Vec<String>,
    run_dir: Option<PathBuf>,
    options: Options,
) -> Result<Value, String> {
    let (limits, identity) = limits(&options)?;
    let task = std::fs::read_to_string(spec).map_err(|error| format!("Cannot read {}: {error}", spec.display()))?;
    if task.trim().is_empty() {
        return Err(format!("{} is empty.", spec.display()));
    }
    let checks = checks.map(checks::read_plan).transpose()?.unwrap_or_default();
    let steps = steps.map(steps::read_plan).transpose()?.unwrap_or_default();
    let parallel = options.parallel.unwrap_or(4) as usize;
    let time = humantime::format_rfc3339_seconds(std::time::SystemTime::now()).to_string().replace(':', "-");
    let run_id = format!("{}-{}", time.trim_end_matches('Z'), &engine::uuid()[..8]);
    let workspace = Workspace::open(&cwd()?, identity, &run_id)?;
    let start_commit = workspace.head().map_err(|_| "The checkout has no commit yet.")?;
    // A witness is there to check uncommitted changes.
    if limits.probes.is_none() && !workspace.clean()? {
        return Err("The checkout has uncommitted changes. Commit them or use a clean clone.".into());
    }
    let self_review = review.is_some() || witness.is_none();
    let review_model = review.unwrap_or_else(|| model.clone());
    let detached = options.detached && limits.part_of.is_none();
    // A part can lose its parent while the provider is still looking up the model.
    let mut part_commands = limits.part_of.is_some().then(control::listen);
    let (client, offers) = tokio::select! {
        result = connect(&model, &review_model, [witness.as_ref(), second_look.as_ref()]) => result?,
        _ = async { part_commands.as_mut().unwrap().recv().await }, if part_commands.is_some() => {
            return Err("The run that started this part ended.".into())
        }
    };

    let run_dir = match run_dir {
        Some(run_dir) => run_dir,
        None => match std::env::var_os("FACTORY_STATE_DIR") {
            Some(state) => PathBuf::from(state),
            None => home().ok_or("Set HOME or FACTORY_STATE_DIR.")?.join(".local/state/factory-harness"),
        }
        .join("runs")
        .join(&run_id),
    };
    let text = |error: std::io::Error| format!("Cannot use {}: {error}", run_dir.display());
    // A separate shell user needs search permission through newly created parents.
    // Leave existing operator directories alone.
    let mode = if identity.user.is_some() { 0o711 } else { 0o700 };
    std::fs::DirBuilder::new().recursive(true).mode(mode).create(&run_dir).map_err(text)?;
    let run_dir = run_dir.canonicalize().map_err(text)?;
    if run_dir.starts_with(&workspace.root) {
        return Err("The run folder must be outside the checkout.".into());
    }
    if std::fs::read_dir(&run_dir).map_err(text)?.next().is_some() {
        return Err(format!("{} is not empty. Use `resume` to continue a saved run.", run_dir.display()));
    }
    let (log, _) = Log::open(&run_dir.join("events.jsonl"))?;
    let commands = match part_commands {
        Some(commands) => commands,
        None if detached => control::listen_with_file(Some(control::open_file(&run_dir, false)?)),
        None => control::listen(),
    };
    let name = |model: &Model| json!({ "id": model.id, "providers": model.pins, "reasoning": model.reasoning });
    let event = json!({
        "format": saved::FORMAT, "run_id": run_id, "version": env!("CARGO_PKG_VERSION"), "engine": engine::versions(),
        "run_dir": run_dir, "cwd": workspace.root, "start_commit": start_commit,
        "model": name(&model), "review_model": self_review.then(|| name(&review_model)), "witness_model": witness.as_ref().map(name),
        "second_look_model": second_look.as_ref().map(name), "checks": checks, "test_command": test_command, "stacks": stacks, "task": task,
        "max_subagents": limits.subagents, "steps": steps, "parallel": parallel,
    });
    let started = format!("run {run_id} saves to {}", run_dir.display());
    let saved = Saved {
        run_id,
        cwd: workspace.root.clone(),
        task: task.clone(),
        model,
        review_model,
        self_review,
        witness_model: witness,
        second_look_model: second_look,
        second_look_used: false,
        checks,
        check_results: Default::default(),
        test_command,
        steps,
        step_events: Default::default(),
        parallel,
        steps_over: false,
        unmerged: None,
        stacks,
        start_commit,
        messages: vec![],
        conversation: options.after.as_deref().map(|dir| conversation_of(dir, &workspace.root)).transpose()?.unwrap_or_default(),
        instructions: vec![],
        queue: vec![],
        pending: None,
        decisions: 0,
        reviews: 0,
        subagents: 0,
        max_subagents: limits.subagents,
        snapshot: None,
        started_calls: vec![],
        turns: 0,
        total_cost: 0.,
        last: now_ms(),
        outcome: None,
    };
    let mut session = assemble(saved, log, workspace, client, offers, run_dir, limits, identity, commands, detached, None)?;
    session.log.event("run_start", event)?;
    if let Some(after) = &options.after {
        session.log.event("continued", json!({ "run_dir": after, "messages": session.agent.messages }))?;
    }
    note(&started);
    session.open(&task)?;
    Ok(session.run().await)
}

async fn resume(run_dir: &Path, answer: Option<&Path>, message: Option<String>, options: Options) -> Result<Value, String> {
    let (mut limits, identity) = limits(&options)?;
    let detached = options.detached && limits.part_of.is_none();
    let run_dir = run_dir.canonicalize().map_err(|_| format!("There is no run folder at {}.", run_dir.display()))?;
    let path = run_dir.join("events.jsonl");
    if !path.exists() {
        return Err(format!("There is no saved run in {}.", run_dir.display()));
    }
    let control = detached.then(|| control::open_file(&run_dir, true)).transpose()?;
    let (mut log, events) = Log::open(&path)?;
    let mut saved = Saved::read(&events)?;
    saved.add_unsettled_subagents(&events, &run_dir);
    drop(events);
    limits.subagents = options.subagents.unwrap_or(saved.max_subagents);
    saved.parallel = options.parallel.map_or(saved.parallel, usize::from);
    if saved.outcome.as_deref() == Some("finished") && message.is_none() {
        return Err("This run is finished. Use --message to give it more work.".into());
    }
    let answer = match answer {
        Some(file) => {
            let pending = saved.pending.as_ref().ok_or("This run has no open decision request.")?;
            let answer = std::fs::read_to_string(file).map_err(|error| format!("Cannot read {}: {error}", file.display()))?;
            let answer = serde_json::from_str(&answer).map_err(|error| format!("{} is not valid JSON: {error}", file.display()))?;
            Some(check_answer(pending, &answer).map_err(|error| format!("{}: {error}.", file.display()))?)
        }
        None => None,
    };
    let workspace = Workspace::open(&cwd()?, identity, &saved.run_id)?;
    for check in &mut saved.checks {
        // A command must not reach the first checkout from a new clone.
        check["command"] = json!(subagents::move_path(check["command"].as_str().unwrap_or(""), &saved.cwd, &workspace.root));
    }
    saved.test_command = saved.test_command.map(|command| subagents::move_path(&command, &saved.cwd, &workspace.root));
    // The witness and the second look are looked up when they start. Without them the work can still finish.
    let (client, offers) = connect(&saved.model, &saved.review_model, [None, None]).await?;

    let original = workspace.is_original();
    match &saved.snapshot {
        Some((merged, ..)) if original => {
            if let Some(before) = &saved.unmerged {
                if workspace.working_tree()? != merged.tree {
                    let apply = workspace.apply(before, merged);
                    apply.map_err(|problem| format!("The merged steps do not fit the checkout: {problem}. Resume in a fresh clone."))?;
                }
            }
        }
        _ if original => {}
        Some((snapshot, bundle, sha256)) => {
            let bytes = std::fs::read(run_dir.join(bundle)).map_err(|error| format!("Cannot read {bundle}: {error}"))?;
            if engine::hex(&Sha256::digest(&bytes)) != *sha256 {
                return Err(format!("{bundle} is damaged."));
            }
            workspace.restore(&bytes, snapshot)?;
        }
        // Stopped before the first snapshot, so the starting commit is all there is.
        None => {
            if !workspace.clean()? {
                return Err("The checkout has uncommitted changes. Resume in a fresh clone.".into());
            }
            workspace.git(&["checkout", "-q", "--detach", &saved.start_commit])?;
        }
    }
    for number in 1..=saved.reviews {
        // A killed process leaves its copy behind.
        workspace.remove_copy(&run_dir.join(format!("review-{number}")))?;
    }
    for entry in std::fs::read_dir(run_dir.join("subagents")).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("check-") || ["-copy", "-probes"].iter().any(|end| name.ends_with(end)) {
            // New ones have other names, so this only wastes space.
            if let Err(problem) = workspace.remove_layer(&entry.path()) {
                log.event("warning", json!({ "message": problem }))?;
            }
        }
    }
    let away = span(now_ms().saturating_sub(saved.last));
    log.event(
        "resume",
        json!({
            "run_id": saved.run_id, "version": env!("CARGO_PKG_VERSION"), "engine": engine::versions(),
            "restored": !original, "max_subagents": limits.subagents, "parallel": saved.parallel,
        }),
    )?;
    if let (Some(answer), Some(pending)) = (answer, &mut saved.pending) {
        log.event("decision_answer", json!({ "request_id": pending.request_id, "answer": answer }))?;
        saved.instructions.push(saved::answer_text(&pending.request, &answer));
        pending.answer = Some(answer);
    }
    for result in interrupted_results(&saved) {
        log.event("message", json!({ "message": result }))?;
        saved.push(result);
    }
    let mut resume_note = format!("[harness] The run stopped and has been resumed after {away}. ");
    if original {
        resume_note += "The checkout is the same. Programs you left running have stopped.";
    } else {
        resume_note += "The checkout is a new one with your changes restored. Files that Git ignores, such as installed dependencies and build output, are missing, and nothing you started is running.";
        if let Some(count) = workspace.commits_behind().filter(|count| *count > 0) {
            resume_note +=
                &format!(" The default branch has {count} commit{} that this work does not include.", if count == 1 { "" } else { "s" });
        }
    }
    resume_note += " Earlier checks no longer count as passed: run them again before you finish.";
    if let Some(text) = message {
        // As a queued command, it survives another stop before it is delivered.
        log.event("command", json!({ "command": "steer", "id": null, "message": text, "queued": true }))?;
        saved.queue.push(saved::Queued { id: Value::Null, text, follow_up: false });
    }
    note(&format!("run {} resumed from {}", saved.run_id, run_dir.display()));
    let commands = control::listen_with_file(control);
    Ok(assemble(saved, log, workspace, client, offers, run_dir, limits, identity, commands, detached, Some(resume_note))?.run().await)
}

fn builder_workbench(run_dir: &Path, identity: Identity) -> Result<Option<PathBuf>, String> {
    let path = run_dir.join("workbench");
    let problem = |error: std::io::Error| format!("Cannot prepare {}: {error}", path.display());
    std::fs::create_dir_all(&path).map_err(problem)?;
    if path.is_symlink() {
        return Err(format!("{} must be a directory, not a symlink.", path.display()));
    }
    if let Some((uid, gid)) = identity.user {
        let mut test = identity.command("test");
        test.arg("-x").arg(run_dir);
        if !process::run(test, None, Duration::from_secs(60)).is_ok_and(|run| run.code == 0) {
            note(&format!("No workbench. The shell user cannot reach {}.", run_dir.display()));
            return Ok(None);
        }
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).map_err(problem)?;
        std::os::unix::fs::chown(&path, Some(uid), Some(gid)).map_err(problem)?;
    }
    Ok(Some(path))
}

#[allow(clippy::too_many_arguments)]
fn assemble(
    saved: Saved,
    log: Log,
    workspace: Workspace,
    client: Client,
    [offer, review_offer]: [Offer; 2],
    run_dir: PathBuf,
    mut limits: Limits,
    identity: Identity,
    commands: tokio::sync::mpsc::Receiver<control::Command>,
    detached: bool,
    resume_note: Option<String>,
) -> Result<Session, String> {
    let scratch = run_dir.join("scratch");
    std::fs::create_dir_all(&scratch).map_err(|error| format!("Cannot create {}: {error}", scratch.display()))?;
    if identity.user.is_some() {
        for (path, mode) in [(&run_dir, 0o711), (&scratch, 0o755)] {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).map_err(|error| error.to_string())?;
        }
    }
    let is_witness = limits.probes.is_some();
    let workbench = if is_witness { None } else { builder_workbench(&run_dir, identity)? };
    let part_of = limits.part_of.take();
    if (limits.subagents > 0 || !saved.steps.is_empty()) && !workspace.can_merge() {
        return Err("--subagents and --steps need Git 2.38 or later.".into());
    }
    let mut declarations = tools::declarations(limits.subagents);
    declarations.retain(|tool| match tool["function"]["name"].as_str() {
        Some("request_decision") => part_of.is_none(),
        Some("edit") => !is_witness,
        _ => true,
    });
    let engine = Engine::load(identity, &workspace.root)?;
    let state = resume_note.as_ref().map(|note| {
        let mut messages = saved.messages.clone();
        // Modulator reads complete conversations. The real answer follows in the log.
        if let Some(pending) = &saved.pending {
            messages.push(json!({
                "role": "toolResult", "toolCallId": pending.call_id, "toolName": "request_decision", "isError": false,
                "content": [{ "type": "text", "text": "Waiting for the operator." }], "timestamp": now_ms(),
            }));
        }
        messages.push(json!({ "role": "user", "content": note, "timestamp": now_ms() }));
        json!({ "startCommit": saved.start_commit, "task": saved.task, "messages": messages })
    });
    // A model can also have called tools that do not exist. They are part of the conversation.
    let mut names: Vec<_> = declarations.iter().map(|tool| tool["function"]["name"].clone()).collect();
    names.extend(saved.messages.iter().flat_map(saved::calls).map(|call| call["name"].clone()));
    let started = engine.call(
        "start",
        // The operator approved the rules in the main checkout. The whole work is reviewed there too.
        &json!({
            // A missing file can be the defect. Never turn a review into a pass by dropping its findings.
            "disabledRules": ["fagan-grounded-review"],
            "role": if is_witness { "review" } else { "build" }, "reviewDepth": is_witness as u8, "selfReview": part_of.is_none() && saved.self_review, "hasSecondLook": saved.second_look_model.is_some(), "cwd": workspace.root, "repoPath": part_of.as_ref().unwrap_or(&workspace.root), "stacks": saved.stacks, "scratchDir": scratch, "workbenchDir": workbench,
            "model": format!("openrouter/{}", saved.model.id), "sessionId": saved.run_id, "tools": names, "saved": state,
        }),
    )?;
    // A team pack can lower the spending limit.
    if let Some(usd) = started["limits"]["max_spend_usd"].as_f64() {
        limits.budget_usd = limits.budget_usd.min(usd);
    }
    let call_ids = saved
        .messages
        .iter()
        .chain(&saved.conversation)
        .flat_map(saved::calls)
        .filter_map(|call| call["id"].as_str().map(String::from))
        .collect();
    let (root, start_text) = (workspace.root.to_string_lossy(), started["startText"].as_str().unwrap_or(""));
    let system = match &limits.probes {
        Some(probes) => session::witness_prompt(&root, probes, start_text),
        None => system_prompt(&root, start_text, limits.subagents > 0, part_of.is_some(), workbench.as_deref()),
    };
    let (snapshot, bundle) = saved.snapshot.map_or((None, None), |(snapshot, bundle, _)| (Some(snapshot), Some(bundle)));
    Ok(Session {
        log,
        client,
        agent: Agent {
            review: None,
            engine,
            model: saved.model,
            offer,
            root: workspace.root.clone(),
            scratch,
            workbench,
            system,
            tools: declarations,
            messages: saved.conversation,
            call_ids,
            note_request: started["noteRequest"].clone(),
            shorten_at: None,
            context: 0,
            earlier_turns: saved.turns,
            turns: 0,
            refused: 0,
            verdict: None,
        },
        review_model: saved.review_model,
        self_review: saved.self_review,
        review_offer,
        witness: saved.witness_model.map(witness::Witness::new),
        second_look: saved.second_look_model.map(|model| SecondLook { model, used: saved.second_look_used, result: Value::Null }),
        checks: (!saved.checks.is_empty()).then(|| checks::Checks::new(saved.checks, saved.check_results)),
        existing_tests: saved.test_command.map(existing_tests::ExistingTests::new),
        steps: steps::Steps::new(&saved.steps, &saved.step_events, saved.parallel, saved.steps_over),
        stacks: saved.stacks,
        workspace,
        identity,
        limits,
        run_dir,
        run_id: saved.run_id,
        task: saved.task,
        start_commit: saved.start_commit,
        commands,
        listening: true,
        signals: Signals::new(detached)?,
        instructions: saved.instructions,
        queue: saved.queue,
        pending: saved.pending,
        decisions: saved.decisions,
        snapshot,
        bundle,
        unrestored_checks: started["unrestoredChecks"].clone(),
        resume_note,
        reviews: saved.reviews,
        subagents: saved.subagents,
        is_part: part_of.is_some(),
        review_snapshot: None,
        review: json!({ "findings": [], "rejectedFindings": [] }),
        cost: 0.,
        earlier_cost: saved.total_cost,
        usage: [0; 4],
        started: Instant::now(),
        waited: Duration::ZERO,
        background: vec![],
        killed: vec![],
        report: String::new(),
    })
}

// cargo test --bin factory-harness local_search_stays_private
#[test]
fn local_search_stays_private_when_commands_run_as_another_user() {
    for mut args in [vec!["harness", "run", "spec.md", "--model", "example/model"], vec!["harness", "resume", "saved"]] {
        args.push("--local-search");
        assert!(local_search_allowed(&Cli::parse_from(&args).command));
        args.extend(["--shell-user", "1000:1000"]);
        assert!(!local_search_allowed(&Cli::parse_from(&args).command));
    }
}

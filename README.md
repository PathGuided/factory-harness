# Factory Harness (`factory-harness`)

**One small program that runs a coding agent unattended in a container, with [Modulator](https://github.com/PathGuided/modulator) built in.**

Give it a Git checkout, a spec and an OpenRouter model. It works until the spec is done, a limit is reached, or it needs a decision that only a person can make. It has no interface: events go out on stdout, and commands come in on stdin.

| When this happens during a run... | Factory Harness... |
| --- | --- |
| The agent says it is done, but the changed code has no passing check | Refuses the finish and says which check to run. A run that keeps ignoring the check ends as `blocked`, not `finished`. |
| The agent says it is done and its checks pass | Starts a fresh session that checks a copy of the work against the spec. The agent fixes what it finds, or rejects a finding and names the requirement that it would break. |
| The agent needs a decision that it has no authority to make | Sends you a [decision request](https://github.com/PathGuided/decision-requests) and waits until you answer (or until `--decision-wait` expires). Answer and the run continues at once. |
| The spec makes a document binding, and it is not there | Tells the agent to ask you for it instead of guessing what it says. |
| Nobody answers in time | Saves the run and exits. Answer days later, and it continues in a fresh clone. |
| The container is killed | Continues from the last completed step, if the run folder survived. |
| You want to correct the agent | Takes your message before the next model request, stops the current work for it, or keeps it until the agent finishes. |
| OpenRouter is busy or fails | Retries with increasing waits, then saves the run and exits. |
| A provider other than the pinned one answers | Ends the run instead of using the answer. |

> **Status: early.** The agent loop, tools, Modulator's rules, isolated review, live control, decisions, resume, long runs and [subagents](#subagents) work and are tested on Linux and macOS. Options and formats can still change.

**Contents**
- [Install and Quickstart](#install-and-quickstart)
- [Watch and Steer a Run](#watch-and-steer-a-run)
- [Decisions: Answer Now or Next Week](#decisions-answer-now-or-next-week)
- [Run It in a Container](#run-it-in-a-container)
- [Steps](#steps)
- [Required Checks](#required-checks)
- [Isolated Review](#isolated-review)
- [Witness Check](#witness-check)
- [Second Look](#second-look)
- [Subagents](#subagents)
- [Modulator's Rules](#modulators-rules)
- [Options, Limits and Exit Codes](#options-limits-and-exit-codes)
- [Long Runs](#long-runs)
- [Documentation Map](#documentation-map)

---

## Install and Quickstart

You need Git, `bash` and Rust `>= 1.89` to build it. The result is one file of about 6 MB. It does not need Node.js, Pi or Modulator on the machine where it runs.

### 1. Try the `$0` offline demo (no API key required)

A script plays the part of the model. The agent changes a file, is refused because it ran no tests, asks for a decision, gets no answer, and finishes later in a fresh clone after a review:

```sh
git clone https://github.com/PathGuided/factory-harness.git
cd factory-harness
cargo build
cargo run --example demo
```

### 2. Build the program

```sh
cargo build --release
cp target/release/factory-harness ~/.local/bin/    # or another folder on your PATH
```

### 3. Give it a key

It works with [OpenRouter](https://openrouter.ai) API keys only.

```sh
export OPENROUTER_API_KEY=...
```

If the variable is not set, it uses the OpenRouter key that you saved in Pi.

### 4. Run a spec

Start in a clean Git checkout. The spec is a text file outside it.

```sh
cd /path/to/your-project
factory-harness run ../spec.md --model tencent/hy4.1-flash --provider tencent/fp8 --budget 2
```

> **This costs money.** Each run stops at $5 unless you set `--budget`. The limit is checked before each model request, so the last request can pass it by its own price. A completed reply must report a valid cost, including zero for a free reply. The harness rejects an unpriced reply without retrying it.

The agent leaves its changes **uncommitted** in the checkout. The last line on stdout is the result, and the [exit code](#exit-codes) says how the run ended.

**Use your Pi settings.** `--model` also accepts a Pi model reference, such as `openrouter-tencent/tencent/hy4.1-flash`. Without `--provider`, the harness uses the provider pin that Pi's `models.json` has for the model. If Pi pins the model to different providers in different places, it asks you to choose.

---

## Watch and Steer a Run

### Events: stdout

Each line is one JSON object. This is a shortened example:

```json
{"seq":4,"time":1798248395331,"type":"message","message":{"role":"assistant","content":[...]}}
{"type":"delta","kind":"text","text":"Now I will"}
```

- `delta` lines show text while the model writes it. They are not saved.
- All other events are also saved in `events.jsonl` in the run folder. To add a listener, follow that file with `tail -f`.
- A listener that reads slowly or stops reading does not slow the run.

### Commands: stdin

Send one JSON object per line. Add an `id` to match the response to the command.

| Command | What it does |
| --- | --- |
| `{"type":"steer","message":"Keep the old API."}` | Gives the agent the message before its next model request. |
| `{"type":"follow_up","message":"Then update the docs."}` | Gives the agent the message when it finishes its current task. |
| `{"type":"abort","message":"Stop. Use the v2 client."}` | Stops the current request or command now, and continues with the message. |
| `{"type":"abort"}` | Stops the run and saves it. |
| `{"type":"answer", ...}` | Answers a [decision request](#decisions-answer-now-or-next-week). |
| `{"type":"get_state"}` | Returns the status, turns, cost and queued messages. |

A message is saved before the harness confirms it, so a confirmed message survives a crash. With `--detached`, the harness ignores `SIGHUP`, stays alive when stdin is closed, and also reads appended JSONL commands from `<run-dir>/control.jsonl` (starting at the end of the file on `resume`). See the [protocol](docs/protocol.md) for every event and field.

---

## Decisions: Answer Now or Next Week

The agent decides technical questions itself. It can ask only when the next step needs an authority that it lacks, such as deploying, spending money or deleting data that someone may need, or when a document that the spec makes binding is missing. The harness checks each request before you see it. A request that is incomplete goes back to the agent, and so does one that names no missing authority.

**1. The request arrives** as an event. It has a plain description, the options and a recommendation:

```json
{"type":"decision_request","request_id":"2026-01-05T09-12-44-1f0c2a77-d1","request":{"headline":"Delete the 40 stored greetings?", ...}}
```

**2. Answer when ready** and the run continues where it was. Send this on stdin, with the number of an option, your own text, or both:

```json
{"type":"answer","request_id":"2026-01-05T09-12-44-1f0c2a77-d1","choice":1,"text":"Ask again in March.","by":"Sam"}
```

**3. Or answer later.** With `--decision-wait <minutes>` (or when stdin closes), the harness saves everything and exits with code `6`, so no container has to wait. When you have an answer, put the same JSON in a file and resume, in the same checkout or in a fresh clone:

```sh
git clone <your project> work && cd work
factory-harness resume /path/to/run-folder --answer answer.json
```

The harness restores the agent's changes and tells it how long it was away, what is missing in the new checkout, and how far the default branch has moved. Checks that passed before no longer count, so the agent runs them again before it can finish.

Silence is never an answer. By default the harness waits indefinitely while stdin stays open. Set a timeout with `--decision-wait <minutes>`; with `0`, or when stdin is closed, the harness saves and exits at once.

### What you must keep

A run continues from its **run folder**. Keep it on storage that outlives the container:

```sh
factory-harness run ../spec.md --model ... --run-dir /mnt/runs/task-42
```

It holds the event log and the agent's changes. It does not hold files that Git ignores, so installed dependencies and build output must be created again. The clone must contain the commit where the run started; a shallow clone may not.

---

## Run It in a Container

Put `factory-harness`, Git, `bash` and **the tools that check your project** in the image. Modulator skips a finish check when its tool is not installed: without `go`, for example, changed Go code can finish unchecked.

The agent can run any command, so the container is the security boundary. Give it only the network access and files that the task needs. A project with dependencies needs its package registry: a resumed run and each review install them again.

This `Containerfile` is for a Node.js project:

```dockerfile
FROM docker.io/library/rust:1-bookworm AS build
RUN cargo install --locked --git https://github.com/PathGuided/factory-harness --tag v0.3.0

FROM docker.io/library/node:24-bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends git ca-certificates && rm -rf /var/lib/apt/lists/*
COPY --from=build /usr/local/cargo/bin/factory-harness /usr/local/bin/
```

Build it and start a run. The commands are the same for Docker and Podman:

```sh
docker build -t factory -f Containerfile .
git clone <your project> work
docker run --rm -v "$PWD/work:/work" factory chown -R 1000:1000 /work

docker run --name task-42 -e OPENROUTER_API_KEY -w /work \
  -v "$PWD/work:/work" -v factory-runs:/runs -v "$PWD/spec.md:/spec.md:ro" \
  factory factory-harness run /spec.md --model tencent/hy4.1-flash --provider tencent/fp8 \
  --run-dir /runs/task-42 --shell-user 1000:1000
```

The agent works as user `1000:1000`, who must own the checkout. The second command sets that inside a container, because with rootless Podman the user IDs on the host are different ones.

**Keep the runs in a volume that only root can change**, such as `factory-runs` here. In a folder that belongs to user 1000, which is often your own user on Linux, the agent could move or replace the saved run. To read a run, copy it out with `docker cp task-42:/runs/task-42 .`. The copy belongs to the user who runs that command.

`-e` with only a name takes the key from your environment, so it is not in the command. Anyone who can inspect the container can still read it. Add `-i` to send [commands](#commands-stdin) or answer a decision while the run waits.

`docker stop` saves the run. To continue it, or a run whose container was killed, make a fresh clone as above, with the same owner, and mount it at `/work` in a new container with the same `factory-runs` volume. Then run `factory-harness resume /runs/task-42 --shell-user 1000:1000` in it. The spec is already in the run folder.

**Protect the key and the event log.** The harness starts as root and lets the agent work as another user, here `1000:1000`. Commands, file tools and Git run as that user, who must own the checkout. That user cannot read the harness's memory or environment, or the event log. The folder that you give with `--run-dir` must be inside a folder which that user cannot write to. Without `--shell-user`, the harness removes credentials from the environment of commands, but the agent can still read every file that you can.

**It uses little memory.** Measured on Linux (arm64, release build) with a scripted model and a checkout of 500 small files:

| | 80 tool calls | 400 tool calls |
| --- | --- | --- |
| Peak memory of the harness | 15 MB | 27 MB |
| Harness time per turn, including rules, the command and the saved copy | 20 ms | 25 ms |

A [review](#isolated-review) of 80 tool calls adds about 8 MB while it runs. It starts in less than 0.1 seconds. Large repositories take longer, because Git has to look at more files.

---

## Steps

If your spec is already divided into steps, the harness can do the independent ones at the same time. It is **off by default**, because our first trials gave mixed results:

- **Plans of 5 to 8 steps:** it was not faster than one agent, and it usually cost more. Most of the work was in one row of steps that need each other.
- **One plan of 26 steps, run once:** it took about as long as one agent and cost almost three times as much. Its work passed the review, while the third and last review of the other still found problems. But it also broke existing tests that neither the plan nor the reviewer ran.

So use it together with [`--test-command`](#existing-tests), which runs the existing tests around the change.

```sh
factory-harness run ../spec.md --model deepseek/deepseek-v4.1-flash-1214 --steps ../spec-steps.json --checks ../plan.json --test-command "node --test"
```

```json
{ "steps": [
  { "step": 1, "name": "Parse durations", "description": "Write `durations.py` with ..." },
  { "step": 2, "name": "Parse sizes", "description": "Write `sizes.py` with ..." },
  { "step": 3, "name": "Command line", "description": "Write `cli.py` ...", "requires": [1, 2] }
] }
```

If the file `step-001-subspec.md` is beside the plan, it takes the place of the description of step 1.

- **A step starts when the steps in its `requires` are merged.** It does not wait for others. Up to four run at once; change this with `--parallel`. The step with the longest row of steps behind it goes first.
- **Steps can change the same files.** Each one is done by a [subagent](#subagents) on a private view of the checkout that has all merged work so far. Git merges its changes as soon as it ends. Your checkout gets the result once, at the end.
- **Each step is checked when it is merged.** A gate in [`--checks`](#required-checks) belongs to a step if it has its number as `ownerStep`. It runs on the merged work, before any other step can build on it.
- **Problems are repaired at once.** After a conflict or a failed check, another subagent continues with the merged files and is told what is wrong. After three failures, the main agent gets the step at the end, with the ones that need it.
- **A step knows what an earlier one learned.** Its subagent continues the conversation of a finished step that it requires, and is told which files others changed since. Of several, it takes the one with the longest log. A repair starts a new conversation.
- **Steps in a row stay together.** If nothing else can run between two steps, one subagent does both. If the whole plan is one row, or what is left of it after a stop, the main agent does it without subagents.
- **The main agent has the last word.** It gets the merged work with the text and the report of each step, compares the work with the spec and the steps, and finishes as usual, with the checks and the review.

**Watch the steps.** Each change of a step is a `step` event. The run folder also has `status.json`, with the state of every step, the cost and the free places. It is written at least every 10 seconds, so an old `time` means that the run has stopped. See [the protocol](docs/protocol.md#status-of-the-steps).

**Limits.** A `steer` message waits until the steps are merged. `abort` with a message stops the ones that are running and starts them again with it. After a stop, `resume` keeps the merged steps and starts the others again. A step does not see files that Git ignores from another step, such as a package that it installed. The budget is divided equally among the steps that are left.

---

## Required Checks

An agent can say that the tests pass when they did not run, or ran before its last change. With `--checks`, the harness runs the checks that you name itself, and the run finishes only when they all pass on the final files.

```sh
factory-harness run ../spec.md --model deepseek/deepseek-v4.1-flash-1214 --checks ../plan.json --budget 2
```

A plan needs a list `gates`. Each one has an `id` and a `command`, which passes with exit code `0`:

```json
{ "gates": [
  { "id": "EV-1", "title": "Another account is refused", "command": "node --test test/export.test.mjs", "timeout": 120 },
  { "id": "EV-2", "title": "Everything still works", "command": "npm test" }
] }
```

This is part of the format of [Verification Planning](https://github.com/PathGuided/verification-planning), so a full plan works too. It also names what each check should prove.

- **Checks run before the agent starts.** So the agent knows which ones fail already. In the result, `before` shows this. A check that failed before the change and passes after it says more than one that always passed.
- **They run again when the agent is done,** before the review. If one fails, the agent gets its output and continues. A result counts only for exactly the files it ran on, so changed files need new results. This includes files that a background program changes while a check runs.
- **They cost time, not money.** They run one after another. Without a `timeout`, each check can take up to an hour.
- **Each one gets fresh files.** It runs in a private layer or a copy, as [subagents](#subagents) do, so nothing that it writes reaches your checkout or another check. A copy has installed dependencies, but no other files that Git ignores.
- **Some gates do not run.** The harness leaves out those with `"required": false`, without a command, or with a `phase` other than `merge`. The result lists them as `not-run`.
- **The plan cannot change during a run.** The agent cannot edit it, and `resume` uses the same one. But the agent can change the tests that a command runs, so look at those changes.
- **After a `resume`,** a result of the plan still counts if the files are the same. This is different for the commands that the agent ran on its own: it must run those again.

**Read `checks` in the result.** It has the `status`, exit code and time of every check. The events also have the output, and the ID of the files that it ran on.

### Existing tests

A change can break something that no check in the plan covers. With `--test-command`, the harness also runs the existing tests around the change:

```sh
factory-harness run ../spec.md --model deepseek/deepseek-v4.1-flash-1214 --test-command "node --test"
```

Give the command that runs **one** test file. The harness adds the path of the file to it.

- **It picks test files that name a changed file,** for example in an import, or have its name, such as `cart_test.exs` for `cart.ex`. This works for JavaScript, TypeScript, Python, Ruby and Elixir. A test that reaches the change only through other files is not found, so keep running the full test suite elsewhere.
- **Only new failures count.** If a file fails, the harness runs it on the starting commit too. One that failed there already is left out, also if more of its tests fail now. One that passed there runs once more on the new files, because some tests fail now and then.
- **The agent must repair what it broke.** It gets the output of up to five files, and the run finishes only when they pass. It can also change or delete a test, because the spec may ask for new behavior, so look at those changes.
- **It costs time, not money.** Four files run at the same time, each in its own copy or layer, and each has 60 seconds. After 10 minutes no other file starts, but the ones that failed until then still run again. The files that changed take turns, so each one has some of its tests run early.
- **Python packages in editable mode may need `PYTHONPATH=.`** This matters if the package is in the top folder of the project and the run uses copies, not [layers](#layers). Without it, tests on the starting commit can import your finished files, and a broken test is listed in `failed_before`. For example, use `--test-command "env PYTHONPATH=. .venv/bin/pytest"`.

**Read `existing_tests` in the result.** It lists the files that `passed`, are `broken`, `failed_before` the change too, were `not_run`, or were `deleted` by the agent. If all of them failed before, the command is probably wrong.

---

## Isolated Review

When the agent says it is done and its checks pass, a second session reviews the work before the run can finish.

- **It starts fresh.** The reviewer gets the spec, your later messages and the agent's report. It does not see the agent's conversation. It is also told which commands were killed at their time limit earlier in the run, so that it does not wait for them again.
- **It works on a copy.** The copy is a separate Git repository with the same history and the agent's changes. The reviewer can run commands there, and the copy is deleted afterwards. Files that Git ignores, such as installed dependencies, are not in it, so the reviewer installs what it needs.
- **Its findings go back to the agent.** The agent fixes each one, or rejects it and names the requirement that the fix would break. Then a new reviewer checks the changed work. A run has at most two reviews (or three with `--second-look`).
- **The last repair can stay unreviewed.** If the files change after the last allowed review, the run ends as `blocked`, even if the agent fixed every finding. `resume` does not add reviews, so check those changes yourself.
- **An open finding is not success.** If findings are neither fixed nor rejected, or the last changes did not pass a review, the run ends as `blocked`.

The review uses the same model unless you choose another:

```sh
factory-harness run ../spec.md --model tencent/hy4.1-flash --review-model meta/muse-ember-1.1 --budget 2
```

**Read `reviewed` in the result.** It is `true` only when a reviewer passed exactly these changes against the full task. It is `false` when the agent rejected a finding, or when your message arrived after the review started and changed no files. The result also lists the `findings` of the last review and the `rejected_findings`.

**A review costs money.** It counts toward `--budget`. To run without reviews, set `MODULATOR_DISABLE_RULES=fresh-self-review`, or add that rule to `disabled_rules` in `.modulator/config.json`.

The reviewer is told to stay in its copy, but it runs as the same user as the agent. If the agent's files change during a review, that review does not count as a pass.

---

## Witness Check

With `--witness`, another model tries to **prove** that the finished work breaks the spec. It must write a small program, a probe, that fails. An opinion is not enough.

```sh
factory-harness run ../spec.md --model deepseek/deepseek-v4.1-flash-1214 --witness meta/muse-ember-1.1 --budget 2
```

It is off by default. This is what happens when the agent is done and its checks pass:

1. **The witness searches.** It works in a private view of the checkout with the agent's changes, as a [subagent](#subagents) does. It writes at most three probes.
2. **The harness runs each probe again** in a fresh view. A probe that passes, cannot start or would replace a file of the project is dropped.
3. **The agent sees what still fails,** with the probe and its output. It decides: it repairs its work, or leaves it if the spec does not ask for what the probe expects.
4. **The same probes run once more** after a repair. The agent hears one more time about those that still fail.

- **It takes the place of the review.** Then `reviewed` is `false` and `review_model` is `null` in the result. To have both, also give `--review-model`. The review comes first, and repairs are reviewed again.
- **Read `witness` in the result.** Its `outcome` is `none` (nothing found), `passed` (found and repaired), `failing` or `skipped` (not everything was checked). A run with a failing probe can still end as `finished`, because the probe can be wrong. `probes` says what each one expects.
- **If the witness stops with an error or reaches a limit,** `reason` says why. The outcome is then `skipped`, or `failing` if a probe had already failed. If the agent investigates a failing probe, it can still hit the run's spending limit.
- **It costs money.** The search gets at most half of the money that is left. A probe has 90 seconds, and one that does not end counts as failing.
- **It searches once,** and again after a new message from you or a `resume`.

Use a model from another family than the agent's: it is less likely to overlook the same things. Where [layers](#layers) are not possible, the harness copies `node_modules`, `.venv`, `venv`, `vendor`, `deps` and `_build`, so that probes can run. It copies no other files that Git ignores, such as `.env`.

The witness and its probes run as the same user as the agent, with the same access to the network.

---

## Second Look

With `--second-look`, another model reads the task and the change once, without tools, after the review passes and before the [witness check](#witness-check). It names up to three parts of the task that the change most likely still breaks. The agent then checks those parts again.

```sh
factory-harness run ../spec.md --model deepseek/deepseek-v4.1-flash-1214 --second-look meta/muse-ember-1.1 --budget 2
```

- **It is off by default.** We have not measured yet whether it makes runs better.
- **It happens once.** A `resume` or a new message from you does not start another, even if the first was skipped or failed. With `--witness` and no `--review-model` there is no review, and the second look still happens.
- **The agent gets the picks.** It works on them as it does on any other instruction. If it changes files, the checks, review and witness apply to the new files as usual.
- **If the second look fails or is skipped,** the run can still finish. A provider error, a timeout or an unusable reply ends the second look. To start it, the agent needs some money left.
- **Checking the picks uses the run's remaining budget.** Even if the agent changes no files, the run can end as `out-of-budget`.
- **Read `second_look` in the result.** It is `null` without the option or if it did not happen in this process. Otherwise it has the `model`, `status` (`delivered`, `skipped` or `failed`), `reason`, `picks` and `cost_usd`. The event with the same name has the same fields.
  If the model finds nothing to check, the status is `delivered` with empty `picks`. The agent takes no extra turn.
- **It costs money.** The request counts toward `--budget` and has a three-minute request timeout.
- **Use another model.** `--second-look-provider` pins the provider, as `--witness-provider` does. `resume` keeps the model of the run.

---

## Subagents

With `--subagents 3`, the agent can give up to three parts of the work away at once. It is **off by default**: we have not measured yet whether it makes runs better, faster or cheaper. A resumed run keeps this number.

```sh
factory-harness run ../spec.md --model tencent/hy4.1-flash --budget 2 --subagents 3
```

The agent decides when to use it, for parts that change different files or for a broad search whose details it does not need.

- **Each subagent starts fresh.** It gets its instructions and the spec, but not the agent's conversation. It uses the same model.
- **Each has a private view of the checkout**, with the agent's changes so far. On Linux this is a [layer](#layers): installed dependencies and build output are there, nothing is copied, and what the subagent changes is kept apart. Where layers are not possible, each gets a copy without the files that Git ignores.
- **Their changes are merged** into the checkout when all have ended. If two changed the same lines of a file, the first version stays and the agent is shown both. The work of a subagent that did not finish is left out, and the agent is told how to see it.
- **[Mergiraf](https://mergiraf.org) helps if it is installed.** It understands the syntax of many languages, so it can merge some changes that Git reports as a conflict, such as two new entries in `package.json`. Put `mergiraf` on the `PATH` of the container to use it.
- **The whole result is checked.** Checks that passed before the merge no longer count, and the [review](#isolated-review) covers the merged work.

Subagents share the run's `--budget`. When they start, each gets an equal part of the money that is left, and one part is kept for the agent. They cannot start subagents or ask you for a decision. A command from you with `abort` stops them; `steer` waits until they have ended.

Each subagent is another process of this program, with a run folder of its own under `subagents/` in the run folder. Expect about 15 MB of memory for each. This needs Git `>= 2.38`.

### Layers

A layer is an OverlayFS mount that only one subagent sees, at the same path as the checkout. Several subagents can change the same files at once, and changes to files that Git ignores are dropped at the end. With 20,000 files, the third subagent started to work after 0.15 seconds with layers and 2.7 seconds with copies.

The harness tries this by itself, and `files` in the [`subagent_start` event](docs/protocol.md) says `layer` or `copy`. For a copy on Linux, a `warning` event says why.

| Where it runs | What layers need |
| --- | --- |
| Podman, rootless | Nothing |
| Docker | `--security-opt seccomp=unconfined`. This also lifts Docker's other limits on system calls, so decide if you want that. |
| Linux without a container | Nothing if programs may create user namespaces. On systems that restrict this, such as Ubuntu 24.04, bubblewrap `>= 0.11` at `/usr/bin/bwrap` |
| Other containers, such as `crun` | Permission to create a user namespace. If the harness runs as root, also the capabilities `SETUID`, `SETGID` and `SETFCAP`. `CAP_SYS_ADMIN` works too. |

The run folder must be on a normal file system, such as a volume. The file system of the container itself is often an overlay, and cannot hold another one.

---

## Modulator's Rules

The rule engine from Modulator runs unchanged inside the program, in the `build` role. The harness uses the [universal pack](https://github.com/PathGuided/modulator/blob/main/packs/universal/README.md) and the stack packs that fit the project's files. To choose them yourself, name them with `--stack go --stack react`.

When a rule has advice about a tool call, the agent gets it after the results of that turn, in a separate message that starts with `[Modulator]`. So advice does not look like command output.

Rules from your repository's `.modulator/` folder work too. Approve them first with [`modulator trust approve`](https://github.com/PathGuided/modulator/blob/main/docs/cli-and-configuration.md), and set `MODULATOR_STATE_DIR` to the folder that holds the approval. An approval is for one checkout path, so use the same path in every container. Rules without approval are skipped, and a `warning` event says so. The limits in `.modulator/config.json` can lower the spending limit of a run.

[`engine/versions.json`](engine/versions.json) names the Modulator commit that is built in.

---

## Options, Limits and Exit Codes

| Option | Default | Meaning |
| --- | --- | --- |
| `--model <id>` | required | OpenRouter model ID or Pi model reference. `run` only. |
| `--provider <slug>` | Pi's pin, or any | Provider that must serve the model. Repeat to allow several. `run` only. |
| `--reasoning <effort>` | the model's default | Such as `low`, `medium` or `high`. Applies to all models. `run` only. |
| `--review-model <id>` | the same model | Model for the [review](#isolated-review). `run` only. |
| `--review-provider <slug>` | Pi's pin, or any | Provider that must serve the review model. Repeat to allow several. `run` only. |
| `--witness <id>` | off | Model for the [witness check](#witness-check). `run` only. |
| `--witness-provider <slug>` | Pi's pin, or any | Provider that must serve the witness. Repeat to allow several. `run` only. |
| `--second-look <id>` | off | Model for the [second look](#second-look). `run` only. |
| `--second-look-provider <slug>` | Pi's pin, or any | Provider that must serve the second look model. Repeat to allow several. `run` only. |
| `--checks <file>` | off | Plan with [required checks](#required-checks). `run` only. |
| `--test-command <command>` | off | Runs one test file, for the [existing tests](#existing-tests) around the change. `run` only. |
| `--steps <file>` | off | Plan with [steps](#steps) to do at the same time where possible. `run` only. |
| `--stack <name>` | detected | Modulator stack pack. Repeat for several. `run` only. |
| `--run-dir <folder>` | `~/.local/state/factory-harness/runs/<id>` | Where the run is saved. `run` only. |
| `--answer <file>` | | The answer to the open request. `resume` only. |
| `--message <text>` | | An instruction to add. `resume` only. |
| `--budget <dollars>` | `5` | Stop after this much spending. |
| `--decision-wait <minutes>` | none (wait) | How long to wait for a decision before saving and exiting. Waits indefinitely if omitted. |
| `--subagents <n>` | `0` | Let the agent use up to this many [subagents](#subagents) at once. `resume` keeps the number of the run. |
| `--parallel <n>` | `4` | How many [steps](#steps) can run at once. `resume` keeps the number of the run. |
| `--shell-user <uid>:<gid>` | the current user | Run commands and file tools as this user. |
| `--local-search` | off | Give the builder and reviewer read-only local search on `run` or `resume`. |
| `--detached` | off | Keep running when stdin closes or `SIGHUP` arrives, and read commands from `<run-dir>/control.jsonl`. |

`resume` keeps the models, providers and stacks of the run, and its `--subagents` unless you give another number. The other limits start again from zero, so `--budget` applies to each process alone. `total_cost_usd` in the result is what the whole run has cost so far.

### Local search

Factory Harness UI supplies absolute paths to trusted Bun and reader installations in `FACTORY_SEARCH_BUN` and `FACTORY_SEARCH_CLI`, a repository alias in `FACTORY_SEARCH_REPO`, and a loopback `PATHGUIDED_SEARCH_URL`, `PATHGUIDED_SEARCH_LOCAL_WORKSPACE` and read-only `PATHGUIDED_SEARCH_TOKEN`. Supply them again on resume. Commands and subagents receive none of these variables.

The model gets paths and index freshness. The harness checks each file against the builder's checkout or the reviewer's copy before reporting line numbers. Changed files and documents outside the checkout are marked unverified. A failed search leaves file tools available. With `--shell-user`, the tool stays disabled because the reader installation is private to the launching user.

### Exit codes

| Code | Outcome | What to do |
| --- | --- | --- |
| `0` | `finished` | Look at `checks`, `reviewed`, `rejected_findings`, `witness` and `second_look`, then at the changes. |
| `2` | `error` | Read the message on stderr. |
| `3` | `blocked` | Read `reason`: a check still fails, a review finding is open, no review is left for the last changes, or nothing was changed. |
| `4` | `out-of-budget` | Resume to give it more money. |
| `6` | `needs-decision` | Answer, then resume with `--answer`. |
| `7` | `provider-unavailable` | Fix the cause or wait, then resume. |
| `130` | `cancelled` | Resume to continue. |

---

## Long Runs

A run can be much longer than the model's context window. At 80% of the window, or when the provider refuses a request as too long, the harness shortens the conversation and continues. It uses at most 250,000 tokens of a larger window, so it shortens at 200,000: each turn sends the whole conversation again, which makes a very long one slow and expensive.

- **Stays word for word:** the spec, your messages and your decisions.
- **Read again from Git:** which files differ from the starting commit.
- **Kept in the agent's own words:** what it said, the end of each long thought, every tool call in order and short results. Long results and the text of edits are removed.
- **Written by the agent just before:** a note on which requirements are done and what shows it, decisions the spec left open, approaches it rejected, and the next step. This is one extra request, and it counts toward `--budget`.
- **Not touched:** Modulator's open checks, the latest steps, and the full history in `events.jsonl`.

The agent is told to check every requirement against the code before it reports. The code for this is part of Modulator, whose guide explains [what is kept and the research behind it](https://github.com/PathGuided/modulator/blob/main/docs/headless-harness.md#long-sessions).

---

## Documentation Map

| Guide | What it covers |
| --- | --- |
| **[Protocol](docs/protocol.md)** | Every event, command and result field, the answer format, and the files in a run folder. For programs that start and watch runs. |
| **[Design](docs/design.md)** | How the parts fit together, what protects a run, and why Modulator runs in an embedded engine. |
| **[Contributing](AGENTS.md)** | Checks to run, and how to update the built-in Modulator. |

## Development

```sh
cargo test                  # Complete runs against a scripted OpenRouter server, and unit tests
cargo clippy --all-targets  # Lint
cargo run --example demo    # Zero-API-key walkthrough
```

The tests make no paid requests. One test compares the embedded rule engine with Node.js and needs Node `>= 22.19`.

## License

Factory Harness uses [Apache-2.0](LICENSE). It includes code from Modulator and Decision Requests under the same license.

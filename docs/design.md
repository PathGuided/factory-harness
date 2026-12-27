# Design

Factory Harness does one job: run one coding agent on one task, without a person present, in a container that can disappear. A factory starts many of these processes. It is not a scheduler, and it does not create containers, commits or pull requests.

## Parts

```text
stdin  -> commands ─┐                         ┌─> OpenRouter
                    ├─> session (agent loop) ─┼─> tools: bash, read, edit, write, request_decision
stdout <- events  <─┘        │                └─> Modulator's rule engine (QuickJS)
                             v
                run folder: events.jsonl, saved files
```

| File | Responsibility |
| --- | --- |
| `src/main.rs` | Options, and what `run` and `resume` check before they start |
| `src/session.rs` | The agent loop, limits, decisions, reviews and finishing |
| `src/saved.rs` | Rebuilds the state of a run from its events |
| `src/log.rs`, `src/control.rs` | Events out, commands in |
| `src/openrouter.rs` | Requests, provider pins, retries, Pi's settings |
| `src/tools.rs`, `src/process.rs` | Tools, and every program that the harness starts |
| `src/layer.rs` | Mounts a private layer over the checkout for a subagent |
| `src/subagents.rs` | Starts subagents and merges their changes |
| `src/checks.rs` | Reads the plan and runs the required checks |
| `src/steps.rs` | Schedules the steps of a plan, merges them and writes `status.json` |
| `src/witness.rs` | Lets another model look for failures, and runs its probes |
| `src/second_look.rs` | Asks another model which parts of the task the change may still break |
| `src/workspace.rs` | Saves, restores, copies and merges the files in the checkout |
| `src/engine.rs`, `engine/` | Modulator and the decision-request checker |

## The event log is the checkpoint

The harness writes each step to `events.jsonl` before it takes the next one. Resuming means reading that file. There is no second state file that can disagree with it, and a crash at any point leaves a log that can be continued. Half a line at the end is dropped.

After each turn, the changed files are saved as a Git commit under `refs/factory/<run>`, and then as a bundle in the run folder. This uses a separate index, so the agent's own staging area does not change. The log names the new bundle before the old one is deleted, so a valid copy always exists.

A tool call that was running when the process died gets a result that says so. The harness does not repeat it, because it may have had an effect.

## Shortening a long conversation

Modulator decides what stays, so its own harness and this one behave the same. The Rust side asks the agent for its note, calls the engine, and saves the result as a `compaction` event. The event contains the new messages, not a recipe for them, so a resumed run sends exactly what the model saw before.

The full conversation is still in the log. On `resume`, Modulator rebuilds its state from all of it, and the model gets the shortened one.

A provider may number tool calls from zero in each reply. The harness remembers every ID of the run, because an ID that is no longer visible can still be in the log.

## Required checks

Modulator already asks the agent for a passing check of its last change. Required checks are different: the operator chooses the commands, and the harness runs them. So the result does not depend on what the agent ran or reports.

A result belongs to the Git tree of the files that it ran on. When the agent finishes, a check without a passing result for the current tree runs. After a failure, the failed checks run first, and the others wait until those pass. The results are events, so a resumed run with the same files does not repeat them.

A layer shows the checkout, which a program that the agent left running can change. So the harness compares when the files changed last, before and after each check. This also shows a file that was changed and restored. A copy of all files would prevent the problem, but build tools would then see new times and build everything again.

The checks run one after another, because two of them can need the same port or database.

They run before the review. A review costs more, and the reviewer is told what passed on the same files.

## Reviewing the work

Modulator decides when a review is needed, what the reviewer is told, how many there can be and what a verdict means. The harness runs it. When the agent wants to finish, the engine answers either with a decision or with a request for a review. The harness then puts a second `Agent` in place of the first: its own conversation, engine, model and folder. The loop, tools, limits and shortening are the same code. When it has a verdict, the builder's `Agent` comes back.

The copy is a new repository made from the saved files. It borrows the Git objects of the checkout, so it is quick and has the full history, but no remote. A `git worktree` would share branches and settings with the checkout, and a reviewer could change them.

Modulator compares the agent's checkout before and after a review. The harness also checks the final saved HEAD and tree against the last review copy. A run cannot finish with different files.

A review is not resumed. If the process stops during one, the agent reports again. The harness counts every review start across resumes and blocks a fourth attempt.

## Proving a mistake

A review ends with an opinion. A witness must show a program that fails, so the harness can check the claim itself. It runs each probe again in a layer or copy that nothing has used, because in the witness's own files the probe could fail for another reason.

The witness is started like a subagent, with its own process, log and part of the budget. Its starting commit is that of the run, so everything the agent did shows as a change. Nothing that it writes is merged. The harness takes only the text of its probes, and reads it as the shell user.

Modulator writes the task of the witness, reads its reply, decides what one run of a probe means and words the message to the agent. The harness does the rest: Modulator's own version starts Pi and copies the project, and neither is here.

The probes stay in memory and are written again before each run, so a changed or deleted file cannot make one pass. A failure stays in the result until that probe has passed. If it can no longer run, for example because the agent deleted a script that it calls, the outcome is `skipped` and not `passed`.

In a copy, the harness replaces the path of the checkout in the task and in the probes. It cannot tell a path from a route with the same text, such as `/app/users` with a checkout at `/app`. Layers do not have this problem, because the path stays the same.

A Python package that is installed in editable mode can also lead out of a copy, because the copied environment names folders of the checkout. The harness puts the same folders of the copy first on `PYTHONPATH`, for subagents, probes and checks. It finds them in the `.pth` files of `.venv` and `venv`. Two cases still lead to the checkout: a package in the top folder of the project, and an install that uses an import finder in place of a folder. Existing tests on the starting commit then see the finished files, so a test that the change breaks can count as one that failed before. For a package in the top folder, `PYTHONPATH=.` in the test command prevents that. Python writes no bytecode for probes, so they leave no files in the checkout.

The probes are not kept for a resume. A resumed run lets the witness search again, because the work has probably changed.

## A second look

When the review and the finish checks pass, and before the witness, another model can read the task and the change once. It gets no tools and one reply, so it cannot run anything or change the checkout. Modulator writes the request, reads the picks and words the message to the agent; the harness sends the request.

The change is the starting commit against the saved working tree, which includes new files that Git does not ignore. It comes from `git diff-tree`, which ignores the settings that people use for `git diff`, such as colors, context and external tools.

The request is not part of the agent's conversation and does not count as a turn. Its cost and tokens count like those of a compaction note. The event log records one `second_look` event with the outcome, so a resumed run does not ask again, also after a skipped or failed attempt. The request ends after three minutes, or earlier to leave the agent a minute. The operator's commands and signals still work meanwhile. The model is looked up only then, so a resumed run can finish without it. An error, timeout, unusable reply or limit ends only the second look.

## Subagents

A subagent is another process of this program, on a private view of the checkout in which the work so far is the starting commit. So it has the same loop, checks, limits and log, a crash cannot reach the main run, and several can work at the same time while the main loop stays simple. It ends when its stdin closes, so it cannot outlive the run.

When all have ended, Git merges their snapshots one after another without touching the checkout. The result is applied in one step, or not at all if a file has changed meanwhile. Mergiraf takes part as a Git merge driver if it is installed. It is configured for that one command, so the repository's settings do not change.

When a file still conflicts, the version that was merged first stays, and the agent gets the conflicting lines of both. The subagent's other files are merged. They may depend on the file that was left out, so the agent is told to add what is missing and to run the checks. A subagent that did not finish is left out as a whole. Every subagent's commit is kept under `refs/factory/`.

The main agent waits, instead of working beside its subagents. That keeps one writer in the checkout.

On Linux the private view is an OverlayFS layer, mounted over the checkout at the same path. Installed dependencies are there, and absolute paths in instructions, build files and virtual environments lead to the subagent's own files. The mount is in a mount namespace of the subagent, so it ends with the process, also after a crash. The changed files stay in the run folder and can be recovered.

Each layer has Git data of its own that hides the checkout's. Otherwise a commit in a linked worktree would move the `HEAD` of the checkout, because that Git data is outside the layer. The existing Git objects are shown at a second path.

The harness first tries to mount the layer itself, and then with `/usr/bin/bwrap`, which some systems allow where they refuse other programs. It does not look for `bwrap` on the `PATH`, where the agent could put a program of its own. It checks that Git sees a clean checkout inside, and uses copies if not. `bwrap` stays as a process whose environment others can read, so the API key goes to the subagent through a pipe.

## Steps

Rounds of parallel work, in which all steps of a round must end before the next one starts, leave places empty while the slowest step runs. So there are no rounds. Whenever a step ends, the harness fills its place, merges the step, runs its checks and looks for steps that can start now. Merges and checks happen one after another, which keeps one line of merged commits.

Each subagent starts from the last merged commit. Its layer is mounted over the unchanged checkout, and Git then switches the files in the layer to that commit, which writes only the files that differ. So layers are not stacked, and a merge does not change the files under a step that is running.

A subagent with an empty conversation reads the same code again that the step before it had read. So a step copies the conversation of a finished step that it requires, with the paths changed to its own checkout. Several steps can continue from the same one. The copied replies count toward the length of the conversation, but not toward its cost or turns. In a trial with 8 steps, this halved the time to the first review. With 5 steps it made no difference.

A merge that conflicts keeps the version that was merged first. The next attempt starts from this result, with the step's other changes in it. It is not merged itself until the repair is done. A conflict does not count as a failure, because it needs another merge each time, so it cannot repeat for ever.

The merged work is saved to the run folder after each step, before the step is `done`. A resumed run applies it to the checkout first. If it cannot be saved, the run ends as `blocked`, and the step is not done.

If the provider stops answering, the run ends as `provider-unavailable`, because another attempt or the main agent would end the same way.

## Waiting for a decision

A waiting process costs a container but answers fast. A stopped one costs nothing but must be started again. So the harness does both: it saves the run first, waits for a limited time, and then exits. The supervisor that started it decides where the run folder lives and when to resume.

An agent that lacks a document which the spec makes binding could guess, and its own tests would then agree with the guess. So it is told to ask for the document, as it does for a missing authority. A subagent cannot ask: it leaves out what depends on the document and names it in its report, and the main agent asks.

An old answer can meet a changed world. The agent is told how long the answer took, and to check that what it described is still true. The answer covers one request only.

## Modulator runs in an embedded engine

Modulator is JavaScript, and its rules change often. Porting about 23,000 bundled lines to Rust would create a second version that drifts from the first. Running Node beside the harness would bring back most of the memory that this harness exists to save.

So the harness embeds [QuickJS](https://github.com/quickjs-ng/quickjs) and runs Modulator's own code. `engine/modulator.mjs` is a generated bundle of one Modulator commit. The files in `engine/shims/` provide the parts of Node that it uses: files, paths, hashes and short programs such as Git.

A mistake in a shim could make a rule stay silent. One test therefore replays the same session in Node and in the embedded engine, and compares every decision. If the engine throws an error outside a rule, the run ends with `error` instead of continuing without rules. If one rule fails, its `rules` event has an outcome with the status `failed`.

## What protects a run

| Risk | Protection |
| --- | --- |
| The agent reports unchecked work as done | Modulator's finish checks. A check that stays open ends the run as `blocked`. |
| The agent reports wrong work as done | A fresh session reviews a copy. Open findings end the run as `blocked`. With `--witness`, another model must prove its findings instead. |
| The agent reads the API key | It is not in the environment of commands. With `--shell-user`, the agent runs as a user who cannot read it anywhere. |
| The agent answers its own request | Commands arrive only on the harness's stdin. There is no socket or port. |
| The agent leaves programs running | Each command has its own process group, which is killed on timeout, on `abort` and at the end. A program that starts its own session can escape, so the container must end too. |
| Ended programs use up the container's process limit | As process 1, the harness collects them and passes signals to a child, which does the run. |
| A different provider answers | The provider's name is checked on the first event of each reply. |
| Subagents overwrite each other's work | Each has its own layer or copy. Git merges the results. Where they conflict, the agent sees both versions. |
| A silent provider | A request ends after 5 minutes without data, and is retried. |
| Two processes resume the same run | The event log is locked. |

The harness does not restrict the network or the file system. That is the container's job.

## File systems

The harness needs nothing from the file system except what Git needs. Reviews use copies that Git makes: a reviewer should not depend on files that are missing from the change. Subagents use layers where Linux allows them, and otherwise copies.

One copy took 0.02 seconds for a repository with 216 files, and 4 to 6 seconds for Node.js with 58,235 files and 890 MB (Linux on arm64, three copies of each).

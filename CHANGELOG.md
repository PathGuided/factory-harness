# Changelog

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [Unreleased]

### Changed
- Runs no longer stop after an hour. Remove `--minutes` from launch commands. Use `--budget` to set a finite spending limit. The harness rejects completed replies with missing or invalid costs.
- Decision requests now wait while stdin stays open. Pass `--decision-wait 30` to keep the previous 30-minute deadline. Without a deadline, the `decision_wait` event reports `"until": null`.
- When a run has used its three reviews and needs another, `reason` now says so, and that a resume does not add reviews. The outcome is still `blocked`.

### Fixed
- The offline demo stopped with an error at the first reminder from Modulator, since 0.2.0. The program itself was not affected.
- With `--test-command`, an abort, a signal or the time limit took effect only after the search for the existing tests, which can take long on a large change. Now it ends the search.

## [0.3.0] - 2026-12-27

### Added
- With `--test-command <command>`, the harness runs the existing test files that name a changed file. The run does not finish while one fails that passed on the starting commit. Off by default. The result has `existing_tests`.

### Fixed
- In a copy of the checkout, Python imported a package that is installed in editable mode from the checkout, not from the copy. So a probe, a check or a subagent could test the wrong files.

## [0.2.0] - 2026-12-26

### Changed
- Modulator is updated to commit `e31e8c69`. Its reminders now arrive in a separate message that starts with `[Modulator]`, not inside a tool result.
- A reviewer is told which commands were killed at their time limit earlier in the run, so that it does not wait for the same ones again.
- A conversation uses at most 250,000 tokens of the model's context window, so it is shortened at 200,000 or earlier. Before, a model with a window of 1,000,000 tokens continued to 800,000.
- With `--steps`, a step continues the conversation of a finished step that it requires, so its subagent does not have to read the same code again.

## [0.1.0] - 2026-12-26

### Added
- `factory-harness run` gives a spec to an OpenRouter model in a clean Git checkout, with Modulator's build rules and finish checks.
- Events on stdout, and commands on stdin to steer, queue work, interrupt and answer.
- Decision requests that wait for an answer, then save the run and exit. The agent also asks when a document that the spec makes binding is missing.
- `factory-harness resume` continues a saved or killed run in the same checkout or in a fresh clone.
- A run that nearly fills the model's context window, or that the provider refuses as too long, is shortened and continues. The spec, your messages and your decisions stay word for word.
- A fresh session reviews a copy of the finished work against the spec before a run can finish. `--review-model` and `--review-provider` choose another model for it. The result has `reviewed`, `reviews`, `review_model`, `findings` and `rejected_findings`.
- With `--subagents <n>`, the agent can give up to `n` parts of the work to subagents that run at the same time in copies of the checkout. Their changes are merged. Off by default.
- With `--witness <model>`, another model tries to prove with small programs that the finished work breaks the spec. The harness runs each one again before the agent sees it, and once more after a repair. Off by default. It takes the place of the review unless `--review-model` is given. The result has `witness`.
- With `--second-look <model>` and `--second-look-provider`, another model reads the task and the diff once, without tools, after the review passes and before the witness check. It names up to three parts of the task to check again. It runs at most once per run, also across a resume. The run can finish if the request fails. Checking the picks uses the agent's remaining budget, time and turns. Off by default. The result has `second_look`.
- With `--steps <plan>`, subagents do the steps of a prepared plan. A step starts as soon as the steps that it requires are merged, and its required checks run on the merged work. `step` events and `status.json` show the state of each step.
- With `--checks <plan>`, the harness runs the commands of a verification plan itself, before the agent starts and when it is done. The run finishes only when all required ones pass on the final files. The result has `checks`.
- `--shell-user` runs the agent's commands as a user who cannot read the API key or the event log.

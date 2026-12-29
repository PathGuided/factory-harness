# Protocol

This page is for programs that start, watch and control runs. The [README](../README.md) shows the common cases.

- **stdout** carries events: one JSON object per line.
- **stdin** accepts commands: one JSON object per line, up to 1 MB. Closing stdin does not stop a run. It only means that no command or answer can arrive, unless `--detached` is set.
- **`control.jsonl`** (with `--detached`) accepts the same one-JSON-object-per-line commands appended to `<run-dir>/control.jsonl`, allowing a run to keep going and accept commands or decision answers after stdin closes or a parent disconnects. On `resume --detached`, reading starts at the current end of `control.jsonl` so earlier commands are not replayed.
- **stderr** has short lines for people. Do not parse them.

If a run cannot start, for example because the checkout has uncommitted changes, stdout stays empty, stderr says why, and the exit code is `2`.

## Events

Every event except `delta` has `seq`, `time` and `type`, and is saved in `events.jsonl`. `seq` counts up by one and continues after a resume. `time` is in milliseconds since 1970. A resumed process prints only new events. Ignore event types and fields that you do not know.

| Type | Fields | When |
| --- | --- | --- |
| `run_start` | `format`, `run_id`, `version`, `engine`, `run_dir`, `cwd`, `start_commit`, `model`, `review_model`, `witness_model`, `second_look_model`, `checks`, `stacks`, `task`, `max_subagents` | Once, as the first event of a run. `max_subagents` is how many subagents the agent may use at once. |
| `continued` | `run_dir`, `messages` | Only in the log of a subagent that does a step: it starts with the conversation of an earlier subagent, whose run folder is `run_dir`. |
| `resume` | `run_id`, `version`, `engine`, `restored`, `max_subagents` | A new process continues the run. `restored` is true in a new checkout. |
| `message` | `message` | A message joined the conversation. It uses Pi's message format. For your messages, `command_id` is the `id` of your command. A reminder from Modulator has the role `user` and lists the tool calls it is about in `message.reminderCalls`. Its `content` is a list of text blocks, and that of your messages is a string. |
| `tool_start` | `call_id`, `tool` | A tool begins. Its result is a `message` with the role `toolResult`. |
| `rules` | `event`, `actions`, `outcomes` | Modulator acted. |
| `snapshot` | `head`, `tree`, `commit`, `bundle`, `sha256`, `in_checkout` | The changed files were saved to `bundle`. `in_checkout` is `false` for merged steps that the checkout does not have yet. |
| `check` | `id`, `when`, `command`, `status`, `exit_code`, `seconds`, `tree`, `output` | The harness ran a [required check](../README.md#required-checks). `when` is `before` for the starting commit, `step` for the merged work of a step, or `finish`. For an [existing test](../README.md#existing-tests), `id` is the file and `when` is `existing`, or `existing-before` for the starting commit. `status` is `passed`, `failed`, `timeout`, or `files-changed` if the checkout changed while it ran. `tree` is the Git tree of the files that it ran on. |
| `step` | `step`, `name`, `status`, `reason`, `attempt`, `subagent` | A [step](../README.md#steps) of the plan changed. See [status of the steps](#status-of-the-steps). With `waiting` it also has `waits_for`, and with `done` the `report` of the subagent and the `commit` with the merged work. |
| `steps_applied` | | The checkout has the merged steps now. |
| `steps_end` | | The main agent has the work now. |
| `review_start` | `number`, `model` | A reviewer starts on a copy of the work. |
| `review` | `number`, `event` | Something happened in the review. `event` is a `message`, `tool_start`, `rules`, `retry`, `compaction` or `warning` event of the reviewer, without `seq` and `time`. |
| `review_end` | `number`, `verdict`, `summary`, `findings`, `error`, `cost_usd` | `verdict` is `pass`, `needs-fix`, `failed` or `cancelled`. `error` says why a review failed or was interrupted. |
| `witness` | `phase`, `model`, `outcome`, `reason`, `probes` | A [witness](../README.md#witness-check) ended its `search`, or its probes ran once more (`repeat`). `outcome` is `none`, `passed`, `failing` or `skipped`. A probe has its `code`, and `run` with the `status`, exit `code` and `output`. |
| `second_look` | `model`, `status`, `reason`, `picks`, `cost_usd` | A [second look](../README.md#second-look) ended. `status` is `delivered`, `skipped` or `failed`. `reason` is `null` when delivered. |
| `subagent_start` | `number`, `title`, `run_dir`, `files`, `budget_usd` | A subagent starts a part of the work. A witness has the title `Witness` and a `model`. `files` is `layer` or `copy`. Its events are in `events.jsonl` in its own `run_dir`. |
| `subagent_end` | `number`, `outcome`, `reason`, `turns`, `cost_usd`, `changes` | A subagent ended. `changes` says in words what happened to its changes. |
| `decision_request` | `request_id`, `call_id`, `request` | The agent needs a decision. |
| `decision_wait` | `request_id`, `until` | Everything is saved. An answer on stdin is accepted until `until` (`null` when waiting indefinitely). |
| `decision_answer` | `request_id`, `answer` | An answer was accepted. |
| `decision_returned` | `request` | A request named no missing authority, so the agent decides itself. |
| `command` | `command`, `id`, `message`, `queued` | A `steer`, `follow_up` or `abort` was saved. |
| `response` | `command`, `id`, `success`, `error` | The reply to a command. |
| `retry` | `attempt`, `reason`, `wait_ms` | A model request failed and will be repeated. |
| `compaction` | `reason`, `shortened`, `tokens_before`, `tokens_after`, `steps`, `left_out`, `note`, `cost_usd`, `inserted`, `kept` | The conversation was shortened. `reason` is `threshold`, or `refused` when the provider said it was too long. The model now sees the first message, then `inserted`, then the last `kept` messages. The token counts are estimates. When nothing could go, `shortened` is false. |
| `warning` | `message` | Something needs attention, but the run continues. |
| `run_end` | `result` | The last event of a process. |
| `delta` | `kind`, `text` | A piece of `text` or `reasoning` as the model writes it. Not saved. A slow listener misses some, but never misses other events. A reviewer's text appears only in `review` events. |

## Commands

Each command can have an `id` of any JSON type. The harness answers with a `response` event that repeats it.

| Type | Fields | Effect |
| --- | --- | --- |
| `steer` | `message` | Delivered before the next model request. A running command finishes first. |
| `follow_up` | `message` | Delivered when the agent finishes and its checks pass. One at a time, in order. |
| `abort` | `message` (optional) | Closes the model request or kills the running command. With `message`, the run continues from it. Without, the run ends as `cancelled`. |
| `answer` | `request_id`, `choice`, `text`, `by` | Answers the open request. |
| `get_state` | | The response has `state`: `status`, `request_id`, `turns`, `cost_usd`, `context_tokens` and `queued`. |

During a review, `steer` waits until the review ends, and then goes to the agent. `abort` with a `message` stops the review, and the agent continues from the message. The same holds while a [second look](../README.md#second-look) is in flight. While [steps](../README.md#steps) run, `steer` waits until they are merged. `abort` with a `message` starts the unfinished ones again, and their subagents see the message. `status` is `working`, `reviewing` or `waiting-for-decision`.

`steer`, `follow_up` and `abort` messages become part of the task, so finish checks see them as requirements.

`SIGTERM`, `SIGINT` and `SIGHUP` save the run and end it as `cancelled`. With `--detached`, `SIGHUP` is ignored while `SIGTERM` and `SIGINT` still save and cancel the run. Allow a few seconds before you kill the process.

## Answers

```json
{ "type": "answer", "request_id": "<from the request>", "choice": 1, "text": "Optional note", "by": "Sam" }
```

- `request_id` must match the open request, so a late answer cannot settle a different question.
- `choice` is the number of an entry in the request's `alternatives`. The first is `1`.
- Give `choice`, `text` or both. `by` is optional and is shown to the agent.
- A request accepts one answer.

`resume --answer <file>` takes the same object. `type` is not needed there.

The request itself follows [Decision Requests](https://github.com/PathGuided/decision-requests), version 1. Its `headline`, `situation`, `question`, `recommendation` and `alternatives` are written for a reader who has not seen the work.

## Result

`run_end` holds one `result`:

| Field | Meaning |
| --- | --- |
| `outcome`, `reason` | How the process ended. See the [exit codes](../README.md#exit-codes). |
| `report` | The agent's last report. It is the agent's own claim. |
| `reviewed` | `true` when the run finished and a reviewer passed exactly these changes against the full task. |
| `subagents` | How many subagents the run started, including a witness. |
| `reviews`, `review_model` | How many reviews the run started, and with which model. The model is `null` if a witness takes the place of the review. |
| `checks` | `null` without `--checks`. Otherwise every gate of the plan with `id`, `title`, `command`, `status`, `reason`, `exit_code`, `seconds` and `before`. `status` is `passed`, `failed`, `timeout` or `files-changed` for these files, `stale` if the files changed after the last result, or `not-run`. `before` is the status on the starting commit. |
| `existing_tests` | `null` without `--test-command`. Otherwise `command` and the lists of test files `passed`, `broken`, `failed_before`, `not_run` and `deleted`, from the last time that the agent was done. |
| `steps` | `null` without `--steps`. Otherwise every step with `step`, `name`, `status`, `reason` and `attempts`. |
| `witness` | `null` without `--witness`. Otherwise `model`, `outcome` (`none`, `passed`, `failing` or `skipped`), `reason` and `probes`. A probe has `summary`, `requirement`, `command` and the `status` of its last run: `passed`, `failed`, `timeout` or `probe-invalid`. `none` and `passed` are for exactly these files. A failed probe stays in the list until it passes, also after a later search. |
| `second_look` | `null` without `--second-look` or if it did not happen in this process. Otherwise `model`, `status` (`delivered`, `skipped` or `failed`), `reason`, `picks` and `cost_usd`. |
| `findings`, `rejected_findings` | The findings of the last review in this process, and the ones that the agent rejected. A finding has `severity`, `summary`, `path`, `line` and `evidence`. A rejection has the `number` of the finding and the `requirement` that its fix would break. |
| `turns`, `cost_usd`, `usage` | For this process only. The cost and usage include reviews and subagents, and `turns` does not. `--budget` applies to this process alone. The cost is what OpenRouter reported. An interrupted request can cost more than is shown. |
| `total_cost_usd` | The cost of all processes of this run so far, including reviews, notes for long runs, second looks and subagents. The cost of a killed process counts as far as the log knows it. On a run that was never resumed it equals `cost_usd`. |
| `run_id`, `run_dir`, `model`, `start_commit` | Identify the run. |
| `snapshot` | The commit that holds the saved files, on top of the checkout's `HEAD`. |
| `resumable` | `false` when the files could not be saved. The checkout is then the only copy. |
| `undelivered` | Messages that the agent did not receive. A resume delivers them. |
| `decision` | The open request, when the outcome is `needs-decision`. |
| `unrestored_checks` | After a resume: rules that no longer know what happened before it. |

If the process was killed, there is no `run_end`. The run can still be resumed.

## Status of the steps

With `--steps`, the `status` of a step is one of these:

| Status | Meaning |
| --- | --- |
| `waiting` | It needs other steps first. |
| `ready` | It can start when a place is free, or when the run is resumed. `reason` says why it stopped before. |
| `working` | A subagent does it. After `steps_end`, the main agent does it. |
| `merging`, `checking` | Its changes are merged, then its required checks run. |
| `repairing` | Another subagent repairs what `reason` says. |
| `done` | It is merged, and its checks pass. |
| `failed` | Its work was not good enough three times. The main agent does it at the end. |
| `skipped` | It needs a step that failed. The main agent does it at the end. |

`status.json` in the run folder has the same information for programs that only want the current state. It is replaced as a whole, so a reader never sees half a file. It is written after each change and at least every 10 seconds.

| Field | Content |
| --- | --- |
| `run_id`, `total_cost_usd` | As in the result. It includes what running subagents have spent. |
| `time` | When the file was written, in milliseconds. If it is old, the run has stopped. |
| `outcome` | `null` while the run works, then the outcome of the run. |
| `slots` | How many steps can run at once (`total`), and how many more could run now (`free`). |
| `steps` | Every step with `step`, `name`, `status`, `reason`, `attempt` and `requires`. While it runs, `last_activity` is the time of the last reply or tool call. |

A `reason` can have parts of files and the output of checks.

## Run folder

| File | Content |
| --- | --- |
| `events.jsonl` | The complete record. Resume reads nothing else except the bundle it names, and the logs of subagents that were running when the process died, for their cost. |
| `control.jsonl` | With `--detached`, append-only JSONL command channel watched by the running harness (`steer`, `follow_up`, `abort`, `answer`, `get_state`). |
| `files-<commit>.bundle` | A Git bundle with the changed files. Only the newest is kept. |
| `status.json` | With `--steps`, the [current state](#status-of-the-steps) for other programs. Resume does not read it. |
| `review-<number>/` | The reviewer's copy of the checkout while a review runs. With `--shell-user`, the copy and its scratch files live under a temporary directory in `/tmp` so the run folder can stay private. |
| `subagents/<number>/` | The run folder of a subagent, with the same files as this one. `<number>.md` beside it has its instructions. |
| `workbench/` | Builder probes and baselines that persist across compaction and resume. File tools use the absolute path. Bash exposes it as `WORKBENCH` and `MODULATOR_WORKBENCH`. With `--shell-user`, existing parent directories must allow traversal for the workbench to be available. |
| `scratch/` | Long outputs that Modulator stored for the agent. After a move to another machine, the agent may refer to a path that no longer exists. |

If a subagent cannot save its final files, or is killed, its changes are left out. The `subagent_end` event gives the location of its files in `changes`. Recover them before removing that folder. From a layer, it holds only what the subagent changed, and a deleted file appears as a device file. If the shell user cannot reach the run folder, the files are in the container’s temporary directory and last only as long as the container.

The folder contains your source code, the task and everything the agent read. It never contains the API key, unless the agent printed it from somewhere else.

One process can use a run folder at a time. On a network file system, this protection depends on its support for file locks.

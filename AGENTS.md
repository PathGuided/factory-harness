# Working on Factory Harness

Keep it small. It runs one agent on one task. Scheduling, containers and pull requests belong to the program that starts it.

## Checks

```sh
cargo test
cargo clippy --all-targets
cargo fmt --check
```

- `tests/runs.rs` starts the real program against a scripted OpenRouter server. Add a case there when a change affects how runs behave.
- Test on Linux as well as macOS. The harness is made for Linux containers.
- Tests must not make paid requests or use a key from the machine.
- There is no CI. Get explicit approval before you add workflows, scheduled jobs or required checks.

## Update the built-in Modulator

`engine/modulator.mjs`, `engine/assets.json`, `engine/decision-request.schema.json` and `engine/versions.json` are generated. Do not edit them. With [Bun](https://bun.sh) and Node.js installed:

```sh
scripts/update-engine.sh ../modulator ../decision-requests
cargo test
```

The script uses the last commit of each checkout. Set `MODULATOR_REVISION` to use another one.

- If Modulator imports something new from Node, the engine does not load. Add it to `engine/shims/`.
- `rules_decide_the_same_as_in_node` compares the rules with Node. When it fails, fix the shim, not the test. To compare a longer session, set `ENGINE_TRACE` to a JSON file with the steps. The test shows the format.

## Compatibility

Runs can be resumed by a newer version. When you change what an event means, keep reading the old form, or raise `FORMAT` in `src/saved.rs` so that old runs are refused with a clear message.

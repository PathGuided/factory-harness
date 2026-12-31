# Process Sandboxing (`--sandbox-profile`)

`factory-harness` supports wrapping every model-controlled tool execution and helper command in a macOS Seatbelt (`.sb`) sandbox profile via `--sandbox-profile <PATH>` on `run` and `resume`.

## How It Works

Every command executed on behalf of a run — `bash`, `file-tool` (`read`, `edit`, `write`), verification checks, existing-test probes, Git workspace helpers, QuickJS/Modulator host commands, and `in-shell` — is spawned through `process::Identity::command_in_group` (`src/process.rs`).

When `--sandbox-profile <PATH>` is supplied:

1. **Fail-closed validation (`Identity::with_sandbox_profile`):**
   - On macOS, verifies `/usr/bin/sandbox-exec` exists and `<PATH>` is a non-empty regular file, then canonicalizes its path.
   - On non-macOS platforms, exits with an error rather than silently running unsandboxed.
2. **Per-command wrapping (no Seatbelt nesting):**
   - `Identity::command_in_group` invokes `/usr/bin/sandbox-exec -f <profile> -- <program> <args...>` while preserving `env_clear()`, credential stripping (`*KEY`, `*TOKEN`, `*SECRET`, `*PASSWORD`, `*CREDENTIALS`, `GIT_*`), process-group isolation, and timeouts.
   - Because Seatbelt wraps child tool commands rather than the outer `factory-harness` process, the trusted Rust coordinator retains access to `<run-dir>` (`events.jsonl`, `control.jsonl`), can authenticate to a local inference proxy via `FACTORY_OPENROUTER_URL`, and can propagate `--sandbox-profile` cleanly to subagents without hitting macOS's prohibition on nested `sandbox-exec` calls.
3. **Subagent and witness propagation:**
   - `subagents.rs` and `witness.rs` automatically forward `--sandbox-profile <PATH>` to child `factory-harness` and `in-shell` invocations.

## Required Writable Paths in a Profile

A Seatbelt profile used with `factory-harness` should grant `file-write*` only to:

- The canonicalized checkout directory (`<checkout>`)
- `<run-dir>/workbench` (builder workbench)
- `<run-dir>/scratch` (subagent copies and witness probes)
- The run's `TMPDIR` (and optional redirected build caches such as `MIX_HOME`, `HEX_HOME`, `CARGO_HOME`, `npm_config_cache`)
- `/dev/null`, `/dev/tty`, and `/dev/dtracehelper`

Do **not** grant write access to `<run-dir>` itself so sandboxed commands cannot tamper with `events.jsonl`, `control.jsonl`, or the `.sb` profile file.

## Pairing With an Inference Proxy

`factory-harness` reads `FACTORY_OPENROUTER_URL` (`src/openrouter.rs`, defaulting to `https://openrouter.ai/api/v1`) and authenticates with `OPENROUTER_API_KEY`. Pointing `FACTORY_OPENROUTER_URL` at a host-side or cloud credential-injecting proxy and passing a short-lived opaque lease token in `OPENROUTER_API_KEY` ensures raw provider keys never enter `factory-harness` or its child processes.

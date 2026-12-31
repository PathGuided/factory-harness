# Process Sandboxing (`--sandbox-profile` & `--sandbox-bwrap`)

`factory-harness` supports wrapping every model-controlled tool execution and helper command in an OS-native process sandbox without requiring Docker Desktop or a VM:

- **macOS:** `--sandbox-profile <PATH>` (Seatbelt `.sb` profile via `/usr/bin/sandbox-exec`)
- **Linux:** `--sandbox-bwrap <PATH>` (validated JSON specification via `/usr/bin/bwrap`)

Both flags are accepted on `run` and `resume` (mutually exclusive; each fails closed on unsupported platforms).

## How It Works

Every command executed on behalf of a run — `bash`, `file-tool` (`read`, `edit`, `write`), verification checks, existing-test probes, Git workspace helpers, QuickJS/Modulator host commands, and `in-shell` — is spawned through `process::Identity::command_in_group` (`src/process.rs`).

1. **Fail-closed validation (`Identity::with_sandbox_profile` / `Identity::with_sandbox_bwrap`):**
   - Verifies the OS binary (`/usr/bin/sandbox-exec` on macOS, `/usr/bin/bwrap` on Linux) and validates the non-empty config file before starting the run.
   - Exits with an error on mismatched OSes rather than silently running unsandboxed.
2. **Per-command wrapping (no Seatbelt nesting):**
   - Wraps child tool processes rather than the outer `factory-harness` coordinator, preserving `env_clear()`, credential stripping (`*KEY`, `*TOKEN`, `*SECRET`, `*PASSWORD`, `*CREDENTIALS`, `GIT_*`, and `FACTORY_OPENROUTER_URL`), process-group isolation, and timeouts.
   - Keeps the trusted Rust coordinator able to manage `<run-dir>` (`events.jsonl`, `control.jsonl`), call a host or cloud inference proxy via `FACTORY_OPENROUTER_URL`, and forward the sandbox flag cleanly to subagents and witnesses.
3. **Sandboxed temporary review/subagent copies:**
   - When a sandbox is active (`identity.sandbox.is_some()`), `place_for_copies()` creates temporary review and subagent copies inside `TMPDIR` (`std::env::temp_dir()`) instead of inside `<run-dir>`. That keeps `<run-dir>` root (`events.jsonl`, `control.jsonl`) completely write-protected from sandboxed child processes.

## Linux `bubblewrap` JSON Schema (`--sandbox-bwrap`)

```json
{
  "version": 1,
  "home": "/home/developer",
  "unshare_net": false,
  "writable_paths": [
    "/path/to/checkout",
    "/path/to/run/workbench",
    "/path/to/run/scratch",
    "/path/to/run.sandbox/tmp",
    "/path/to/cache"
  ],
  "readonly_paths": []
}
```

Every path must be absolute. `factory-harness` mounts `/` read-only, mounts an empty `tmpfs` over `home` (hiding `~/.ssh`, `~/.aws`, `~/.pi`, credentials, etc.), bind-mounts `readonly_paths` read-only and `writable_paths` read-write, adds `--unshare-net` when `unshare_net` is `true`, and sets `--die-with-parent`.

The optional `unshare_net` field defaults to `false` and must be a boolean when supplied. Writable paths that do not exist yet are skipped for that command. This lets the first Git checks run before the harness creates the workbench and scratch directories. Set `TMPDIR` to an existing writable directory in the sandbox. If you use `--shell-user`, that user must also be able to traverse it.

## Required Writable Paths in a Seatbelt Profile (`--sandbox-profile`)

Grant `file-write*` only to:
- The canonicalized checkout directory (`<checkout>`)
- `<run-dir>/workbench` and `<run-dir>/scratch`
- The run's `TMPDIR` (e.g., `<run-dir>.sandbox/tmp`, also used for isolated review/subagent copies)
- Optional redirected build caches (`MIX_HOME`, `HEX_HOME`, `CARGO_HOME`, `npm_config_cache`)
- `/dev/null`, `/dev/tty`, and `/dev/dtracehelper`

Do **not** grant write access to `<run-dir>` itself so sandboxed commands cannot tamper with `events.jsonl` or `control.jsonl`.

## Pairing With an Inference Proxy & Scoped Workspace Secrets

`factory-harness` reads `FACTORY_OPENROUTER_URL` (`src/openrouter.rs`, defaulting to `https://openrouter.ai/api/v1`) and authenticates with `OPENROUTER_API_KEY`. Pointing `FACTORY_OPENROUTER_URL` at a host-side or cloud credential-injecting proxy and passing a short-lived opaque lease token in `OPENROUTER_API_KEY` ensures raw provider keys never enter `factory-harness`, and `process.rs` strips both `OPENROUTER_API_KEY` and `FACTORY_OPENROUTER_URL` from all child tool environments.

To expose a specifically opted-in test/workspace secret whose name ends in `KEY`, `TOKEN`, `SECRET`, `PASSWORD`, or `CREDENTIALS` to tool commands without relaxing ambient host stripping, pass `--allow-env <NAME>` (repeatable). `OPENROUTER_API_KEY`, `FACTORY_OPENROUTER_URL`, and `GIT_*` remain unconditionally blocked even if passed to `--allow-env`.

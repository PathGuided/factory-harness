//! Optional, read-only search for a single run. Only the launcher chooses the
//! reader, workspace and repository. No credentials are saved for resume.
use crate::process::Identity;
use crate::tools::{self, failed, Outcome};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

struct Reader {
    bun: String,
    cli: PathBuf,
    repo: String,
    url: String,
    workspace: String,
    token: String,
}

static READER: OnceLock<Reader> = OnceLock::new();
const UNAVAILABLE: &str = "Local search is unavailable. Inspect the checkout directly.";

/// Take the reader environment before threads, Git or subagents are started.
pub fn init(enabled: bool) {
    let take = |name| {
        let value = std::env::var(name).unwrap_or_default();
        std::env::remove_var(name);
        value
    };
    let reader = Reader {
        bun: take("FACTORY_SEARCH_BUN"),
        cli: take("FACTORY_SEARCH_CLI").into(),
        repo: take("FACTORY_SEARCH_REPO"),
        url: take("PATHGUIDED_SEARCH_URL"),
        workspace: take("PATHGUIDED_SEARCH_LOCAL_WORKSPACE"),
        token: take("PATHGUIDED_SEARCH_TOKEN"),
    };
    let port = reader.url.strip_prefix("http://127.0.0.1:").and_then(|port| port.parse::<u16>().ok());
    if enabled
        && port.is_some_and(|p| p != 0)
        && [Path::new(&reader.bun), &reader.cli].iter().all(|p| p.is_absolute() && p.is_file())
        && !reader.repo.is_empty()
        && !reader.workspace.is_empty()
        && !reader.token.is_empty()
    {
        let _ = READER.set(reader);
    }
}

pub fn enabled() -> bool {
    READER.get().is_some()
}

pub async fn query(identity: Identity, root: PathBuf, input: &Value) -> Outcome {
    let Some(reader) = READER.get() else { return failed(UNAVAILABLE) };
    let query = input["query"].as_str().unwrap_or("");
    let collection = input["collection"].as_str().unwrap_or("");
    if !matches!(collection, "code" | "architecture" | "workspace_docs")
        || query.trim().is_empty()
        || query.len() > 8192
        || query.contains('\0')
        || input.as_object().is_none_or(|obj| obj.len() != 2)
    {
        return failed("Supply only a collection and a non-empty query of at most 8192 bytes.");
    }

    let mut command = identity.command(&reader.bun);
    command
        .env_clear()
        .env("PATHGUIDED_SEARCH_URL", &reader.url)
        .env("PATHGUIDED_SEARCH_LOCAL_WORKSPACE", &reader.workspace)
        .env("PATHGUIDED_SEARCH_TOKEN", &reader.token)
        .current_dir(reader.cli.parent().expect("absolute file path"))
        .args(["--no-install", "--no-env-file", "--config=/dev/null"])
        .arg(&reader.cli)
        .arg(if collection == "code" { "code_search" } else { "document_search" })
        .args(["--workspace", "local"]);
    if collection != "code" {
        command.args(["--collection", collection]);
    }
    if collection != "workspace_docs" {
        command.args(["--repo-id", &reader.repo]);
    }
    command.args(["--query", query]);
    let run = tools::capture(command, 15).await;
    // Never forward diagnostics, raw snippets or malformed output to the model or event log.
    if run.exit_code != Some(0) || run.truncated || run.text.contains(&reader.token) {
        return failed(UNAVAILABLE);
    }
    let Ok(response) = serde_json::from_str::<Value>(&run.text) else { return failed(UNAVAILABLE) };
    let Some(hits) = response["hits"].as_array() else { return failed(UNAVAILABLE) };
    let corpus = if collection == "workspace_docs" { collection.into() } else { format!("{collection}~{}~main", reader.repo) };
    if response["status"] != "ok"
        || response["workspace_id"] != reader.workspace
        || !matches!(response["served_mode"].as_str(), Some("hybrid" | "bm25"))
        || !matches!(response["freshness"].as_str(), Some("fresh" | "stale" | "partial" | "unknown"))
        || hits.len() > 5
        || hits.iter().any(|hit| hit["corpus_id"] != corpus)
    {
        return failed(UNAVAILABLE);
    }
    let hits: Vec<_> = hits.iter().filter_map(|hit| verify(&root, &reader.repo, collection, hit)).collect();
    let result = json!({"served_mode": response["served_mode"], "freshness": response["freshness"], "hits": hits});
    Outcome { text: result.to_string(), is_error: false }
}

// Index paths are relative to the launcher's checkout, not necessarily this
// worktree or the reviewer's copy. Only matching file hashes confirm line ranges.
fn verify(root: &Path, repo: &str, collection: &str, hit: &Value) -> Option<Value> {
    let indexed = hit["path"].as_str()?;
    if indexed.contains('\\')
        || indexed.chars().any(char::is_control)
        || indexed.split('/').any(|part| matches!(part, "" | "." | ".." | ".git"))
    {
        return None;
    }
    let path = match collection {
        "architecture" => indexed.strip_prefix("analysis/")?.to_owned(),
        "workspace_docs" => {
            let (kind, rest) = indexed.split_once('/')?;
            let (alias, file) = rest.split_once('/')?;
            if alias != repo || alias == "threads" {
                return Some(json!({"path": indexed, "checkout": "outside_checkout"}));
            }
            format!("{kind}/{file}")
        }
        _ => indexed.to_owned(),
    };
    let digest = tools::search_hash(root, &root.join(&path)).ok();
    if digest.is_none_or(|hash| hit["content_hash"] != hash) {
        return Some(json!({"path": path, "checkout": "changed_or_unavailable"}));
    }
    Some(json!({"path": path, "checkout": "verified", "start_line": hit["start_line"].as_u64()?, "end_line": hit["end_line"].as_u64()?}))
}

//! An offline demonstration. A script stands in for the model, so it needs no API
//! key and costs nothing. Everything else is the real harness.
//! Run it with `cargo run --example demo` after `cargo build`.
#[path = "../tests/support/mod.rs"]
mod support;

use serde_json::{json, Value};
use std::path::Path;
use support::*;

fn main() {
    let root = std::env::temp_dir().join(format!("factory-harness-demo-{}", std::process::id()));
    std::fs::create_dir(&root).expect("a new folder");
    demo(&root);
    println!("\nThe clone, the event log and the answer are in {}", root.display());
}

/// Returns the result of the last run.
fn demo(root: &Path) -> Value {
    let mut project = Project::new(root);
    project.review = true;
    project.use_go();

    let provider = Provider::new(vec![
        call("write", json!({ "path": "greeting.go", "content": "package greeting\n\nconst Text = \"goodbye\"\n" })),
        Reply::Text("The greeting is changed."),
        bash("go test ./..."),
        call("request_decision", decision()),
        bash("go test ./..."),
        Reply::Text("The greeting says goodbye and the tests pass. The 40 stored greetings are kept, as you decided."),
        bash("go test ./... && git diff --stat"),
        verdict(&[]),
    ]);

    println!("Part 1. The agent works, then needs a decision that nobody answers.\n");
    let mut run = project.run(&provider, &["--stack", "go", "--decision-wait", "0.03"]);
    let result = follow(&mut run);
    let id = &result["decision"]["request_id"];

    println!("\nPart 2. Days later, the answer arrives. The run continues in a fresh clone.\n");
    let clone = project.clone_checkout("clone");
    std::fs::write(root.join("answer.json"), json!({ "request_id": id, "choice": 1, "by": "Sam" }).to_string()).unwrap();
    let mut run = project.resume(&provider, &clone, &["--answer", root.join("answer.json").to_str().unwrap()]);
    follow(&mut run)
}

// cargo test --example demo
#[test]
fn the_demo_reads_every_event_until_the_run_finishes() {
    let root = tempfile::tempdir().unwrap();
    assert_eq!(demo(root.path())["outcome"], "finished");
}

/// Print the events of one process as lines for a person.
fn follow(run: &mut Run) -> Value {
    loop {
        let event = run.until(|event| event["type"] != "delta");
        let line = match event["type"].as_str().unwrap() {
            "message" => message(&event["message"]),
            "review_start" => Some("harness   A fresh session reviews a copy of the work.".into()),
            "review" => message(&event["event"]["message"]).map(|line| line.replace("agent ", "review")),
            "review_end" => Some(format!("harness   Verdict: {}", event["verdict"].as_str().unwrap())),
            "decision_wait" => Some("harness   Saved everything. Waiting for an answer.".into()),
            "run_end" => {
                let result = event["result"].clone();
                println!("harness   Ended: {}", result["outcome"].as_str().unwrap());
                run.child.wait().unwrap();
                return result;
            }
            _ => None,
        };
        if let Some(line) = line {
            println!("{line}");
        }
    }
}

fn message(message: &Value) -> Option<String> {
    if message.is_null() {
        return None;
    }
    let first = |text: &str| text.lines().next().unwrap_or("").chars().take(150).collect::<String>();
    match message["role"].as_str().unwrap() {
        "user" => {
            // A reminder from Modulator is a list of text blocks.
            let content = &message["content"];
            let text = content.as_str().or(content[0]["text"].as_str()).unwrap();
            Some(format!("to agent  {}", first(text)))
        }
        "assistant" => message["content"].as_array().unwrap().iter().find_map(|block| match block["type"].as_str().unwrap() {
            "text" => Some(format!("agent     {}", first(block["text"].as_str().unwrap()))),
            "toolCall" if block["name"] == "request_decision" => {
                Some(format!("agent     Asks: {}", block["arguments"]["headline"].as_str().unwrap()))
            }
            "toolCall" => Some(format!(
                "agent     Uses {}: {}",
                block["name"].as_str().unwrap(),
                block["arguments"]["command"].as_str().or(block["arguments"]["path"].as_str()).unwrap_or("")
            )),
            _ => None,
        }),
        _ if message["toolName"] == "request_decision" => {
            Some(format!("to agent  {}", first(message["content"][0]["text"].as_str().unwrap())))
        }
        _ => None,
    }
}

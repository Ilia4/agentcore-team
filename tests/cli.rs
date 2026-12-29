use serde_json::Value;
use std::{
    path::Path,
    process::{Command, Output},
};

fn run(database: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_agentcore-team"))
        .arg("--db")
        .arg(database)
        .args(args)
        .output()
        .unwrap()
}

fn json(database: &Path, args: &[&str]) -> Value {
    let output = run(database, args);
    assert!(
        output.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn cli_persists_a_complete_workflow_across_processes() {
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("доска.sqlite3");
    assert_eq!(json(&database, &["project", "create", "Demo"])["id"], 1);
    assert_eq!(json(&database, &["project", "list"])[0]["name"], "Demo");
    assert_eq!(
        json(
            &database,
            &[
                "task",
                "create",
                "1",
                "Подготовить API",
                "--profile",
                "planner",
                "--priority",
                "-2",
                "--acceptance",
                "Тесты проходят"
            ]
        )["id"],
        1
    );
    assert_eq!(
        json(&database, &["task", "create", "1", "Review API"])["id"],
        2
    );
    json(&database, &["task", "depend", "2", "1"]);
    json(&database, &["task", "confirm", "2"]);
    assert_eq!(json(&database, &["task", "show", "2"])["status"], "planned");
    assert!(json(&database, &["task", "claim", "1", "--agent", "qwen"]).is_null());
    json(&database, &["task", "confirm", "1"]);
    assert_eq!(
        json(&database, &["task", "claim", "1", "--agent", "qwen"])["generation"],
        1
    );
    let rejected = run(
        &database,
        &[
            "task",
            "submit",
            "1",
            "--attempt",
            "1",
            "--agent",
            "other",
            "--report",
            "stale",
        ],
    );
    assert!(!rejected.status.success());
    assert!(rejected.stdout.is_empty());
    json(
        &database,
        &[
            "task",
            "submit",
            "1",
            "--attempt",
            "1",
            "--agent",
            "qwen",
            "--report",
            "done",
        ],
    );
    json(
        &database,
        &[
            "task",
            "review",
            "1",
            "--attempt",
            "1",
            "--decision",
            "approve",
        ],
    );
    let list = json(&database, &["task", "list", "1"]);
    assert_eq!(list[0]["status"], "ready");
    assert_eq!(list[1]["status"], "completed");
    assert_eq!(list[1]["profile"], "planner");
    assert_eq!(
        json(&database, &["task", "history", "1", "--limit", "2"])
            .as_array()
            .unwrap()
            .len(),
        2
    );
    json(
        &database,
        &["task", "cancel", "2", "--reason", "superseded"],
    );
    assert_eq!(
        json(&database, &["task", "show", "2"])["status"],
        "cancelled"
    );
    json(&database, &["task", "create", "1", "Unapproved"]);
    json(
        &database,
        &["task", "reject", "3", "--reason", "not needed"],
    );
    assert_eq!(
        json(&database, &["task", "show", "3"])["status"],
        "rejected"
    );
}

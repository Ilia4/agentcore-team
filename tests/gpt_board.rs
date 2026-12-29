use agentcore_team::{Board, plan::Plan};
use serde_json::{Value, json};

fn task(key: &str, dependencies: &[&str]) -> Value {
    json!({"key":key,"title":key,"description":"Synthetic task","difficulty":"easy",
        "paths":["src/lib.rs"],"acceptance":["Expected result"],"depends_on":dependencies})
}

#[test]
fn malformed_plans_are_rejected() {
    assert!(Plan::parse("{}").is_err());
    assert!(Plan::parse(r#"{"tasks":[]}"#).is_err());
    for tasks in [
        vec![task("a", &["missing"])],
        vec![task("a", &["a"])],
        vec![task("a", &["b"]), task("b", &["a"])],
        vec![task("a", &[]), task("a", &[])],
        vec![task("a", &[]), task("b", &["a", "a"])],
    ] {
        assert!(Plan::parse(&json!({"tasks":tasks}).to_string()).is_err());
    }
    for path in [
        "../x", "C:/x", "a/../x", "a/./b", "/x", "NUL.txt", "a/COM1", "a\\b", "a/*", " ",
    ] {
        let mut row = task("a", &[]);
        row["paths"] = json!([path]);
        assert!(
            Plan::parse(&json!({"tasks":[row]}).to_string()).is_err(),
            "{path}"
        );
    }
    let mut row = task("a", &[]);
    row["acceptance"] = json!([" "]);
    assert!(Plan::parse(&json!({"tasks":[row]}).to_string()).is_err());
}

#[test]
fn invalid_plan_import_is_atomic_and_valid_import_is_idempotent() {
    let mut board = Board::open(":memory:").unwrap();
    let project = board.create_project("test").unwrap().id;
    let id = board.gpt_start(project, "test", "plan", None).unwrap();
    let invalid = json!({"tasks":[task("a",&[]),task("b",&["missing"])]});
    board
        .gpt_finish(id, "completed", Some(&invalid.to_string()), &Value::Null)
        .unwrap();
    assert!(board.gpt_import(id).is_err());
    assert!(board.tasks(project, 10).unwrap().is_empty());
    let id = board.gpt_start(project, "test", "plan", None).unwrap();
    let valid = json!({"tasks":[task("b",&["a"]),task("a",&[])]});
    board
        .gpt_finish(id, "completed", Some(&valid.to_string()), &Value::Null)
        .unwrap();
    let ids = board.gpt_import(id).unwrap();
    assert_eq!(board.gpt_import(id).unwrap(), ids);
    assert_eq!(board.task(ids[0]).unwrap().dependencies, vec![ids[1]]);
    assert_eq!(
        board.task(ids[0]).unwrap().task.status,
        "awaiting_confirmation"
    );
    assert_eq!(board.tasks(project, 10).unwrap().len(), 2);
}

#[test]
fn migration_preserves_qwen_and_session_cancel_wins_commit_race() {
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("old.sqlite3");
    let db = rusqlite::Connection::open(&file).unwrap();
    db.execute_batch(include_str!("../migrations/001_core.sql"))
        .unwrap();
    db.execute_batch(include_str!("../migrations/002_qwen.sql"))
        .unwrap();
    db.execute_batch("PRAGMA user_version=2; INSERT INTO projects(name) VALUES ('old');")
        .unwrap();
    drop(db);
    let mut board = Board::open(&file).unwrap();
    assert_eq!(board.projects().unwrap()[0].name, "old");
    let id = board.gpt_start(1, "test", "text", None).unwrap();
    board.gpt_thread(id, "stored-id").unwrap();
    board
        .gpt_finish(id, "completed", Some("marker"), &Value::Null)
        .unwrap();
    drop(board);
    let mut board = Board::open(&file).unwrap();
    assert!(board.gpt_start(1, "other", "text", Some(id)).is_err());
    let resumed = board.gpt_start(1, "test", "text", Some(id)).unwrap();
    assert!(board.gpt_start(1, "test", "text", Some(id)).is_err());
    assert!(board.gpt_thread(resumed, "different-id").is_err());
    board.gpt_cancel(resumed).unwrap();
    let result = board
        .gpt_finish(resumed, "completed", Some("late"), &Value::Null)
        .unwrap();
    assert_eq!(result.status, "cancelled");
    assert_eq!(result.thread_id.as_deref(), Some("stored-id"));
    assert!(result.result.is_none());
}

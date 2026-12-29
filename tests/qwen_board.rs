#![cfg(windows)]

use agentcore_team::{Board, NewTask};
use rusqlite::Connection;

#[test]
fn migrates_m01_and_persists_attempt_session_and_cancellation() {
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("board.sqlite3");
    let old = Connection::open(&db).unwrap();
    old.execute_batch(include_str!("../migrations/001_core.sql"))
        .unwrap();
    old.execute_batch("PRAGMA user_version=1; INSERT INTO projects (name) VALUES ('old');")
        .unwrap();
    drop(old);
    let mut board = Board::open(&db).unwrap();
    assert_eq!(board.projects().unwrap()[0].name, "old");
    let task = board
        .create_task(NewTask {
            project_id: 1,
            title: "test",
            description: "",
            requirements: "",
            acceptance: "",
            priority: 0,
            difficulty: "easy",
            profile: "analyzer",
            assignee: None,
            max_attempts: 2,
            paths: &[],
        })
        .unwrap();
    board.confirm(task).unwrap();
    let attempt = board
        .qwen_claim(1, task, "analyzer", "qwen4-35b", 20)
        .unwrap();
    board
        .qwen_session(task, attempt.generation, "ses_test")
        .unwrap();
    assert!(
        board
            .qwen_session(task, attempt.generation, "ses_changed")
            .is_err()
    );
    board
        .qwen_finish(task, attempt.generation, "submitted", "ORCHID")
        .unwrap();
    drop(board);
    let mut fresh = Board::open(db).unwrap();
    assert_eq!(
        fresh.qwen_resume(task, 1, "analyzer", "qwen4-35b").unwrap(),
        "ses_test"
    );
    assert!(fresh.qwen_resume(task, 1, "reviewer", "qwen4-35b").is_err());
    assert!(fresh.qwen_resume(task, 2, "analyzer", "qwen4-35b").is_err());
    assert!(fresh.qwen_cancel(task, 1).is_err());
    fresh
        .review(task, 1, agentcore_team::Decision::RequestChanges, None)
        .unwrap();
    let attempt = fresh
        .qwen_claim(1, task, "analyzer", "qwen4-35b", 20)
        .unwrap();
    assert!(fresh.qwen_cancel(task, 1).is_err());
    fresh.qwen_cancel(task, attempt.generation).unwrap();
    assert!(
        fresh
            .qwen_cancel_requested(task, attempt.generation)
            .unwrap()
    );
    fresh
        .qwen_finish(task, attempt.generation, "submitted", "late")
        .unwrap();
    assert_eq!(fresh.task(task).unwrap().task.status, "cancelled");
}

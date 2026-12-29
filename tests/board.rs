use agentcore_team::{Board, Decision, Error, NewTask};
use rusqlite::{Connection, params};
use std::{
    path::PathBuf,
    sync::{Arc, Barrier},
    thread,
};
use tempfile::TempDir;

struct TestBoard {
    _directory: TempDir,
    file: PathBuf,
    board: Board,
    project: i64,
}

impl TestBoard {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("test.sqlite3");
        let mut board = Board::open(&file).unwrap();
        let project = board.create_project("test project").unwrap().id;
        Self {
            _directory: directory,
            file,
            board,
            project,
        }
    }

    fn task(
        &mut self,
        title: &str,
        priority: i32,
        assignee: Option<&str>,
        max_attempts: u8,
    ) -> i64 {
        self.board
            .create_task(NewTask {
                project_id: self.project,
                title,
                description: "Description",
                requirements: "Requirements",
                acceptance: "Acceptance",
                priority,
                difficulty: "medium",
                profile: "developer",
                assignee,
                max_attempts,
                paths: &["src\\lib.rs".into(), "src/lib.rs".into()],
            })
            .unwrap()
    }

    fn status(&self, id: i64) -> String {
        self.board.task(id).unwrap().task.status
    }

    fn claim(&mut self, owner: &str) -> agentcore_team::Attempt {
        self.board.claim(self.project, owner, 300).unwrap().unwrap()
    }
}

#[test]
fn confirmed_task_passes_through_review_and_keeps_its_history() {
    let mut setup = TestBoard::new();
    let id = setup.task("  Implement board  ", 10, None, 3);
    let task = setup.board.task(id).unwrap();
    assert_eq!(task.task.title, "Implement board");
    assert_eq!(task.task.requirements, "Requirements");
    assert_eq!(task.task.acceptance, "Acceptance");
    assert_eq!(task.task.profile, "developer");
    assert_eq!(task.paths, ["src/lib.rs"]);
    assert_eq!(setup.status(id), "awaiting_confirmation");
    assert!(
        setup
            .board
            .claim(setup.project, "qwen", 300)
            .unwrap()
            .is_none()
    );
    setup.board.confirm(id).unwrap();
    assert_eq!(setup.status(id), "ready");
    let attempt = setup.claim("qwen");
    assert_eq!(attempt.task_id, id);
    assert_eq!(attempt.generation, 1);
    assert_eq!(setup.status(id), "in_progress");
    assert!(setup.board.submit(id, 1, "gpt", "wrong worker").is_err());
    assert!(setup.board.renew(id, 1, "qwen", 600).unwrap() >= attempt.lease_until);
    setup.board.submit(id, 1, "qwen", "Tests passed").unwrap();
    assert_eq!(setup.status(id), "in_review");
    assert!(setup.board.submit(id, 1, "qwen", "duplicate").is_err());
    setup
        .board
        .review(id, 1, Decision::Approve, Some("Accepted"))
        .unwrap();
    let task = setup.board.task(id).unwrap();
    assert_eq!(task.task.status, "completed");
    assert!(
        task.task
            .started_at
            .zip(task.task.finished_at)
            .is_some_and(|(start, end)| end >= start)
    );
    assert_eq!(
        task.latest_attempt.unwrap().result.as_deref(),
        Some("Tests passed")
    );
    let first_events = setup.board.history(id, 0, 3).unwrap();
    let rest = setup.board.history(id, first_events[2].id, 100).unwrap();
    assert_eq!(
        first_events
            .iter()
            .chain(&rest)
            .map(|event| event.kind.as_str())
            .collect::<Vec<_>>(),
        [
            "created",
            "confirmed",
            "claimed",
            "lease_renewed",
            "submitted",
            "review_approved"
        ]
    );
}

#[test]
fn dependencies_require_accepted_results_and_cannot_create_cycles() {
    let mut setup = TestBoard::new();
    let a = setup.task("A", 0, None, 3);
    let b = setup.task("B", 9, None, 3);
    let c = setup.task("C", 10, None, 3);
    setup.board.set_dependency(b, a, true).unwrap();
    setup.board.set_dependency(c, b, true).unwrap();
    assert!(matches!(
        setup.board.set_dependency(a, c, true),
        Err(Error::Conflict(_))
    ));
    assert!(setup.board.set_dependency(a, a, true).is_err());
    let other_project = setup.board.create_project("other").unwrap().id;
    let first_project = setup.project;
    setup.project = other_project;
    let other = setup.task("other", 0, None, 3);
    setup.project = first_project;
    assert!(setup.board.set_dependency(a, other, true).is_err());
    for id in [a, b, c] {
        setup.board.confirm(id).unwrap();
    }
    assert_eq!(setup.status(b), "planned");
    assert_eq!(setup.claim("qwen").task_id, a);
    setup.board.submit(a, 1, "qwen", "done").unwrap();
    assert!(
        setup
            .board
            .claim(setup.project, "qwen", 300)
            .unwrap()
            .is_none()
    );
    setup.board.review(a, 1, Decision::Approve, None).unwrap();
    assert_eq!(setup.status(b), "ready");
    assert_eq!(setup.claim("qwen").task_id, b);
    assert!(setup.board.set_dependency(b, a, false).is_err());
}

#[test]
fn rejected_or_cancelled_dependencies_block_descendants_until_edge_is_removed() {
    let mut setup = TestBoard::new();
    for reject in [true, false] {
        let parent = setup.task("parent", 0, None, 3);
        let child = setup.task("child", 0, None, 3);
        let grandchild = setup.task("grandchild", 0, None, 3);
        setup.board.set_dependency(child, parent, true).unwrap();
        setup.board.set_dependency(grandchild, child, true).unwrap();
        setup.board.confirm(grandchild).unwrap();
        if reject {
            setup.board.reject(parent, Some("not approved")).unwrap();
        } else {
            setup.board.cancel(parent, None, false, None).unwrap();
        }
        assert!(setup.board.confirm(parent).is_err());
        assert_eq!(setup.status(grandchild), "blocked");
        assert_eq!(
            setup
                .board
                .task(grandchild)
                .unwrap()
                .task
                .blocked_reason
                .as_deref(),
            Some("failed_dependency")
        );
        setup.board.confirm(child).unwrap();
        assert_eq!(setup.status(child), "blocked");
        setup.board.set_dependency(child, parent, false).unwrap();
        assert_eq!(setup.status(child), "ready");
        assert_eq!(setup.status(grandchild), "planned");
    }
}

#[test]
fn concurrent_connections_only_claim_a_task_once() {
    let mut setup = TestBoard::new();
    let id = setup.task("only one", 0, None, 3);
    setup.board.confirm(id).unwrap();
    let barrier = Arc::new(Barrier::new(8));
    let workers: Vec<_> = (0..8)
        .map(|index| {
            let barrier = Arc::clone(&barrier);
            let file = setup.file.clone();
            let project = setup.project;
            thread::spawn(move || {
                barrier.wait();
                Board::open(file)
                    .unwrap()
                    .claim(project, &format!("agent-{index}"), 300)
                    .unwrap()
            })
        })
        .collect();
    let attempts: Vec<_> = workers
        .into_iter()
        .filter_map(|worker| worker.join().unwrap())
        .collect();
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].task_id, id);
    assert_eq!(attempts[0].generation, 1);
    assert_eq!(
        setup.board.task(id).unwrap().latest_attempt.unwrap().owner,
        attempts[0].owner
    );
    assert_eq!(
        setup
            .board
            .history(id, 0, 100)
            .unwrap()
            .iter()
            .filter(|e| e.kind == "claimed")
            .count(),
        1
    );
}

#[test]
fn transfer_and_cancellation_fence_active_workers() {
    let mut setup = TestBoard::new();
    let id = setup.task("handoff", 0, Some("qwen"), 3);
    setup.board.confirm(id).unwrap();
    setup.claim("qwen");
    assert!(setup.board.transfer(id, "gpt", Some(1), false).is_err());
    assert!(setup.board.cancel(id, None, true, None).is_err());
    setup.board.transfer(id, "gpt", Some(1), true).unwrap();
    assert_eq!(
        setup
            .board
            .task(id)
            .unwrap()
            .latest_attempt
            .unwrap()
            .outcome,
        "transferred"
    );
    assert!(
        setup
            .board
            .claim(setup.project, "qwen", 300)
            .unwrap()
            .is_none()
    );
    let next = setup.claim("gpt");
    assert_eq!(next.generation, 2);
    assert!(
        setup
            .board
            .submit(id, 1, "qwen", "late completion")
            .is_err()
    );
    assert!(setup.board.cancel(id, Some(1), true, None).is_err());
    setup
        .board
        .cancel(id, Some(2), true, Some("cancelled by operator"))
        .unwrap();
    assert_eq!(setup.status(id), "cancelled");
    assert!(setup.board.submit(id, 2, "gpt", "late completion").is_err());
    assert!(
        setup
            .board
            .claim(setup.project, "gpt", 300)
            .unwrap()
            .is_none()
    );
    assert_eq!(
        setup
            .board
            .task(id)
            .unwrap()
            .latest_attempt
            .unwrap()
            .outcome,
        "cancelled"
    );
}

#[test]
fn expired_lease_survives_reopen_until_stop_is_confirmed() {
    let mut setup = TestBoard::new();
    let id = setup.task("recover", 0, None, 3);
    setup.board.confirm(id).unwrap();
    setup.claim("qwen");
    assert!(setup.board.recover(id, 1, true).is_err());
    drop(setup.board);
    let raw = Connection::open(&setup.file).unwrap();
    raw.execute(
        "UPDATE attempts SET lease_until = unixepoch() - 1 WHERE task_id = ?1",
        [id],
    )
    .unwrap();
    drop(raw);
    let mut reopened = Board::open(&setup.file).unwrap();
    let blocked = reopened.task(id).unwrap().task;
    assert_eq!(blocked.status, "blocked");
    assert_eq!(blocked.blocked_reason.as_deref(), Some("expired_lease"));
    assert!(
        reopened
            .claim(setup.project, "qwen", 300)
            .unwrap()
            .is_none()
    );
    assert!(reopened.recover(id, 1, false).is_err());
    assert!(reopened.renew(id, 1, "qwen", 300).is_err());
    assert!(reopened.submit(id, 1, "qwen", "expired").is_err());
    reopened.recover(id, 1, true).unwrap();
    assert_eq!(
        reopened.task(id).unwrap().latest_attempt.unwrap().outcome,
        "recovered"
    );
    assert_eq!(
        reopened
            .claim(setup.project, "qwen", 300)
            .unwrap()
            .unwrap()
            .generation,
        2
    );
    assert!(reopened.submit(id, 1, "qwen", "late").is_err());
}

#[test]
fn priority_assignment_and_attempt_budget_control_queue_order() {
    let mut setup = TestBoard::new();
    let low = setup.task("low", -5, None, 3);
    let first = setup.task("first", 10, None, 2);
    let same_priority = setup.task("tie", 10, None, 3);
    let reserved = setup.task("for gpt", 90, Some("gpt"), 3);
    for id in [low, first, same_priority, reserved] {
        setup.board.confirm(id).unwrap();
    }
    assert_eq!(setup.claim("qwen").task_id, first);
    setup.board.fail(first, 1, "qwen", "error").unwrap();
    assert_eq!(setup.status(first), "needs_changes");
    assert_eq!(setup.claim("qwen").task_id, first);
    setup.board.fail(first, 2, "qwen", "same error").unwrap();
    assert_eq!(
        setup
            .board
            .task(first)
            .unwrap()
            .task
            .blocked_reason
            .as_deref(),
        Some("attempt_limit")
    );
    assert_eq!(setup.claim("qwen").task_id, same_priority);
    assert_eq!(setup.claim("gpt").task_id, reserved);
}

#[test]
fn an_old_review_cannot_accept_a_newer_attempt() {
    let mut setup = TestBoard::new();
    let id = setup.task("needs review", 0, None, 3);
    setup.board.confirm(id).unwrap();
    setup.claim("qwen");
    setup.board.submit(id, 1, "qwen", "v1").unwrap();
    setup
        .board
        .review(id, 1, Decision::RequestChanges, Some("adjust tests"))
        .unwrap();
    setup.claim("qwen");
    setup.board.submit(id, 2, "qwen", "v2").unwrap();
    assert!(setup.board.review(id, 1, Decision::Approve, None).is_err());
    setup.board.review(id, 2, Decision::Approve, None).unwrap();
    assert_eq!(setup.status(id), "completed");
}

#[test]
fn claim_and_history_commit_or_roll_back_together() {
    let mut setup = TestBoard::new();
    let id = setup.task("rollback", 0, None, 3);
    setup.board.confirm(id).unwrap();
    let raw = Connection::open(&setup.file).unwrap();
    raw.execute_batch(
        "CREATE TRIGGER reject_claim_event BEFORE INSERT ON events WHEN NEW.kind = 'claimed'
         BEGIN SELECT RAISE(ABORT, 'test write failure'); END;",
    )
    .unwrap();
    assert!(setup.board.claim(setup.project, "qwen", 300).is_err());
    assert_eq!(setup.status(id), "ready");
    assert!(setup.board.task(id).unwrap().latest_attempt.is_none());
    assert_eq!(setup.board.history(id, 0, 100).unwrap().len(), 2);
    raw.execute_batch("DROP TRIGGER reject_claim_event")
        .unwrap();
    assert_eq!(setup.claim("qwen").generation, 1);
}

#[test]
fn database_integrity_and_input_checks_apply_after_reopen() {
    let mut setup = TestBoard::new();
    let id = setup.task("inputs", 0, None, 3);
    assert!(setup.board.create_project(" test project ").is_err());
    assert!(setup.board.set_dependency(id, 999, true).is_err());
    assert!(setup.board.tasks(999, 100).is_err());
    assert!(setup.board.claim(setup.project, " ", 300).is_err());
    assert!(setup.board.claim(setup.project, "gpt", 0).is_err());
    assert!(
        setup
            .board
            .create_task(NewTask {
                project_id: setup.project,
                title: "path",
                description: "",
                requirements: "",
                acceptance: "",
                priority: 0,
                difficulty: "easy",
                profile: "tester",
                assignee: None,
                max_attempts: 3,
                paths: &["../outside".into()],
            })
            .is_err()
    );
    let raw = Connection::open(&setup.file).unwrap();
    let integrity: String = raw
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .unwrap();
    assert_eq!(integrity, "ok");
    assert!(
        raw.execute(
            "UPDATE tasks SET phase = ?2 WHERE id = ?1",
            params![id, "bogus"]
        )
        .is_err()
    );
    raw.pragma_update(None, "user_version", 100).unwrap();
    assert!(matches!(
        Board::open(&setup.file),
        Err(Error::UnsupportedSchema(100))
    ));
}

#[test]
fn two_connections_can_initialize_a_fresh_database() {
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("initial.sqlite3");
    let barrier = Barrier::new(2);
    thread::scope(|scope| {
        let init = scope.spawn(|| {
            barrier.wait();
            Board::open(&file).unwrap().create_project("one").unwrap();
        });
        barrier.wait();
        Board::open(&file).unwrap().create_project("two").unwrap();
        init.join().unwrap();
    });
    assert_eq!(Board::open(file).unwrap().projects().unwrap().len(), 2);
}

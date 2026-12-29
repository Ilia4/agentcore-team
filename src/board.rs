use crate::{Attempt, Decision, Error, Event, NewTask, Project, Result, Task, TaskDetails};
use rusqlite::{Connection, OptionalExtension, Row, Transaction, TransactionBehavior, params};
use std::{collections::BTreeSet, path::Path, time::Duration};

#[path = "gpt_store.rs"]
mod gpt_store;
pub use gpt_store::GptRun;

const SCHEMA_VERSION: i64 = 3;
const TASK_COLUMNS: &str = "id, project_id, title, description, requirements, acceptance, priority,
    difficulty, profile, assignee, status, blocked_reason, generation, max_attempts, created_at,
    started_at, finished_at";
const ATTEMPT_COLUMNS: &str =
    "task_id, generation, owner, started_at, lease_until, ended_at, outcome, result";

pub struct Board {
    db: Connection,
}

struct TaskState {
    project_id: i64,
    phase: String,
    generation: i64,
}

impl Board {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let mut db = Connection::open(path)?;
        db.busy_timeout(Duration::from_secs(5))?;
        db.pragma_update(None, "foreign_keys", true)?;
        if db.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))?
            != SCHEMA_VERSION
        {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let version =
                tx.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))?;
            if !(0..=SCHEMA_VERSION).contains(&version) {
                return Err(Error::UnsupportedSchema(version));
            }
            if version == 0 {
                tx.execute_batch(include_str!("../migrations/001_core.sql"))?;
            }
            if version < 2 {
                tx.execute_batch(include_str!("../migrations/002_qwen.sql"))?;
            }
            if version < 3 {
                tx.execute_batch(include_str!("../migrations/003_gpt.sql"))?;
                tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            }
            tx.commit()?;
        }
        Ok(Self { db })
    }

    fn write<T>(&mut self, action: impl FnOnce(&Transaction<'_>) -> Result<T>) -> Result<T> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let result = action(&tx)?;
        tx.commit()?;
        Ok(result)
    }

    pub fn create_project(&mut self, name: &str) -> Result<Project> {
        let name = nonempty(name, "project name must not be empty")?;
        self.write(|tx| {
            tx.query_row(
                "INSERT INTO projects (name) VALUES (?1) ON CONFLICT(name) DO NOTHING
                 RETURNING id, name, created_at",
                [name],
                project_row,
            )
            .optional()?
            .ok_or(Error::Conflict("a project with that name already exists"))
        })
    }

    pub fn projects(&self) -> Result<Vec<Project>> {
        let mut query = self
            .db
            .prepare("SELECT id, name, created_at FROM projects ORDER BY id")?;
        Ok(query
            .query_map([], project_row)?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn create_task(&mut self, task: NewTask<'_>) -> Result<i64> {
        self.write(|tx| insert_task(tx, task))
    }

    pub fn tasks(&self, project_id: i64, limit: u32) -> Result<Vec<Task>> {
        validate_limit(limit)?;
        require_project(&self.db, project_id)?;
        let mut query = self.db.prepare(&format!(
            "SELECT {TASK_COLUMNS} FROM task_board WHERE project_id = ?1 ORDER BY priority DESC, id LIMIT ?2"
        ))?;
        Ok(query
            .query_map(params![project_id, limit], task_row)?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn task(&self, id: i64) -> Result<TaskDetails> {
        let tx = self.db.unchecked_transaction()?;
        let task = tx
            .query_row(
                &format!("SELECT {TASK_COLUMNS} FROM task_board WHERE id = ?1"),
                [id],
                task_row,
            )
            .optional()?
            .ok_or(Error::NotFound("task", id))?;
        let dependencies = sql_list(
            &tx,
            "SELECT prerequisite_id FROM dependencies WHERE task_id = ?1 ORDER BY prerequisite_id",
            id,
        )?;
        let paths = sql_list(
            &tx,
            "SELECT path FROM task_paths WHERE task_id = ?1 ORDER BY path",
            id,
        )?;
        let latest_attempt = attempt(&tx, id, task.generation)?;
        tx.commit()?;
        Ok(TaskDetails {
            task,
            dependencies,
            paths,
            latest_attempt,
        })
    }

    pub fn history(&self, id: i64, after: i64, limit: u32) -> Result<Vec<Event>> {
        validate_limit(limit)?;
        task_state(&self.db, id)?;
        let mut query = self.db.prepare(
            "SELECT id, task_id, generation, kind, detail, created_at FROM events
             WHERE task_id = ?1 AND id > ?2 ORDER BY id LIMIT ?3",
        )?;
        Ok(query
            .query_map(params![id, after, limit], |row| {
                Ok(Event {
                    id: row.get(0)?,
                    task_id: row.get(1)?,
                    generation: row.get(2)?,
                    kind: row.get(3)?,
                    detail: row.get(4)?,
                    created_at: row.get(5)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn set_dependency(&mut self, id: i64, prerequisite: i64, add: bool) -> Result<()> {
        self.write(|tx| {
            let task = task_state(tx, id)?;
            let other = task_state(tx, prerequisite)?;
            if task.project_id != other.project_id {
                return Err(Error::Invalid("dependencies must belong to the same project"));
            }
            if task.generation != 0 || !matches!(task.phase.as_str(), "pending" | "queued") {
                return Err(Error::Conflict("dependencies can only change before the first claim"));
            }
            let (changed, event) = if add {
                let cycle: bool = tx.query_row(
                    "WITH RECURSIVE reach(id) AS (
                       SELECT ?2 UNION SELECT d.prerequisite_id FROM dependencies d JOIN reach r ON r.id = d.task_id
                     ) SELECT EXISTS (SELECT 1 FROM reach WHERE id = ?1)",
                    params![id, prerequisite], |row| row.get(0),
                )?;
                if cycle {
                    return Err(Error::Conflict("dependency would create a cycle"));
                }
                (tx.execute(
                    "INSERT INTO dependencies (project_id, task_id, prerequisite_id) VALUES (?1, ?2, ?3)
                     ON CONFLICT(task_id, prerequisite_id) DO NOTHING",
                    params![task.project_id, id, prerequisite],
                )?, "dependency_added")
            } else {
                (tx.execute("DELETE FROM dependencies WHERE task_id = ?1 AND prerequisite_id = ?2",
                    params![id, prerequisite])?, "dependency_removed")
            };
            if changed != 0 {
                record(tx, task.project_id, id, None, event, Some(&prerequisite.to_string()))?;
            }
            Ok(())
        })
    }

    pub fn confirm(&mut self, id: i64) -> Result<()> {
        self.decide_pending(id, true, None)
    }

    pub fn reject(&mut self, id: i64, reason: Option<&str>) -> Result<()> {
        self.decide_pending(id, false, reason)
    }

    fn decide_pending(&mut self, id: i64, confirm: bool, detail: Option<&str>) -> Result<()> {
        self.write(|tx| {
            let task = task_state(tx, id)?;
            if task.phase != "pending" {
                return Err(Error::Conflict("task is not awaiting confirmation"));
            }
            let (phase, event) = if confirm {
                ("queued", "confirmed")
            } else {
                ("rejected", "rejected")
            };
            set_phase(tx, id, phase)?;
            record(tx, task.project_id, id, None, event, detail)
        })
    }

    pub fn claim(
        &mut self,
        project_id: i64,
        owner: &str,
        lease_seconds: u32,
    ) -> Result<Option<Attempt>> {
        let owner = agent_name(owner)?;
        validate_lease(lease_seconds)?;
        self.write(|tx| claim_task(tx, project_id, None, owner, lease_seconds))
    }

    #[cfg(windows)]
    pub fn qwen_namespace(&self) -> Result<String> {
        Ok(self.db.query_row(
            "SELECT id FROM board_identity WHERE singleton = 1",
            [],
            |row| row.get(0),
        )?)
    }

    #[cfg(windows)]
    pub fn qwen_claim(
        &mut self,
        project: i64,
        id: i64,
        profile: &str,
        model: &str,
        lease: u32,
    ) -> Result<Attempt> {
        validate_lease(lease)?;
        self.write(|tx| {
            let claim = claim_task(tx, project, Some(id), "qwen", lease)?
                .ok_or(Error::Conflict("task is not eligible for Qwen"))?;
            tx.execute("INSERT INTO qwen_runs (task_id, generation, profile, model) VALUES (?1, ?2, ?3, ?4)",
                params![id, claim.generation, profile, model])?;
            Ok(claim)
        })
    }

    #[cfg(windows)]
    pub fn qwen_resume(
        &self,
        source: i64,
        project: i64,
        profile: &str,
        model: &str,
    ) -> Result<String> {
        self.db.query_row(
            "SELECT r.session_id FROM qwen_runs r JOIN tasks t ON t.id = r.task_id
             WHERE t.id = ?1 AND t.project_id = ?2 AND r.profile = ?3 AND r.model = ?4
             AND r.outcome = 'submitted' AND r.session_id IS NOT NULL ORDER BY r.generation DESC LIMIT 1",
            params![source, project, profile, model], |row| row.get(0),
        ).optional()?.ok_or(Error::Conflict("no completed Qwen session for that project, profile and model"))
    }

    #[cfg(windows)]
    pub fn qwen_session(&mut self, id: i64, generation: i64, session: &str) -> Result<()> {
        self.write(|tx| {
            let changed = tx.execute(
                "UPDATE qwen_runs SET session_id = ?3 WHERE task_id = ?1 AND generation = ?2
                 AND outcome = 'running' AND (session_id IS NULL OR session_id = ?3)",
                params![id, generation, session],
            )?;
            if changed == 1 {
                Ok(())
            } else {
                Err(Error::Conflict("Qwen session changed unexpectedly"))
            }
        })
    }

    #[cfg(windows)]
    pub fn qwen_cancel(&mut self, id: i64, generation: i64) -> Result<()> {
        self.write(|tx| {
            let changed = tx.execute(
                "UPDATE qwen_runs SET cancel_requested = 1 WHERE task_id = ?1 AND generation = ?2 AND outcome = 'running'",
                params![id, generation],
            )?;
            if changed == 1 { Ok(()) } else { Err(Error::Conflict("Qwen attempt is no longer running")) }
        })
    }

    #[cfg(windows)]
    pub fn qwen_cancel_requested(&self, id: i64, generation: i64) -> Result<bool> {
        Ok(self.db.query_row(
            "SELECT cancel_requested FROM qwen_runs WHERE task_id = ?1 AND generation = ?2",
            params![id, generation],
            |row| row.get(0),
        )?)
    }

    #[cfg(windows)]
    pub fn qwen_finish(
        &mut self,
        id: i64,
        generation: i64,
        outcome: &str,
        detail: &str,
    ) -> Result<&'static str> {
        self.write(|tx| {
            let task = task_state(tx, id)?;
            let now = now(tx)?;
            check_owner(tx, id, &task, generation, "qwen", now)?;
            let cancel = tx.query_row(
                "SELECT cancel_requested FROM qwen_runs WHERE task_id = ?1 AND generation = ?2 AND outcome = 'running'",
                params![id, generation], |row| row.get::<_, bool>(0),
            )?;
            let (phase, outcome) = if cancel || outcome == "cancelled" {
                ("cancelled", "cancelled")
            } else if outcome == "submitted" {
                ("review", "submitted")
            } else {
                ("changes", "failed")
            };
            close_attempt(tx, id, generation, now, outcome, Some(detail))?;
            set_phase(tx, id, phase)?;
            tx.execute("UPDATE qwen_runs SET outcome = ?3 WHERE task_id = ?1 AND generation = ?2",
                params![id, generation, outcome])?;
            record(tx, task.project_id, id, Some(generation), outcome, Some(detail))?;
            Ok(outcome)
        })
    }

    pub fn renew(
        &mut self,
        id: i64,
        generation: i64,
        owner: &str,
        lease_seconds: u32,
    ) -> Result<i64> {
        validate_lease(lease_seconds)?;
        self.write(|tx| {
            let task = task_state(tx, id)?;
            let now = now(tx)?;
            check_owner(tx, id, &task, generation, owner, now)?;
            let lease_until = tx.query_row(
                "UPDATE attempts SET lease_until = max(lease_until, ?3) WHERE task_id = ?1 AND generation = ?2
                 RETURNING lease_until", params![id, generation, now + i64::from(lease_seconds)], |row| row.get(0),
            )?;
            record(tx, task.project_id, id, Some(generation), "lease_renewed", Some(owner))?;
            Ok(lease_until)
        })
    }

    pub fn submit(&mut self, id: i64, generation: i64, owner: &str, report: &str) -> Result<()> {
        self.finish_owned(id, generation, owner, report, true)
    }

    pub fn fail(&mut self, id: i64, generation: i64, owner: &str, reason: &str) -> Result<()> {
        self.finish_owned(id, generation, owner, reason, false)
    }

    fn finish_owned(
        &mut self,
        id: i64,
        generation: i64,
        owner: &str,
        detail: &str,
        submit: bool,
    ) -> Result<()> {
        let detail = nonempty(detail, "report or reason must not be empty")?;
        self.write(|tx| {
            let task = task_state(tx, id)?;
            let now = now(tx)?;
            check_owner(tx, id, &task, generation, owner, now)?;
            let (phase, outcome) = if submit {
                ("review", "submitted")
            } else {
                ("changes", "failed")
            };
            close_attempt(tx, id, generation, now, outcome, Some(detail))?;
            set_phase(tx, id, phase)?;
            record(
                tx,
                task.project_id,
                id,
                Some(generation),
                outcome,
                Some(detail),
            )
        })
    }

    pub fn review(
        &mut self,
        id: i64,
        generation: i64,
        decision: Decision,
        note: Option<&str>,
    ) -> Result<()> {
        self.write(|tx| {
            let task = task_state(tx, id)?;
            if task.phase != "review" || task.generation != generation {
                return Err(Error::Conflict(
                    "the specified attempt is not awaiting review",
                ));
            }
            let (phase, event) = match decision {
                Decision::Approve => ("completed", "review_approved"),
                Decision::RequestChanges => ("changes", "review_changes_requested"),
            };
            set_phase(tx, id, phase)?;
            record(tx, task.project_id, id, Some(generation), event, note)
        })
    }
    pub fn cancel(
        &mut self,
        id: i64,
        generation: Option<i64>,
        stopped: bool,
        reason: Option<&str>,
    ) -> Result<()> {
        self.write(|tx| {
            let task = task_state(tx, id)?;
            if matches!(task.phase.as_str(), "completed" | "rejected" | "cancelled") {
                return Err(Error::Conflict("task is already closed"));
            }
            let attempt = validate_operator_action(&task, generation, stopped)?;
            if task.phase == "running" {
                close_attempt(tx, id, task.generation, now(tx)?, "cancelled", reason)?;
            }
            set_phase(tx, id, "cancelled")?;
            record(tx, task.project_id, id, attempt, "cancelled", reason)
        })
    }

    pub fn transfer(
        &mut self,
        id: i64,
        to: &str,
        generation: Option<i64>,
        stopped: bool,
    ) -> Result<()> {
        let to = agent_name(to)?;
        self.write(|tx| {
            let task = task_state(tx, id)?;
            if !matches!(
                task.phase.as_str(),
                "pending" | "queued" | "changes" | "running"
            ) {
                return Err(Error::Conflict("task is closed or awaiting review"));
            }
            let attempt = validate_operator_action(&task, generation, stopped)?;
            if task.phase == "running" {
                close_attempt(tx, id, task.generation, now(tx)?, "transferred", Some(to))?;
                set_phase(tx, id, "changes")?;
            }
            tx.execute(
                "UPDATE tasks SET assignee = ?2 WHERE id = ?1",
                params![id, to],
            )?;
            record(tx, task.project_id, id, attempt, "transferred", Some(to))
        })
    }

    pub fn recover(&mut self, id: i64, generation: i64, stopped: bool) -> Result<()> {
        self.write(|tx| {
            let task = task_state(tx, id)?;
            validate_operator_action(&task, Some(generation), stopped)?;
            let active = active_attempt(tx, id, &task, generation)?;
            let now = now(tx)?;
            if active.lease_until > now {
                return Err(Error::Conflict("the attempt lease has not expired"));
            }
            close_attempt(tx, id, generation, now, "recovered", None)?;
            set_phase(tx, id, "changes")?;
            record(tx, task.project_id, id, Some(generation), "recovered", None)
        })
    }
}

fn claim_task(
    tx: &Transaction<'_>,
    project_id: i64,
    task_id: Option<i64>,
    owner: &str,
    lease_seconds: u32,
) -> Result<Option<Attempt>> {
    require_project(tx, project_id)?;
    let selected: Option<i64> = tx.query_row(
        "SELECT t.id FROM tasks t WHERE t.project_id = ?1 AND t.phase IN ('queued', 'changes')
         AND (?3 IS NULL OR t.id = ?3) AND t.generation < t.max_attempts AND (t.assignee IS NULL OR t.assignee = ?2)
         AND NOT EXISTS (
             SELECT 1 FROM dependencies d JOIN tasks p ON p.id = d.prerequisite_id
             WHERE d.task_id = t.id AND p.phase <> 'completed'
         )
         ORDER BY t.priority DESC, t.id LIMIT 1",
        params![project_id, owner, task_id], |row| row.get(0),
    ).optional()?;
    let Some(id) = selected else { return Ok(None) };
    let now = now(tx)?;
    let generation: i64 = tx.query_row(
        "UPDATE tasks SET phase = 'running', generation = generation + 1,
         started_at = coalesce(started_at, ?2) WHERE id = ?1 RETURNING generation",
        params![id, now],
        |row| row.get(0),
    )?;
    let opened = tx.query_row(
        &format!(
            "INSERT INTO attempts (task_id, generation, owner, started_at, lease_until, outcome)
            VALUES (?1, ?2, ?3, ?4, ?5, 'active') RETURNING {ATTEMPT_COLUMNS}"
        ),
        params![id, generation, owner, now, now + i64::from(lease_seconds)],
        attempt_row,
    )?;
    record(tx, project_id, id, Some(generation), "claimed", Some(owner))?;
    Ok(Some(opened))
}

fn insert_task(tx: &Transaction<'_>, task: NewTask<'_>) -> Result<i64> {
    let title = nonempty(task.title, "task title must not be empty")?;
    let assignee = task.assignee.map(agent_name).transpose()?;
    if !matches!(task.difficulty, "easy" | "medium" | "hard" | "critical") {
        return Err(Error::Invalid("invalid task difficulty"));
    }
    if !matches!(
        task.profile,
        "analyzer" | "planner" | "developer" | "reviewer" | "tester" | "fixer"
    ) {
        return Err(Error::Invalid("invalid agent profile"));
    }
    if !(1..=100).contains(&task.max_attempts) {
        return Err(Error::Invalid("max attempts must be between 1 and 100"));
    }
    let paths = task
        .paths
        .iter()
        .map(|path| relative_path(path))
        .collect::<Result<BTreeSet<_>>>()?;
    require_project(tx, task.project_id)?;
    let id = tx.query_row(
        "INSERT INTO tasks
                 (project_id, title, description, requirements, acceptance, priority, difficulty,
                  profile, assignee, max_attempts)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10) RETURNING id",
        params![
            task.project_id,
            title,
            task.description,
            task.requirements,
            task.acceptance,
            task.priority,
            task.difficulty,
            task.profile,
            assignee,
            task.max_attempts
        ],
        |row| row.get(0),
    )?;
    for path in paths {
        tx.execute(
            "INSERT INTO task_paths (task_id, path) VALUES (?1, ?2)",
            params![id, path],
        )?;
    }
    record(tx, task.project_id, id, None, "created", None)?;
    Ok(id)
}

fn project_row(row: &Row<'_>) -> rusqlite::Result<Project> {
    Ok(Project {
        id: row.get(0)?,
        name: row.get(1)?,
        created_at: row.get(2)?,
    })
}

fn task_row(row: &Row<'_>) -> rusqlite::Result<Task> {
    Ok(Task {
        id: row.get("id")?,
        project_id: row.get("project_id")?,
        title: row.get("title")?,
        description: row.get("description")?,
        requirements: row.get("requirements")?,
        acceptance: row.get("acceptance")?,
        priority: row.get("priority")?,
        difficulty: row.get("difficulty")?,
        profile: row.get("profile")?,
        assignee: row.get("assignee")?,
        status: row.get("status")?,
        blocked_reason: row.get("blocked_reason")?,
        generation: row.get("generation")?,
        max_attempts: row.get("max_attempts")?,
        created_at: row.get("created_at")?,
        started_at: row.get("started_at")?,
        finished_at: row.get("finished_at")?,
    })
}

fn attempt_row(row: &Row<'_>) -> rusqlite::Result<Attempt> {
    Ok(Attempt {
        task_id: row.get(0)?,
        generation: row.get(1)?,
        owner: row.get(2)?,
        started_at: row.get(3)?,
        lease_until: row.get(4)?,
        ended_at: row.get(5)?,
        outcome: row.get(6)?,
        result: row.get(7)?,
    })
}

fn sql_list<T: rusqlite::types::FromSql>(db: &Connection, sql: &str, id: i64) -> Result<Vec<T>> {
    let mut query = db.prepare(sql)?;
    Ok(query
        .query_map([id], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

fn require_project(db: &Connection, id: i64) -> Result<()> {
    db.query_row("SELECT 1 FROM projects WHERE id = ?1", [id], |_| Ok(()))
        .optional()?
        .ok_or(Error::NotFound("project", id))
}

fn task_state(db: &Connection, id: i64) -> Result<TaskState> {
    db.query_row(
        "SELECT project_id, phase, generation FROM tasks WHERE id = ?1",
        [id],
        |row| {
            Ok(TaskState {
                project_id: row.get(0)?,
                phase: row.get(1)?,
                generation: row.get(2)?,
            })
        },
    )
    .optional()?
    .ok_or(Error::NotFound("task", id))
}

fn attempt(db: &Connection, id: i64, generation: i64) -> Result<Option<Attempt>> {
    Ok(db
        .query_row(
            &format!(
                "SELECT {ATTEMPT_COLUMNS} FROM attempts WHERE task_id = ?1 AND generation = ?2"
            ),
            params![id, generation],
            attempt_row,
        )
        .optional()?)
}

fn active_attempt(db: &Connection, id: i64, task: &TaskState, generation: i64) -> Result<Attempt> {
    if task.phase != "running" || task.generation != generation {
        return Err(Error::Conflict("attempt is no longer current"));
    }
    attempt(db, id, generation)?
        .filter(|entry| entry.outcome == "active")
        .ok_or(Error::Conflict("attempt is no longer active"))
}

fn check_owner(
    db: &Connection,
    id: i64,
    task: &TaskState,
    generation: i64,
    owner: &str,
    now: i64,
) -> Result<()> {
    let active = active_attempt(db, id, task, generation)?;
    if active.owner != agent_name(owner)? {
        return Err(Error::Conflict("agent does not own this attempt"));
    }
    if active.lease_until <= now {
        return Err(Error::Conflict("attempt lease has expired"));
    }
    Ok(())
}

fn validate_operator_action(
    task: &TaskState,
    generation: Option<i64>,
    stopped: bool,
) -> Result<Option<i64>> {
    if generation.is_some_and(|generation| generation != task.generation || generation == 0) {
        return Err(Error::Conflict("attempt is no longer current"));
    }
    if task.phase == "running" && (generation.is_none() || !stopped) {
        return Err(Error::Conflict(
            "supply the current attempt and confirm its worker has stopped",
        ));
    }
    Ok((task.generation > 0).then_some(task.generation))
}

fn set_phase(db: &Connection, id: i64, phase: &str) -> Result<()> {
    db.execute(
        "UPDATE tasks SET phase = ?2, finished_at = CASE WHEN ?2 IN ('completed','rejected','cancelled')
            THEN unixepoch() ELSE NULL END WHERE id = ?1",
        params![id, phase],
    )?;
    Ok(())
}

fn close_attempt(
    db: &Connection,
    id: i64,
    generation: i64,
    now: i64,
    outcome: &str,
    result: Option<&str>,
) -> Result<()> {
    let changed = db.execute(
        "UPDATE attempts SET ended_at = ?3, outcome = ?4, result = ?5
         WHERE task_id = ?1 AND generation = ?2 AND outcome = 'active'",
        params![id, generation, now, outcome, result],
    )?;
    if changed != 1 {
        return Err(Error::Conflict("attempt is no longer active"));
    }
    Ok(())
}

fn record(
    db: &Connection,
    project: i64,
    id: i64,
    generation: Option<i64>,
    kind: &str,
    detail: Option<&str>,
) -> Result<()> {
    db.execute(
        "INSERT INTO events (project_id, task_id, generation, kind, detail) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![project, id, generation, kind, detail],
    )?;
    Ok(())
}

fn now(db: &Connection) -> Result<i64> {
    Ok(db.query_row("SELECT unixepoch()", [], |row| row.get(0))?)
}

fn nonempty<'a>(value: &'a str, message: &'static str) -> Result<&'a str> {
    let value = value.trim();
    if value.is_empty() || value.contains('\0') {
        return Err(Error::Invalid(message));
    }
    Ok(value)
}

fn agent_name(value: &str) -> Result<&str> {
    nonempty(value, "agent name must not be empty or contain NUL")
}

fn relative_path(value: &str) -> Result<String> {
    let path = value.replace('\\', "/");
    if path.contains([':', '\0']) || path.split('/').any(|part| matches!(part, "" | "." | "..")) {
        return Err(Error::Invalid("task paths must be relative to the project"));
    }
    Ok(path)
}

fn validate_lease(seconds: u32) -> Result<()> {
    if !(1..=86_400).contains(&seconds) {
        return Err(Error::Invalid("lease must be between 1 and 86400 seconds"));
    }
    Ok(())
}

fn validate_limit(limit: u32) -> Result<()> {
    if !(1..=1000).contains(&limit) {
        return Err(Error::Invalid("limit must be between 1 and 1000"));
    }
    Ok(())
}

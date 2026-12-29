CREATE TABLE projects (
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL UNIQUE,
    created_at INTEGER NOT NULL DEFAULT (unixepoch())
) STRICT;

CREATE TABLE tasks (
    id INTEGER PRIMARY KEY,
    project_id INTEGER NOT NULL REFERENCES projects(id),
    title TEXT NOT NULL,
    description TEXT NOT NULL,
    requirements TEXT NOT NULL,
    acceptance TEXT NOT NULL,
    priority INTEGER NOT NULL,
    difficulty TEXT NOT NULL CHECK (difficulty IN ('easy', 'medium', 'hard', 'critical')),
    profile TEXT NOT NULL CHECK (profile IN ('analyzer', 'planner', 'developer', 'reviewer', 'tester', 'fixer')),
    assignee TEXT,
    phase TEXT NOT NULL DEFAULT 'pending'
        CHECK (phase IN ('pending', 'queued', 'running', 'review', 'changes', 'completed', 'rejected', 'cancelled')),
    generation INTEGER NOT NULL DEFAULT 0 CHECK (generation >= 0),
    max_attempts INTEGER NOT NULL CHECK (max_attempts BETWEEN 1 AND 100),
    created_at INTEGER NOT NULL DEFAULT (unixepoch()),
    started_at INTEGER,
    finished_at INTEGER,
    UNIQUE (project_id, id)
) STRICT;

CREATE INDEX tasks_queue ON tasks(project_id, phase, priority DESC, id);

CREATE TABLE dependencies (
    project_id INTEGER NOT NULL,
    task_id INTEGER NOT NULL,
    prerequisite_id INTEGER NOT NULL,
    CHECK (task_id <> prerequisite_id),
    PRIMARY KEY (task_id, prerequisite_id),
    FOREIGN KEY (project_id, task_id) REFERENCES tasks(project_id, id),
    FOREIGN KEY (project_id, prerequisite_id) REFERENCES tasks(project_id, id)
) STRICT, WITHOUT ROWID;

CREATE INDEX dependencies_reverse ON dependencies(prerequisite_id, task_id);

CREATE TABLE task_paths (
    task_id INTEGER NOT NULL REFERENCES tasks(id),
    path TEXT NOT NULL,
    PRIMARY KEY (task_id, path)
) STRICT, WITHOUT ROWID;

CREATE TABLE attempts (
    task_id INTEGER NOT NULL REFERENCES tasks(id),
    generation INTEGER NOT NULL CHECK (generation > 0),
    owner TEXT NOT NULL,
    started_at INTEGER NOT NULL,
    lease_until INTEGER NOT NULL,
    ended_at INTEGER,
    outcome TEXT NOT NULL CHECK (outcome IN ('active', 'submitted', 'failed', 'transferred', 'recovered', 'cancelled')),
    result TEXT,
    PRIMARY KEY (task_id, generation),
    CHECK ((outcome = 'active') = (ended_at IS NULL))
) STRICT, WITHOUT ROWID;

CREATE UNIQUE INDEX one_active_attempt ON attempts(task_id) WHERE outcome = 'active';

CREATE TABLE events (
    id INTEGER PRIMARY KEY,
    project_id INTEGER NOT NULL,
    task_id INTEGER NOT NULL,
    generation INTEGER,
    kind TEXT NOT NULL,
    detail TEXT,
    created_at INTEGER NOT NULL DEFAULT (unixepoch()),
    FOREIGN KEY (project_id, task_id) REFERENCES tasks(project_id, id),
    FOREIGN KEY (task_id, generation) REFERENCES attempts(task_id, generation)
) STRICT;

CREATE INDEX events_history ON events(task_id, id);

CREATE VIEW task_board AS
WITH RECURSIVE failed_dependency(id) AS (
    SELECT id FROM tasks WHERE phase IN ('rejected', 'cancelled')
    UNION
    SELECT d.task_id FROM dependencies d JOIN failed_dependency f ON f.id = d.prerequisite_id
)
SELECT t.*,
    CASE
        WHEN t.phase = 'pending' THEN 'awaiting_confirmation'
        WHEN t.phase IN ('queued', 'changes') AND f.id IS NOT NULL THEN 'blocked'
        WHEN t.phase IN ('queued', 'changes') AND t.generation >= t.max_attempts THEN 'blocked'
        WHEN t.phase = 'queued' AND EXISTS (
            SELECT 1 FROM dependencies d JOIN tasks p ON p.id = d.prerequisite_id
            WHERE d.task_id = t.id AND p.phase <> 'completed'
        ) THEN 'planned'
        WHEN t.phase = 'queued' THEN 'ready'
        WHEN t.phase = 'running' AND a.lease_until <= unixepoch() THEN 'blocked'
        WHEN t.phase = 'running' THEN 'in_progress'
        WHEN t.phase = 'review' THEN 'in_review'
        WHEN t.phase = 'changes' THEN 'needs_changes'
        ELSE t.phase
    END AS status,
    CASE
        WHEN t.phase IN ('queued', 'changes') AND f.id IS NOT NULL THEN 'failed_dependency'
        WHEN t.phase IN ('queued', 'changes') AND t.generation >= t.max_attempts THEN 'attempt_limit'
        WHEN t.phase = 'running' AND a.lease_until <= unixepoch() THEN 'expired_lease'
    END AS blocked_reason
FROM tasks t
LEFT JOIN failed_dependency f ON f.id = t.id
LEFT JOIN attempts a ON a.task_id = t.id AND a.generation = t.generation AND a.outcome = 'active';

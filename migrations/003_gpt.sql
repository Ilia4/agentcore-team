CREATE TABLE gpt_runs (
    id INTEGER PRIMARY KEY,
    project_id INTEGER NOT NULL REFERENCES projects(id),
    model TEXT NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('text','plan')),
    source_id INTEGER REFERENCES gpt_runs(id),
    thread_id TEXT,
    status TEXT NOT NULL DEFAULT 'running',
    cancel_requested INTEGER NOT NULL DEFAULT 0 CHECK (cancel_requested IN (0, 1)),
    result TEXT,
    metrics TEXT,
    imported_ids TEXT,
    created_at INTEGER NOT NULL DEFAULT (unixepoch()),
    finished_at INTEGER
) STRICT;

CREATE UNIQUE INDEX one_active_gpt_thread ON gpt_runs(thread_id)
    WHERE status = 'running' AND thread_id IS NOT NULL;

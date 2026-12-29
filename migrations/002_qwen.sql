CREATE TABLE board_identity (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    id TEXT NOT NULL
) STRICT;

INSERT INTO board_identity VALUES (1, lower(hex(randomblob(16))));

CREATE TABLE qwen_runs (
    task_id INTEGER NOT NULL,
    generation INTEGER NOT NULL,
    profile TEXT NOT NULL,
    model TEXT NOT NULL,
    session_id TEXT,
    cancel_requested INTEGER NOT NULL DEFAULT 0 CHECK (cancel_requested IN (0, 1)),
    outcome TEXT NOT NULL DEFAULT 'running',
    PRIMARY KEY (task_id, generation),
    FOREIGN KEY (task_id, generation) REFERENCES attempts(task_id, generation)
) STRICT, WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS run_events (
 id BIGSERIAL PRIMARY KEY,
 task_id BIGINT NOT NULL,
 attempt_id BIGINT,
 run_id TEXT NOT NULL,
 seq BIGINT NOT NULL,
 kind TEXT NOT NULL,
 payload TEXT,
 created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
 UNIQUE(task_id, seq)
);
CREATE INDEX IF NOT EXISTS idx_run_events_task_seq ON run_events(task_id, seq);

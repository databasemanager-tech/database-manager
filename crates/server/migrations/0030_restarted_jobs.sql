-- An incremental backup whose chain broke is not a failure when a full backup takes its
-- place: it gets its own status, which raises no failure alert.
ALTER TABLE jobs DROP CONSTRAINT jobs_status_check;
ALTER TABLE jobs ADD CONSTRAINT jobs_status_check
    CHECK (status IN ('pending', 'running', 'completed', 'failed', 'cancelled', 'restarted'));

DROP INDEX jobs_finished_idx;
CREATE INDEX jobs_finished_idx ON jobs (finished_at)
    WHERE status IN ('completed', 'failed', 'cancelled', 'restarted');

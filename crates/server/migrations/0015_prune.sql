-- History does not grow for ever: the server removes what is older than the plan keeps. The
-- audit log stays append-only for everything else, so a delete is allowed only inside the
-- pruning transaction, which sets `dbm.prune` for itself.
CREATE OR REPLACE FUNCTION audit_logs_append_only() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'DELETE' AND current_setting('dbm.prune', true) = 'on' THEN
        RETURN OLD;
    END IF;
    RAISE EXCEPTION 'audit_logs is append-only';
END $$;

-- Finished jobs are found by age within a tenant.
CREATE INDEX jobs_finished_idx ON jobs (finished_at) WHERE status IN ('completed', 'failed', 'cancelled');

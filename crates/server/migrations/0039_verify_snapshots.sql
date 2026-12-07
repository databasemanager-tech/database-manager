-- Stored backups are read back now and then and checked against their record, so a damaged
-- file is found before the day it is needed.
ALTER TABLE jobs DROP CONSTRAINT jobs_kind_check;
ALTER TABLE jobs ADD CONSTRAINT jobs_kind_check CHECK (kind IN
    ('backup', 'restore', 'test_database', 'test_destination', 'test_ssh', 'delete_snapshot',
     'presign_snapshot', 'verify_snapshot'));

ALTER TABLE snapshots
    ADD COLUMN verified_at timestamptz,
    ADD COLUMN verify_failed_at timestamptz;

CREATE FUNCTION alert_failed_verify() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    agent text := (SELECT name FROM agents WHERE id = NEW.agent_id);
    detail text := left(coalesce(NEW.error, ''), 300);
BEGIN
    PERFORM queue_alert(
        NEW.tenant_id, 'backup_corrupt',
        format(E'Pemeriksaan backup gagal: %s\nAgent: %s\n%s', NEW.target, agent, detail),
        format(E'Backup check failed: %s\nAgent: %s\n%s', NEW.target, agent, detail)
    );
    RETURN NULL;
END $$;
CREATE TRIGGER alert_failed_verify AFTER UPDATE OF status ON jobs
    FOR EACH ROW
    WHEN (NEW.status = 'failed' AND OLD.status IS DISTINCT FROM 'failed' AND NEW.kind = 'verify_snapshot')
    EXECUTE FUNCTION alert_failed_verify();

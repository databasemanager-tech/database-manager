-- An incremental entry whose chain keeps breaking only ever stores full backups, which a
-- grey status does not show. Its run of replaced jobs is counted, and the third in a row
-- raises a backup alert, once per run.

CREATE INDEX jobs_config_finished_idx ON jobs (backup_config_id, finished_at DESC)
    WHERE kind = 'backup';

-- How many of the entry's latest finished backups in a row were replaced by full ones.
CREATE FUNCTION restart_streak(config uuid) RETURNS int LANGUAGE sql STABLE AS $$
    SELECT count(*)::int FROM (
        SELECT bool_and(status = 'restarted')
                   OVER (ORDER BY finished_at DESC ROWS UNBOUNDED PRECEDING) AS replaced
        FROM jobs
        WHERE backup_config_id = config AND kind = 'backup'
          AND status IN ('completed', 'failed', 'cancelled', 'restarted')
        ORDER BY finished_at DESC
        LIMIT 100
    ) recent
    WHERE replaced;
$$;

CREATE FUNCTION alert_restarted_job() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    agent text := (SELECT name FROM agents WHERE id = NEW.agent_id);
    entry text := (SELECT name FROM backup_configs WHERE id = NEW.backup_config_id);
    detail text := left(coalesce(NEW.error, ''), 300);
BEGIN
    IF restart_streak(NEW.backup_config_id) = 3 THEN
        PERFORM queue_alert(
            NEW.tenant_id,
            'backup_failed',
            format(
                E'Backup incremental %s diganti backup full 3 kali berturut-turut: tidak ada incremental yang tersimpan.\nAgent: %s\n%s',
                entry, agent, detail
            ),
            format(
                E'Incremental backup %s was replaced by a full backup 3 times in a row: no increments are being kept.\nAgent: %s\n%s',
                entry, agent, detail
            )
        );
    END IF;
    RETURN NULL;
END $$;

CREATE TRIGGER alert_restarted_job AFTER UPDATE OF status ON jobs
    FOR EACH ROW
    WHEN (NEW.status = 'restarted' AND OLD.status IS DISTINCT FROM 'restarted'
          AND NEW.kind = 'backup' AND NEW.backup_config_id IS NOT NULL)
    EXECUTE FUNCTION alert_restarted_job();

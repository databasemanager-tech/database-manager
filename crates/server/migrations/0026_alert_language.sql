-- Alerts go out in the language of the channel. Channels that already exist keep the
-- Indonesian text they got until now.
ALTER TABLE notification_channels
    ADD COLUMN lang text NOT NULL DEFAULT 'id' CHECK (lang IN ('en', 'id'));

DROP TRIGGER alert_failed_job ON jobs;
DROP FUNCTION alert_failed_job();
DROP FUNCTION queue_alert(uuid, text, text);

-- One text per language; each channel gets the one it asked for.
CREATE FUNCTION queue_alert(tenant uuid, event text, message_id text, message_en text)
RETURNS void LANGUAGE sql AS $$
    INSERT INTO notifications (channel_id, message)
    SELECT id, CASE lang WHEN 'en' THEN message_en ELSE message_id END
    FROM notification_channels WHERE tenant_id = tenant AND event = ANY (events);
$$;

CREATE FUNCTION alert_failed_job() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    agent text := (SELECT name FROM agents WHERE id = NEW.agent_id);
    detail text := left(coalesce(NEW.error, ''), 300);
BEGIN
    PERFORM queue_alert(
        NEW.tenant_id,
        CASE NEW.kind WHEN 'restore' THEN 'restore_failed' ELSE 'backup_failed' END,
        format(
            E'%s gagal: %s\nAgent: %s\n%s',
            CASE NEW.kind WHEN 'restore' THEN 'Restore' WHEN 'delete_snapshot' THEN 'Hapus backup lama' ELSE 'Backup' END,
            NEW.target, agent, detail
        ),
        format(
            E'%s failed: %s\nAgent: %s\n%s',
            CASE NEW.kind WHEN 'restore' THEN 'Restore' WHEN 'delete_snapshot' THEN 'Cleanup of old backup' ELSE 'Backup' END,
            NEW.target, agent, detail
        )
    );
    RETURN NULL;
END $$;
CREATE TRIGGER alert_failed_job AFTER UPDATE OF status ON jobs
    FOR EACH ROW
    WHEN (NEW.status = 'failed' AND OLD.status IS DISTINCT FROM 'failed'
          AND NEW.kind IN ('backup', 'restore', 'delete_snapshot'))
    EXECUTE FUNCTION alert_failed_job();

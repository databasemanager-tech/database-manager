-- A backup entry can keep a second and third copy of each backup in other destinations of the
-- same agent. The primary destination stays on the entry and the snapshot as before.
CREATE TABLE backup_replicas (
    backup_config_id uuid        NOT NULL REFERENCES backup_configs (id) ON DELETE CASCADE,
    destination_id   uuid        NOT NULL REFERENCES destinations (id),
    tenant_id        uuid        NOT NULL REFERENCES tenants (id),
    -- Only backups made from now on are copied.
    created_at       timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (backup_config_id, destination_id)
);
CREATE INDEX backup_replicas_destination_idx ON backup_replicas (destination_id);

-- A row exists only once the copy is stored.
CREATE TABLE snapshot_copies (
    snapshot_id      uuid        NOT NULL REFERENCES snapshots (id) ON DELETE CASCADE,
    destination_id   uuid        NOT NULL REFERENCES destinations (id),
    tenant_id        uuid        NOT NULL REFERENCES tenants (id),
    created_at       timestamptz NOT NULL DEFAULT now(),
    locked_until     timestamptz,
    verified_at      timestamptz,
    verify_failed_at timestamptz,
    PRIMARY KEY (snapshot_id, destination_id)
);
CREATE INDEX snapshot_copies_destination_idx ON snapshot_copies (destination_id);

DO $$
DECLARE
    t text;
BEGIN
    FOREACH t IN ARRAY ARRAY['backup_replicas', 'snapshot_copies'] LOOP
        EXECUTE format('ALTER TABLE %I ENABLE ROW LEVEL SECURITY', t);
        EXECUTE format(
            'CREATE POLICY tenant_only ON %I TO dbm_app
             USING (tenant_id = nullif(current_setting(''app.tenant'', true), '''')::uuid)
             WITH CHECK (tenant_id = nullif(current_setting(''app.tenant'', true), '''')::uuid)', t);
        EXECUTE format(
            'CREATE TRIGGER notify_change AFTER INSERT OR UPDATE OR DELETE ON %I
             FOR EACH ROW EXECUTE FUNCTION notify_change()', t);
    END LOOP;
END $$;

ALTER TABLE jobs DROP CONSTRAINT jobs_kind_check;
ALTER TABLE jobs ADD CONSTRAINT jobs_kind_check CHECK (kind IN
    ('backup', 'restore', 'test_database', 'test_destination', 'test_ssh', 'delete_snapshot',
     'presign_snapshot', 'verify_snapshot', 'copy_snapshot'));

CREATE FUNCTION alert_failed_copy() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    agent text := (SELECT name FROM agents WHERE id = NEW.agent_id);
    detail text := left(coalesce(NEW.error, ''), 300);
BEGIN
    PERFORM queue_alert(
        NEW.tenant_id, 'backup_failed',
        format(E'Salinan backup gagal: %s\nAgent: %s\n%s', NEW.target, agent, detail),
        format(E'Backup copy failed: %s\nAgent: %s\n%s', NEW.target, agent, detail)
    );
    RETURN NULL;
END $$;
CREATE TRIGGER alert_failed_copy AFTER UPDATE OF status ON jobs
    FOR EACH ROW
    WHEN (NEW.status = 'failed' AND OLD.status IS DISTINCT FROM 'failed' AND NEW.kind = 'copy_snapshot')
    EXECUTE FUNCTION alert_failed_copy();

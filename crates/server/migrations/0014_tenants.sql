-- Several customers (tenants) share one installation. Every row a person can reach belongs
-- to exactly one tenant, and every query filters on it.
CREATE TABLE tenants (
    id         uuid PRIMARY KEY DEFAULT uuidv7(),
    name       text NOT NULL,
    slug       text NOT NULL UNIQUE CHECK (slug ~ '^[a-z0-9][a-z0-9-]{0,62}$'),
    plan       text NOT NULL DEFAULT 'lite' CHECK (plan IN ('lite', 'plus', 'max')),
    created_at timestamptz NOT NULL DEFAULT now()
);

-- Everything that exists today belongs to this tenant. A fresh install signs its first
-- administrator in here too.
INSERT INTO tenants (name, slug, plan) VALUES ('Default', 'default', 'max');

DO $$
DECLARE
    first uuid := (SELECT id FROM tenants WHERE slug = 'default');
    t text;
BEGIN
    FOREACH t IN ARRAY ARRAY[
        'users', 'agents', 'enrollment_tokens', 'database_servers', 'destinations',
        'backup_configs', 'backup_keys', 'jobs', 'snapshots', 'notification_channels', 'ssh_configs'
    ] LOOP
        -- A constant default is stored in the catalog, no row is rewritten.
        EXECUTE format('ALTER TABLE %I ADD COLUMN tenant_id uuid NOT NULL DEFAULT %L REFERENCES tenants (id)', t, first);
        EXECUTE format('ALTER TABLE %I ALTER COLUMN tenant_id DROP DEFAULT', t);
    END LOOP;
    -- The log is append-only, so old lines cannot be updated: the default fills them in.
    -- Console and platform events belong to no tenant (NULL), and no tenant reads them.
    EXECUTE format('ALTER TABLE audit_logs ADD COLUMN tenant_id uuid DEFAULT %L REFERENCES tenants (id)', first);
    ALTER TABLE audit_logs ALTER COLUMN tenant_id DROP DEFAULT;
END $$;

-- Names are unique within a tenant. An e-mail address stays unique everywhere: one account
-- belongs to one tenant.
ALTER TABLE agents DROP CONSTRAINT agents_name_key;
ALTER TABLE agents ADD CONSTRAINT agents_tenant_name_key UNIQUE (tenant_id, name);
ALTER TABLE database_servers DROP CONSTRAINT database_servers_name_key;
ALTER TABLE database_servers ADD CONSTRAINT database_servers_tenant_name_key UNIQUE (tenant_id, name);
ALTER TABLE destinations DROP CONSTRAINT destinations_name_key;
ALTER TABLE destinations ADD CONSTRAINT destinations_tenant_name_key UNIQUE (tenant_id, name);
ALTER TABLE backup_configs DROP CONSTRAINT backup_configs_name_key;
ALTER TABLE backup_configs ADD CONSTRAINT backup_configs_tenant_name_key UNIQUE (tenant_id, name);
ALTER TABLE notification_channels DROP CONSTRAINT notification_channels_name_key;
ALTER TABLE notification_channels ADD CONSTRAINT notification_channels_tenant_name_key UNIQUE (tenant_id, name);
ALTER TABLE ssh_configs DROP CONSTRAINT ssh_configs_name_key;
ALTER TABLE ssh_configs ADD CONSTRAINT ssh_configs_tenant_name_key UNIQUE (tenant_id, name);

-- Lists page by keyset inside one tenant.
CREATE INDEX audit_logs_tenant_idx ON audit_logs (tenant_id, id DESC);
CREATE INDEX jobs_tenant_idx ON jobs (tenant_id, created_at DESC, id DESC);
CREATE INDEX snapshots_tenant_idx ON snapshots (tenant_id, created_at DESC, id DESC);
CREATE INDEX backup_keys_tenant_idx ON backup_keys (tenant_id, id DESC);
CREATE INDEX users_tenant_idx ON users (tenant_id);

-- Open pages hear only about their own tenant: `<tenant id>:<table>`, still no data. Rows
-- without a tenant (console events) have an empty first part and reach nobody.
CREATE OR REPLACE FUNCTION notify_change() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    PERFORM pg_notify('dbm_events',
        coalesce(to_jsonb(coalesce(NEW, OLD)) ->> 'tenant_id', '') || ':' || TG_TABLE_NAME);
    RETURN NULL;
END $$;

-- Alerts go only to the channels of the tenant the event belongs to.
DROP TRIGGER alert_failed_job ON jobs;
DROP FUNCTION alert_failed_job();
DROP FUNCTION queue_alert(text, text);

CREATE FUNCTION queue_alert(tenant uuid, event text, message text) RETURNS void LANGUAGE sql AS $$
    INSERT INTO notifications (channel_id, message)
    SELECT id, message FROM notification_channels WHERE tenant_id = tenant AND event = ANY (events);
$$;

CREATE FUNCTION alert_failed_job() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    PERFORM queue_alert(
        NEW.tenant_id,
        CASE NEW.kind WHEN 'restore' THEN 'restore_failed' ELSE 'backup_failed' END,
        format(
            E'%s gagal: %s\nAgent: %s\n%s',
            CASE NEW.kind WHEN 'restore' THEN 'Restore' WHEN 'delete_snapshot' THEN 'Hapus backup lama' ELSE 'Backup' END,
            NEW.target,
            (SELECT name FROM agents WHERE id = NEW.agent_id),
            left(coalesce(NEW.error, ''), 300)
        )
    );
    RETURN NULL;
END $$;
CREATE TRIGGER alert_failed_job AFTER UPDATE OF status ON jobs
    FOR EACH ROW
    WHEN (NEW.status = 'failed' AND OLD.status IS DISTINCT FROM 'failed'
          AND NEW.kind IN ('backup', 'restore', 'delete_snapshot'))
    EXECUTE FUNCTION alert_failed_job();

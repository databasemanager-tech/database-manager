-- Second wall between tenants. Queries already filter on tenant_id; these policies make the
-- database refuse a query that forgot to. The server runs requests as `dbm_app`, a role
-- without superuser or BYPASSRLS, with the caller's tenant in `app.tenant`. Unset means no
-- rows: the check fails closed. Console work (scheduler, sign-in, billing) uses the
-- connecting role itself, which RLS does not apply to.
DO $$
BEGIN
    CREATE ROLE dbm_app NOLOGIN NOSUPERUSER NOBYPASSRLS;
EXCEPTION WHEN duplicate_object OR unique_violation THEN
    NULL;
END $$;

-- A connecting role that is not a superuser must be allowed to switch to it.
DO $$
BEGIN
    IF NOT (SELECT rolsuper FROM pg_roles WHERE rolname = current_user) THEN
        EXECUTE format('GRANT dbm_app TO %I', current_user);
    END IF;
END $$;

GRANT USAGE ON SCHEMA public TO dbm_app;
GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA public TO dbm_app;
GRANT USAGE, SELECT ON ALL SEQUENCES IN SCHEMA public TO dbm_app;
ALTER DEFAULT PRIVILEGES IN SCHEMA public GRANT SELECT, INSERT, UPDATE, DELETE ON TABLES TO dbm_app;
ALTER DEFAULT PRIVILEGES IN SCHEMA public GRANT USAGE, SELECT ON SEQUENCES TO dbm_app;

DO $$
DECLARE
    t text;
BEGIN
    FOREACH t IN ARRAY ARRAY[
        'users', 'agents', 'enrollment_tokens', 'database_servers', 'destinations',
        'backup_configs', 'backup_keys', 'jobs', 'snapshots', 'notification_channels',
        'ssh_configs', 'orders'
    ] LOOP
        EXECUTE format('ALTER TABLE %I ENABLE ROW LEVEL SECURITY', t);
        EXECUTE format(
            'CREATE POLICY tenant_only ON %I TO dbm_app
             USING (tenant_id = nullif(current_setting(''app.tenant'', true), '''')::uuid)
             WITH CHECK (tenant_id = nullif(current_setting(''app.tenant'', true), '''')::uuid)', t);
    END LOOP;
END $$;

-- Anyone may append a line (sign-in attempts, console events); only a tenant's own lines
-- can be read back.
ALTER TABLE audit_logs ENABLE ROW LEVEL SECURITY;
CREATE POLICY tenant_read ON audit_logs FOR SELECT TO dbm_app
    USING (tenant_id = nullif(current_setting('app.tenant', true), '')::uuid);
CREATE POLICY append ON audit_logs FOR INSERT TO dbm_app WITH CHECK (true);

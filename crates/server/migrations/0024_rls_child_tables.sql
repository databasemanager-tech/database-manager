-- Row-level security for the tables that have no tenant_id of their own. Each child follows
-- its parent: the subquery runs under the same policies, so a row is visible only when its
-- parent is visible to the current tenant.
DO $$
DECLARE
    pair text[];
BEGIN
    FOREACH pair SLICE 1 IN ARRAY ARRAY[
        ['job_logs', 'jobs', 'job_id'],
        ['notifications', 'notification_channels', 'channel_id'],
        ['sessions', 'users', 'user_id']
    ] LOOP
        EXECUTE format('ALTER TABLE %I ENABLE ROW LEVEL SECURITY', pair[1]);
        EXECUTE format(
            'CREATE POLICY via_parent ON %I TO dbm_app
             USING (EXISTS (SELECT 1 FROM %I p WHERE p.id = %I))
             WITH CHECK (EXISTS (SELECT 1 FROM %I p WHERE p.id = %I))',
            pair[1], pair[2], pair[3], pair[2], pair[3]);
    END LOOP;
END $$;

-- A tenant may read its own row (plan, paid_until) and nothing else; changes to tenants
-- are console work.
ALTER TABLE tenants ENABLE ROW LEVEL SECURITY;
CREATE POLICY own_row ON tenants FOR SELECT TO dbm_app
    USING (id = nullif(current_setting('app.tenant', true), '')::uuid);

-- Used only before a tenant is known (sign-up, reset) or at start: no policy for dbm_app,
-- so a request can never read or write them.
ALTER TABLE server_keys ENABLE ROW LEVEL SECURITY;
ALTER TABLE signups ENABLE ROW LEVEL SECURITY;
ALTER TABLE password_resets ENABLE ROW LEVEL SECURITY;

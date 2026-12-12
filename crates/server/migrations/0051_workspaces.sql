-- One account can work in several teams. `users.tenant_id` stays the team that owns the
-- account (name, address and password); a membership adds another team with its own role.
CREATE TABLE memberships (
    user_id    uuid        NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    tenant_id  uuid        NOT NULL REFERENCES tenants (id) ON DELETE CASCADE,
    role       text        NOT NULL CHECK (role IN ('admin', 'operator', 'viewer')),
    created_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (user_id, tenant_id)
);
CREATE INDEX memberships_tenant_idx ON memberships (tenant_id);

-- Nobody is added to a team without saying yes.
CREATE TABLE invitations (
    id         uuid        PRIMARY KEY DEFAULT uuidv7(),
    tenant_id  uuid        NOT NULL REFERENCES tenants (id) ON DELETE CASCADE,
    email      text        NOT NULL,
    role       text        NOT NULL CHECK (role IN ('admin', 'operator', 'viewer')),
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (tenant_id, email)
);
CREATE INDEX invitations_email_idx ON invitations (email);

-- The team a session is working in; NULL means the account's own.
ALTER TABLE sessions ADD COLUMN tenant_id uuid REFERENCES tenants (id) ON DELETE CASCADE;

-- The company shown on exported reports.
CREATE TABLE tenant_branding (
    tenant_id  uuid        PRIMARY KEY REFERENCES tenants (id) ON DELETE CASCADE,
    name       text        NOT NULL CHECK (length(name) <= 100),
    logo       bytea       CHECK (length(logo) <= 204800),
    logo_type  text        CHECK (logo_type IN ('image/png', 'image/jpeg')),
    updated_at timestamptz NOT NULL DEFAULT now()
);

DO $$
DECLARE
    t text;
BEGIN
    FOREACH t IN ARRAY ARRAY['memberships', 'invitations', 'tenant_branding'] LOOP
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

-- A team sees the accounts of its invited members, and cannot change them.
CREATE POLICY members ON users FOR SELECT TO dbm_app
    USING (EXISTS (SELECT 1 FROM memberships m WHERE m.user_id = users.id
                   AND m.tenant_id = nullif(current_setting('app.tenant', true), '')::uuid));

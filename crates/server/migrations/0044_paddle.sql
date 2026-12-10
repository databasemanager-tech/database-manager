-- Plans bought as a Paddle subscription. One row per checkout we opened; Paddle fills in the
-- subscription when it is paid. The tenant always comes from this row, never from Paddle's
-- message, so nobody can pay onto someone else's team.
CREATE TABLE paddle_checkouts (
    transaction_id  text        PRIMARY KEY,
    tenant_id       uuid        NOT NULL REFERENCES tenants (id),
    plan            text        NOT NULL CHECK (plan IN ('plus', 'max')),
    subscription_id text        UNIQUE,
    customer_id     text,
    status          text,
    ends_at         timestamptz,
    cancels         boolean     NOT NULL DEFAULT false,
    created_at      timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX paddle_checkouts_tenant_idx ON paddle_checkouts (tenant_id, created_at DESC);
CREATE TRIGGER notify_change AFTER INSERT OR UPDATE OR DELETE ON paddle_checkouts FOR EACH ROW EXECUTE FUNCTION notify_change();
ALTER TABLE paddle_checkouts ENABLE ROW LEVEL SECURITY;
CREATE POLICY tenant_only ON paddle_checkouts TO dbm_app
    USING (tenant_id = nullif(current_setting('app.tenant', true), '')::uuid)
    WITH CHECK (tenant_id = nullif(current_setting('app.tenant', true), '')::uuid);

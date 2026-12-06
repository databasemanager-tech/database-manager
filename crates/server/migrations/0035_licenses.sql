-- Self-hosted license keys sold by the hosted service: bought by a team (Starter, per year)
-- or issued by the operator (any edition, also for someone without an account here). A key is
-- signed, not secret, so it is kept as text to be shown again.
ALTER TABLE orders DROP CONSTRAINT orders_plan_check,
    ADD CONSTRAINT orders_plan_check CHECK (plan IN ('plus', 'max', 'starter'));
ALTER TABLE plan_prices DROP CONSTRAINT plan_prices_plan_check,
    ADD CONSTRAINT plan_prices_plan_check CHECK (plan IN ('plus', 'max', 'starter'));

CREATE TABLE licenses (
    id         uuid        PRIMARY KEY,
    -- The team that bought it; empty when the operator issued it for someone else.
    tenant_id  uuid        REFERENCES tenants (id),
    edition    text        NOT NULL CHECK (edition IN ('starter', 'enterprise')),
    customer   text        NOT NULL CHECK (char_length(customer) BETWEEN 1 AND 200),
    expires_at timestamptz NOT NULL,
    key        text        NOT NULL,
    order_id   text        UNIQUE REFERENCES orders (id),
    created_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX licenses_tenant ON licenses (tenant_id, expires_at DESC);
CREATE INDEX licenses_created ON licenses (created_at DESC);
CREATE TRIGGER notify_change AFTER INSERT OR UPDATE OR DELETE ON licenses FOR EACH ROW EXECUTE FUNCTION notify_change();
ALTER TABLE licenses ENABLE ROW LEVEL SECURITY;
CREATE POLICY tenant_only ON licenses TO dbm_app
    USING (tenant_id = nullif(current_setting('app.tenant', true), '')::uuid)
    WITH CHECK (tenant_id = nullif(current_setting('app.tenant', true), '')::uuid);

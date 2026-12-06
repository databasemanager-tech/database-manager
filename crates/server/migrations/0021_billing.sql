-- Paid plans. `paid_until` NULL means the plan is set by the operator and never runs out;
-- a date means it was bought and falls back to Lite after it (plus a few days of grace).
ALTER TABLE tenants ADD COLUMN paid_until timestamptz;

CREATE TABLE orders (
    id         text PRIMARY KEY,
    tenant_id  uuid NOT NULL REFERENCES tenants (id),
    plan       text NOT NULL CHECK (plan IN ('plus', 'max')),
    amount     bigint NOT NULL CHECK (amount > 0),
    status     text NOT NULL DEFAULT 'pending' CHECK (status IN ('pending', 'paid', 'failed')),
    created_at timestamptz NOT NULL DEFAULT now(),
    paid_at    timestamptz
);
CREATE TRIGGER notify_change AFTER INSERT OR UPDATE OR DELETE ON orders FOR EACH ROW EXECUTE FUNCTION notify_change();
CREATE INDEX orders_tenant_idx ON orders (tenant_id, created_at DESC);

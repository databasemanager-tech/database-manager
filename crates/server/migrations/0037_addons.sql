-- Extra capacity bought on top of a paid plan (agents, databases, destinations, team
-- members), each purchase for 30 days. Prices are set by the operator; USD is only shown.
CREATE TABLE addon_prices (
    kind       text   PRIMARY KEY CHECK (kind IN ('agent', 'databases', 'destinations', 'users')),
    amount     bigint NOT NULL CHECK (amount BETWEEN 1000 AND 100000000),
    usd_cents  bigint CHECK (usd_cents BETWEEN 1 AND 10000000)
);
CREATE TRIGGER notify_change AFTER INSERT OR UPDATE OR DELETE ON addon_prices FOR EACH ROW EXECUTE FUNCTION notify_change();
ALTER TABLE addon_prices ENABLE ROW LEVEL SECURITY;
CREATE POLICY addon_prices_read ON addon_prices FOR SELECT TO dbm_app USING (true);

ALTER TABLE orders DROP CONSTRAINT orders_plan_check,
    ADD CONSTRAINT orders_plan_check CHECK (plan IN ('plus', 'max', 'starter', 'addon')),
    ADD COLUMN addon text CHECK (addon IN ('agent', 'databases', 'destinations', 'users')),
    ADD COLUMN qty   integer CHECK (qty BETWEEN 1 AND 100),
    ADD CONSTRAINT orders_addon CHECK ((plan = 'addon') = (addon IS NOT NULL AND qty IS NOT NULL));

CREATE TABLE tenant_addons (
    id        uuid        PRIMARY KEY,
    tenant_id uuid        NOT NULL REFERENCES tenants (id),
    kind      text        NOT NULL CHECK (kind IN ('agent', 'databases', 'destinations', 'users')),
    qty       integer     NOT NULL CHECK (qty BETWEEN 1 AND 100),
    until     timestamptz NOT NULL,
    order_id  text        NOT NULL UNIQUE REFERENCES orders (id),
    created_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX tenant_addons_tenant ON tenant_addons (tenant_id, until DESC);
CREATE TRIGGER notify_change AFTER INSERT OR UPDATE OR DELETE ON tenant_addons FOR EACH ROW EXECUTE FUNCTION notify_change();
ALTER TABLE tenant_addons ENABLE ROW LEVEL SECURITY;
CREATE POLICY tenant_only ON tenant_addons TO dbm_app
    USING (tenant_id = nullif(current_setting('app.tenant', true), '')::uuid)
    WITH CHECK (tenant_id = nullif(current_setting('app.tenant', true), '')::uuid);

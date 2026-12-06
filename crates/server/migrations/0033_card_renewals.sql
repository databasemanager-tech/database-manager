-- A plan paid by card can renew itself. Midtrans keeps the card; we keep its token (sealed
-- with the master key), the masked number to show, and how the last attempts went.
-- Removing the row stops the renewals; nothing else is charged without it.
ALTER TABLE orders ADD COLUMN auto_renew boolean NOT NULL DEFAULT false;

CREATE TABLE renewals (
    tenant_id   uuid        PRIMARY KEY REFERENCES tenants (id),
    plan        text        NOT NULL CHECK (plan IN ('plus', 'max')),
    card_token  bytea       NOT NULL,
    masked_card text        NOT NULL CHECK (char_length(masked_card) BETWEEN 1 AND 32),
    expires_at  timestamptz,
    failures    smallint    NOT NULL DEFAULT 0,
    tried_at    timestamptz,
    created_at  timestamptz NOT NULL DEFAULT now()
);
CREATE TRIGGER notify_change AFTER INSERT OR UPDATE OR DELETE ON renewals FOR EACH ROW EXECUTE FUNCTION notify_change();
ALTER TABLE renewals ENABLE ROW LEVEL SECURITY;
CREATE POLICY tenant_only ON renewals TO dbm_app
    USING (tenant_id = nullif(current_setting('app.tenant', true), '')::uuid)
    WITH CHECK (tenant_id = nullif(current_setting('app.tenant', true), '')::uuid);

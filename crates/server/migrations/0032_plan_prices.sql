-- Prices of the paid plans, set by the operator instead of the environment. A row without
-- dates is the regular price; a row with dates is a promotion that wins while it runs.
-- Orders keep their own amount, so a change never alters what a pending payment must be.
CREATE TABLE plan_prices (
    id         uuid        PRIMARY KEY,
    plan       text        NOT NULL CHECK (plan IN ('plus', 'max')),
    amount     bigint      NOT NULL CHECK (amount BETWEEN 1000 AND 100000000),
    label      text        CHECK (char_length(label) BETWEEN 1 AND 60),
    starts_at  timestamptz,
    ends_at    timestamptz,
    created_at timestamptz NOT NULL DEFAULT now(),
    CHECK ((starts_at IS NULL) = (ends_at IS NULL)),
    CHECK (ends_at > starts_at),
    CHECK (label IS NULL OR starts_at IS NOT NULL)
);
-- One regular price per plan.
CREATE UNIQUE INDEX plan_prices_regular ON plan_prices (plan) WHERE starts_at IS NULL;
CREATE INDEX plan_prices_plan ON plan_prices (plan, starts_at DESC);
CREATE TRIGGER notify_change AFTER INSERT OR UPDATE OR DELETE ON plan_prices FOR EACH ROW EXECUTE FUNCTION notify_change();
-- Not tenant data: read by anyone (the public price list), written only on the operator's pool.
ALTER TABLE plan_prices ENABLE ROW LEVEL SECURITY;
CREATE POLICY plan_prices_read ON plan_prices FOR SELECT TO dbm_app USING (true);

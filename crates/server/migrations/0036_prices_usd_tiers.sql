-- USD is only shown (the customer is always charged in rupiah), and a price may be a stage:
-- it holds while fewer than `upto` customers have paid for the plan, so the price rises as
-- the early places fill. Orders of a stage lock the tenant to that price for the same plan.
ALTER TABLE plan_prices
    ADD COLUMN usd_cents bigint CHECK (usd_cents BETWEEN 1 AND 10000000),
    ADD COLUMN upto      bigint CHECK (upto BETWEEN 1 AND 1000000);

DO $$
DECLARE c record;
BEGIN
    FOR c IN SELECT conname FROM pg_constraint
             WHERE conrelid = 'plan_prices'::regclass AND contype = 'c'
               AND pg_get_constraintdef(oid) LIKE '%label IS NULL%'
    LOOP
        EXECUTE format('ALTER TABLE plan_prices DROP CONSTRAINT %I', c.conname);
    END LOOP;
END $$;
-- A label names a promotion or a stage; a stage has no dates.
ALTER TABLE plan_prices
    ADD CONSTRAINT plan_prices_label CHECK (label IS NULL OR starts_at IS NOT NULL OR upto IS NOT NULL),
    ADD CONSTRAINT plan_prices_stage CHECK (upto IS NULL OR starts_at IS NULL);

DROP INDEX plan_prices_regular;
CREATE UNIQUE INDEX plan_prices_regular ON plan_prices (plan) WHERE starts_at IS NULL AND upto IS NULL;
CREATE UNIQUE INDEX plan_prices_stage ON plan_prices (plan, upto) WHERE upto IS NOT NULL;

ALTER TABLE orders ADD COLUMN locked boolean NOT NULL DEFAULT false;
ALTER TABLE tenants
    ADD COLUMN locked_plan   text,
    ADD COLUMN locked_amount bigint CHECK (locked_amount > 0),
    ADD CHECK ((locked_plan IS NULL) = (locked_amount IS NULL));

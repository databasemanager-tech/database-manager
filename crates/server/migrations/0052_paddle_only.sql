-- Paddle is the only payment provider, and it sends its own invoices. Everything that served
-- rupiah payments goes: saved cards, our numbered invoices, promotions and price stages.
-- Prices and order amounts are US cents from here on.

DO $$
BEGIN
    IF EXISTS (SELECT 1 FROM orders WHERE currency = 'IDR' AND status = 'paid') THEN
        RAISE EXCEPTION 'paid rupiah orders exist; export them before this migration';
    END IF;
END $$;
-- Unpaid rupiah orders can no longer be paid, and their amounts would read as cents.
DELETE FROM orders WHERE currency = 'IDR';

DROP TABLE renewals;

DROP TRIGGER number_invoice ON orders;
DROP FUNCTION number_invoice();
DROP TABLE invoice_counters;
ALTER TABLE orders
    DROP COLUMN invoice_no,
    DROP COLUMN tax_percent,
    DROP COLUMN provider,
    DROP COLUMN method,
    DROP COLUMN buyer_name,
    DROP COLUMN buyer_address,
    DROP COLUMN buyer_tax_id,
    DROP COLUMN auto_renew,
    DROP COLUMN locked,
    DROP COLUMN pay_url,
    DROP COLUMN replaced,
    DROP COLUMN currency;
ALTER TABLE tenants
    DROP COLUMN invoice_address,
    DROP COLUMN invoice_tax_id,
    DROP COLUMN locked_plan,
    DROP COLUMN locked_amount;

-- One dollar price per plan.
DELETE FROM plan_prices WHERE usd_cents IS NULL OR starts_at IS NOT NULL OR upto IS NOT NULL;
ALTER TABLE plan_prices
    DROP COLUMN amount,
    DROP COLUMN label,
    DROP COLUMN starts_at,
    DROP COLUMN ends_at,
    DROP COLUMN upto,
    ALTER COLUMN usd_cents SET NOT NULL,
    ADD CONSTRAINT plan_prices_plan_key UNIQUE (plan);

DELETE FROM addon_prices WHERE usd_cents IS NULL;
ALTER TABLE addon_prices
    DROP COLUMN amount,
    ALTER COLUMN usd_cents SET NOT NULL;

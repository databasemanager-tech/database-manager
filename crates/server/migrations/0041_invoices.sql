-- Numbered invoices. A number is given once, when an order is paid, from a counter per year
-- that never skips or repeats. The buyer's details and the tax rate are copied onto the order
-- then, so an invoice reads the same after the team changes its details.

ALTER TABLE tenants
    ADD COLUMN invoice_address text,
    ADD COLUMN invoice_tax_id  text;

ALTER TABLE orders
    ADD COLUMN invoice_no    text UNIQUE,
    ADD COLUMN tax_percent   smallint NOT NULL DEFAULT 0 CHECK (tax_percent BETWEEN 0 AND 100),
    ADD COLUMN provider      text,
    ADD COLUMN method        text,
    ADD COLUMN buyer_name    text,
    ADD COLUMN buyer_address text,
    ADD COLUMN buyer_tax_id  text;

CREATE TABLE invoice_counters (
    year integer PRIMARY KEY,
    last integer NOT NULL
);
-- Closed to requests: only the server's own connection (the owner) reads and writes it.
ALTER TABLE invoice_counters ENABLE ROW LEVEL SECURITY;

CREATE FUNCTION number_invoice() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    y integer := extract(year FROM NEW.paid_at AT TIME ZONE 'Asia/Jakarta');
    n integer;
BEGIN
    INSERT INTO invoice_counters (year, last) VALUES (y, 1)
        ON CONFLICT (year) DO UPDATE SET last = invoice_counters.last + 1
        RETURNING last INTO n;
    NEW.invoice_no := format('INV-%s-%s', y, lpad(n::text, 6, '0'));
    SELECT name, invoice_address, invoice_tax_id INTO NEW.buyer_name, NEW.buyer_address, NEW.buyer_tax_id
        FROM tenants WHERE id = NEW.tenant_id;
    RETURN NEW;
END $$;

-- Existing paid orders get their numbers in the order they were paid.
DO $$
DECLARE o record; y integer; n integer;
BEGIN
    FOR o IN SELECT id, paid_at FROM orders WHERE status = 'paid' AND paid_at IS NOT NULL ORDER BY paid_at, id LOOP
        y := extract(year FROM o.paid_at AT TIME ZONE 'Asia/Jakarta');
        INSERT INTO invoice_counters (year, last) VALUES (y, 1)
            ON CONFLICT (year) DO UPDATE SET last = invoice_counters.last + 1 RETURNING last INTO n;
        UPDATE orders SET invoice_no = format('INV-%s-%s', y, lpad(n::text, 6, '0')),
            buyer_name = (SELECT name FROM tenants WHERE id = orders.tenant_id)
            WHERE id = o.id;
    END LOOP;
END $$;

CREATE TRIGGER number_invoice BEFORE UPDATE OF status ON orders
    FOR EACH ROW WHEN (NEW.status = 'paid' AND OLD.status IS DISTINCT FROM 'paid')
    EXECUTE FUNCTION number_invoice();

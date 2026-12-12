-- One-time purchases (add-ons, Starter license) can be paid in dollars through Paddle. Their
-- amount is in cents, Paddle sends the receipt, so they get no invoice number of ours.
ALTER TABLE orders
    ADD COLUMN currency   text NOT NULL DEFAULT 'IDR' CHECK (currency IN ('IDR', 'USD')),
    ADD COLUMN paddle_txn text UNIQUE;
DROP TRIGGER number_invoice ON orders;
CREATE TRIGGER number_invoice BEFORE UPDATE OF status ON orders
    FOR EACH ROW WHEN (NEW.status = 'paid' AND OLD.status IS DISTINCT FROM 'paid' AND NEW.currency = 'IDR')
    EXECUTE FUNCTION number_invoice();

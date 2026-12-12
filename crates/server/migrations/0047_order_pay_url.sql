-- Midtrans' payment page for an order, so one left unpaid can be opened again. `replaced` marks
-- an order we closed for a newer one: money that still arrives for it counts.
ALTER TABLE orders
    ADD COLUMN pay_url  text,
    ADD COLUMN replaced boolean NOT NULL DEFAULT false;

-- How far the reminders about a bought plan running out have got: 0 none, 1 seven days
-- before, 2 one day before, 3 it ran out (in grace). A payment starts over at 0.
ALTER TABLE tenants ADD COLUMN renewal_notice smallint NOT NULL DEFAULT 0 CHECK (renewal_notice BETWEEN 0 AND 3);

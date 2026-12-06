-- The zone this person wants dates shown in. Empty follows the device they sign in from.
ALTER TABLE users ADD COLUMN timezone text NOT NULL DEFAULT '' CHECK (length(timezone) <= 64);

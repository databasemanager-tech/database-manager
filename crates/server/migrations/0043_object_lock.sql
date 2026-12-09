-- S3 Object Lock for new backups of a destination (the agent applies what its sealed copy of
-- the destination says), and when each stored file stops being locked, as the agent reported it.
ALTER TABLE destinations
    ADD COLUMN lock_mode text NOT NULL DEFAULT '' CHECK (lock_mode IN ('', 'governance', 'compliance')),
    ADD COLUMN lock_days int NOT NULL DEFAULT 0 CHECK (lock_days BETWEEN 0 AND 3650);
ALTER TABLE snapshots ADD COLUMN locked_until timestamptz;

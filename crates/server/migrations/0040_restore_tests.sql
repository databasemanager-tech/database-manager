-- A backup entry can ask for its newest backup to be restored into a scratch database now and
-- then, which is dropped again. Only a restore that works proves a backup can be used.
ALTER TABLE backup_configs
    ADD COLUMN restore_test boolean NOT NULL DEFAULT false,
    ADD COLUMN restore_tested_at timestamptz,
    ADD COLUMN restore_test_ok boolean;
-- The agent drops the database a scratch restore made once it has succeeded.
ALTER TABLE jobs ADD COLUMN scratch boolean NOT NULL DEFAULT false;

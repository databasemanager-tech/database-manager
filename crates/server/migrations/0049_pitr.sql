-- Point-in-time recovery: an incremental entry may follow a whole PostgreSQL cluster by its
-- write-ahead log instead of by changed blocks.
ALTER TABLE backup_configs ADD COLUMN wal boolean NOT NULL DEFAULT false;
ALTER TABLE backup_configs ADD CONSTRAINT backup_configs_wal_check CHECK (NOT wal OR base_id IS NOT NULL);

ALTER TABLE jobs DROP CONSTRAINT jobs_kind_check;
ALTER TABLE jobs ADD CONSTRAINT jobs_kind_check CHECK (kind IN
    ('backup', 'restore', 'test_database', 'test_destination', 'test_ssh', 'delete_snapshot',
     'presign_snapshot', 'verify_snapshot', 'copy_snapshot', 'drop_slot'));

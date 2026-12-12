-- Indexes and autovacuum settings for large installations. Measured with a million jobs.

-- The verification run looks for the oldest unchecked backup of each team, every few seconds.
-- "Never checked" and "checked long ago" are each a range of these indexes.
CREATE INDEX snapshots_verify_idx ON snapshots (tenant_id, verified_at NULLS FIRST, created_at DESC);
CREATE INDEX snapshot_copies_verify_idx ON snapshot_copies (tenant_id, verified_at NULLS FIRST, created_at DESC);

-- "Is this team already running one" stays tiny however long the job history gets.
CREATE INDEX jobs_active_idx ON jobs (tenant_id, kind) WHERE status IN ('pending', 'running');

-- Finding the backup a job made.
CREATE INDEX snapshots_job_idx ON snapshots (job_id);

-- Deleting a database server, destination or SSH connection otherwise reads every job.
CREATE INDEX jobs_server_idx ON jobs (server_id) WHERE server_id IS NOT NULL;
CREATE INDEX jobs_destination_idx ON jobs (destination_id) WHERE destination_id IS NOT NULL;
CREATE INDEX jobs_ssh_idx ON jobs (ssh_config_id) WHERE ssh_config_id IS NOT NULL;

-- Stored size per destination and in total, answered from the index.
CREATE INDEX snapshots_destination_size_idx ON snapshots (destination_id) INCLUDE (size);
DROP INDEX snapshots_destination_idx;

-- Backups per day across every team.
CREATE INDEX jobs_backup_time_idx ON jobs (created_at) INCLUDE (status) WHERE kind = 'backup';

-- Vacuum and analyze the growing tables sooner than the default of 20% changed rows.
ALTER TABLE jobs SET (fillfactor = 90, autovacuum_vacuum_scale_factor = 0.05,
    autovacuum_analyze_scale_factor = 0.02);
ALTER TABLE snapshots SET (autovacuum_vacuum_scale_factor = 0.05, autovacuum_analyze_scale_factor = 0.02);
ALTER TABLE job_logs SET (autovacuum_vacuum_scale_factor = 0.05, autovacuum_analyze_scale_factor = 0.02,
    autovacuum_vacuum_insert_scale_factor = 0.05);
ALTER TABLE audit_logs SET (autovacuum_vacuum_scale_factor = 0.05, autovacuum_analyze_scale_factor = 0.02,
    autovacuum_vacuum_insert_scale_factor = 0.05);
-- Heartbeats rewrite these rows all day; free space on the page avoids new index entries.
ALTER TABLE agents SET (fillfactor = 70);

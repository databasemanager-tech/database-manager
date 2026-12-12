-- Performance audit of the DB Manager database. Reads only, apart from the extension.
--   docker compose exec -T db psql -U dbm -d dbm < deploy/db-audit.sql
CREATE EXTENSION IF NOT EXISTS pg_stat_statements;
\pset pager off

\echo '== Size, connections and cache hit ratio'
SELECT pg_size_pretty(pg_database_size(current_database())) AS size,
       (SELECT count(*) FROM pg_stat_activity WHERE datname = current_database()) AS connections,
       current_setting('max_connections') AS max_connections,
       round(100.0 * blks_hit / nullif(blks_hit + blks_read, 0), 2) AS cache_hit_pct,
       temp_files, pg_size_pretty(temp_bytes) AS temp_bytes, deadlocks
FROM pg_stat_database WHERE datname = current_database();

\echo '== Queries that cost the most time'
SELECT calls, round(total_exec_time) AS total_ms, round(mean_exec_time::numeric, 2) AS mean_ms,
       rows, left(regexp_replace(query, '\s+', ' ', 'g'), 120) AS query
FROM pg_stat_statements
WHERE dbid = (SELECT oid FROM pg_database WHERE datname = current_database())
ORDER BY total_exec_time DESC LIMIT 15;

\echo '== Largest tables'
SELECT relname, n_live_tup AS rows, pg_size_pretty(pg_table_size(relid)) AS data,
       pg_size_pretty(pg_indexes_size(relid)) AS indexes
FROM pg_stat_user_tables ORDER BY pg_total_relation_size(relid) DESC LIMIT 10;

\echo '== Tables read without an index (worth a look when large)'
SELECT relname, seq_scan, seq_tup_read, idx_scan, n_live_tup AS rows
FROM pg_stat_user_tables WHERE seq_scan > 0 AND n_live_tup > 10000
ORDER BY seq_tup_read DESC LIMIT 10;

\echo '== Indexes never used since the statistics were reset'
SELECT s.relname, s.indexrelname, pg_size_pretty(pg_relation_size(s.indexrelid)) AS size
FROM pg_stat_user_indexes s JOIN pg_index i ON i.indexrelid = s.indexrelid
WHERE s.idx_scan = 0 AND NOT i.indisunique
ORDER BY pg_relation_size(s.indexrelid) DESC LIMIT 15;

\echo '== Dead rows, vacuum and analyze'
SELECT relname, n_dead_tup AS dead, round(100.0 * n_dead_tup / nullif(n_live_tup + n_dead_tup, 0), 1) AS dead_pct,
       last_autovacuum::timestamp(0), last_autoanalyze::timestamp(0)
FROM pg_stat_user_tables ORDER BY n_dead_tup DESC LIMIT 10;

\echo '== Transaction ID age (act well before 2 billion)'
SELECT datname, age(datfrozenxid) AS xid_age FROM pg_database WHERE datname = current_database();

\echo '== Running longer than a minute, or blocked'
SELECT pid, state, now() - xact_start AS in_transaction, wait_event_type, wait_event,
       pg_blocking_pids(pid) AS blocked_by, left(query, 100) AS query
FROM pg_stat_activity
WHERE datname = current_database() AND pid <> pg_backend_pid()
  AND (now() - xact_start > interval '1 minute' OR cardinality(pg_blocking_pids(pid)) > 0);

-- What a backup entry is meant to achieve, so the recovery report can say when it does not.
-- NULL means no target. Minutes, up to a year.
ALTER TABLE backup_configs
    ADD COLUMN rpo_target_mins int CHECK (rpo_target_mins BETWEEN 1 AND 525600),
    ADD COLUMN rto_target_mins int CHECK (rto_target_mins BETWEEN 1 AND 525600);

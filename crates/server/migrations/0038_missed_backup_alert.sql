-- A scheduled backup that no agent has picked up for a while is a backup that did not happen.
-- It is told once per job; the agent-offline alert says who is gone, this one says what was missed.
ALTER TABLE jobs ADD COLUMN missed_alerted boolean NOT NULL DEFAULT false;

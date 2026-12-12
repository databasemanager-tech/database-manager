-- A token may change backup entries only when its owner ticks it; tokens made before cannot.
ALTER TABLE api_tokens ADD COLUMN configure boolean NOT NULL DEFAULT false;

-- Two-step verification. `users.mfa_at`: when it was turned on. `sessions.mfa_at`: when this
-- session last passed the second step; NULL means only the first (password or provider).
ALTER TABLE users ADD COLUMN mfa_at timestamptz;
ALTER TABLE sessions ADD COLUMN mfa_at timestamptz;

CREATE TABLE mfa_factors (
    id           uuid        PRIMARY KEY,
    user_id      uuid        NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    kind         text        NOT NULL CHECK (kind IN ('totp', 'passkey')),
    name         text        NOT NULL,
    -- Sealed with the master key: the TOTP secret, or the passkey.
    secret       bytea       NOT NULL,
    -- The last TOTP time step accepted, so a code works only once.
    last_step    bigint      NOT NULL DEFAULT 0,
    created_at   timestamptz NOT NULL DEFAULT now(),
    last_used_at timestamptz
);
CREATE INDEX mfa_factors_user ON mfa_factors (user_id);

CREATE TABLE mfa_recovery_codes (
    user_id   uuid  NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    code_hash bytea NOT NULL,
    used_at   timestamptz,
    PRIMARY KEY (user_id, code_hash)
);

-- The one enrolment or passkey challenge a session is in the middle of.
CREATE TABLE mfa_pending (
    session_hash bytea       PRIMARY KEY REFERENCES sessions (token_hash) ON DELETE CASCADE,
    data         bytea       NOT NULL,
    expires_at   timestamptz NOT NULL
);

-- Sign-in work only: no policy for dbm_app.
ALTER TABLE mfa_factors ENABLE ROW LEVEL SECURITY;
ALTER TABLE mfa_recovery_codes ENABLE ROW LEVEL SECURITY;
ALTER TABLE mfa_pending ENABLE ROW LEVEL SECURITY;

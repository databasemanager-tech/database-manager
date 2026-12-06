-- Sign-ups wait here until the owner of the address opens the link we mailed. Nothing is
-- created before that, and the password is already hashed.
CREATE TABLE signups (
    token_hash    bytea PRIMARY KEY,
    email         text NOT NULL UNIQUE,
    company       text NOT NULL,
    name          text NOT NULL,
    password_hash text NOT NULL,
    created_at    timestamptz NOT NULL DEFAULT now(),
    expires_at    timestamptz NOT NULL
);

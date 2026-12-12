-- Central sign-in with Google and GitHub.

-- Only an address its owner has proven may be signed in to through Google or GitHub. An
-- account an administrator typed in is not: whoever typed it could have used anybody's address.
ALTER TABLE users ADD COLUMN email_verified_at timestamptz;
UPDATE users SET email_verified_at = created_at;

CREATE TABLE user_identities (
    provider   text        NOT NULL CHECK (provider IN ('google', 'github')),
    subject    text        NOT NULL,
    user_id    uuid        NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    created_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (provider, subject)
);
CREATE INDEX user_identities_user ON user_identities (user_id);

-- Short-lived, single-use steps of a sign-in. Only the hash of each token is kept.
CREATE TABLE auth_flows (
    token_hash bytea PRIMARY KEY,
    kind       text        NOT NULL CHECK (kind IN ('oauth', 'join', 'handoff')),
    data       jsonb       NOT NULL,
    expires_at timestamptz NOT NULL
);
CREATE INDEX auth_flows_expires ON auth_flows (expires_at);

-- Used before a tenant is known: no policy for dbm_app.
ALTER TABLE user_identities ENABLE ROW LEVEL SECURITY;
ALTER TABLE auth_flows ENABLE ROW LEVEL SECURITY;

-- A changed address is unproven again, and whoever signed in with the old one is let go.
-- SECURITY DEFINER: the change is made by dbm_app, which cannot see user_identities.
CREATE FUNCTION forget_identities() RETURNS trigger
    LANGUAGE plpgsql SECURITY DEFINER SET search_path = public AS $$
BEGIN
    NEW.email_verified_at := NULL;
    DELETE FROM user_identities WHERE user_id = OLD.id;
    RETURN NEW;
END $$;
CREATE TRIGGER users_email_changed BEFORE UPDATE OF email ON users
    FOR EACH ROW WHEN (OLD.email IS DISTINCT FROM NEW.email)
    EXECUTE FUNCTION forget_identities();

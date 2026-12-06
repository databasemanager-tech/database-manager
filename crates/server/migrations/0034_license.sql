-- The self-hosted license key, at most one per installation. Not secret: it is signed by the
-- vendor and only says what the installation may use, so it is kept as plain text.
CREATE TABLE license (
    id           smallint    PRIMARY KEY CHECK (id = 1),
    key          text        NOT NULL CHECK (char_length(key) BETWEEN 1 AND 4096),
    installed_at timestamptz NOT NULL DEFAULT now(),
    installed_by uuid        REFERENCES users (id) ON DELETE SET NULL
);
CREATE TRIGGER notify_change AFTER INSERT OR UPDATE OR DELETE ON license FOR EACH ROW EXECUTE FUNCTION notify_change();
-- Not tenant data: read by every team, written only on the system pool.
ALTER TABLE license ENABLE ROW LEVEL SECURITY;
CREATE POLICY license_read ON license FOR SELECT TO dbm_app USING (true);

-- The people who run this installation, as opposed to the administrators of one tenant, and
-- a way to switch a tenant off without deleting anything.
ALTER TABLE users ADD COLUMN platform_admin boolean NOT NULL DEFAULT false;
ALTER TABLE tenants ADD COLUMN suspended_at timestamptz;

-- A changed address also ends the reset links mailed to the old one, so a link cannot
-- prove an address its holder never read.
CREATE OR REPLACE FUNCTION forget_identities() RETURNS trigger
    LANGUAGE plpgsql SECURITY DEFINER SET search_path = public AS $$
BEGIN
    NEW.email_verified_at := NULL;
    DELETE FROM user_identities WHERE user_id = OLD.id;
    DELETE FROM password_resets WHERE user_id = OLD.id;
    RETURN NEW;
END $$;

-- Whether the account can do something its home team did not give it. Such an account's
-- address is not the home team's to change: whoever holds it can take the account over.
-- SECURITY DEFINER: dbm_app cannot see the memberships of other teams.
CREATE FUNCTION reaches_beyond_home(account uuid) RETURNS boolean
    LANGUAGE sql STABLE SECURITY DEFINER SET search_path = public AS $$
    SELECT EXISTS (SELECT 1 FROM memberships WHERE user_id = account)
        OR EXISTS (SELECT 1 FROM users WHERE id = account AND platform_admin)
$$;

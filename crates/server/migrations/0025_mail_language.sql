-- The language of the mails a person gets (sign-up, reset, renewal reminders): the one the
-- web app was in when they last signed in. Anything but 'id' reads English.
ALTER TABLE users ADD COLUMN lang text NOT NULL DEFAULT 'en' CHECK (lang IN ('en', 'id'));
ALTER TABLE signups ADD COLUMN lang text NOT NULL DEFAULT 'en' CHECK (lang IN ('en', 'id'));

-- A person who never chose a language has none (NULL), so the web app keeps what the
-- browser uses instead of taking a default we made up. 'en' was that default, so it cannot
-- be told from a choice and is cleared; mails to such people read English either way.
ALTER TABLE users ALTER COLUMN lang DROP NOT NULL;
ALTER TABLE users ALTER COLUMN lang SET DEFAULT NULL;
UPDATE users SET lang = NULL WHERE lang = 'en';

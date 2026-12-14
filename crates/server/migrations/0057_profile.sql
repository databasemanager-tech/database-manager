-- What people say about themselves, how they like the app to look, and where they are signed in.
ALTER TABLE users
    ADD COLUMN job_title   text  NOT NULL DEFAULT '' CHECK (length(job_title) <= 80),
    ADD COLUMN phone       text  NOT NULL DEFAULT '' CHECK (length(phone) <= 32),
    -- Empty until chosen: the browser keeps its own choice.
    ADD COLUMN appearance  text  NOT NULL DEFAULT '' CHECK (appearance IN ('', 'system', 'light', 'dark')),
    ADD COLUMN accent      text  NOT NULL DEFAULT '' CHECK (accent IN ('', 'indigo', 'emerald', 'rose', 'amber')),
    ADD COLUMN avatar      bytea CHECK (length(avatar) <= 131072),
    ADD COLUMN avatar_type text,
    ADD COLUMN avatar_at   timestamptz;

-- `id` names a session to its owner without showing anything that could be used as it.
ALTER TABLE sessions
    ADD COLUMN id         uuid        NOT NULL DEFAULT uuidv7(),
    ADD COLUMN created_at timestamptz NOT NULL DEFAULT now(),
    ADD COLUMN seen_at    timestamptz,
    ADD COLUMN ip         text        NOT NULL DEFAULT '',
    ADD COLUMN user_agent text        NOT NULL DEFAULT '';
CREATE UNIQUE INDEX sessions_id_idx ON sessions (id);

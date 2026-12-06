-- Link mails sent per address (sign-up and password reset), so one address cannot be mailed
-- more than a few times a day however many visitors ask. Used before a tenant is known:
-- no policy for dbm_app, so a request can never read or write it.
CREATE TABLE mail_sends (
    email   text        NOT NULL,
    sent_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX mail_sends_email ON mail_sends (email, sent_at);
CREATE INDEX mail_sends_sent_at ON mail_sends (sent_at);
ALTER TABLE mail_sends ENABLE ROW LEVEL SECURITY;

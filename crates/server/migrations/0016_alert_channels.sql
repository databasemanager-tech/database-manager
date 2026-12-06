-- Slack and e-mail join Telegram and Mattermost.
ALTER TABLE notification_channels DROP CONSTRAINT notification_channels_kind_check;
ALTER TABLE notification_channels
    ADD CONSTRAINT notification_channels_kind_check
    CHECK (kind IN ('telegram', 'mattermost', 'slack', 'email'));

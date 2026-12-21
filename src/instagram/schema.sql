CREATE TABLE IF NOT EXISTS scrap_instagram_accounts (
    id TEXT PRIMARY KEY, ordinal BIGSERIAL UNIQUE NOT NULL,
    username TEXT UNIQUE, user_id TEXT UNIQUE, android_authorization TEXT UNIQUE,
    proxy_url TEXT NOT NULL DEFAULT '', egress_ip TEXT NOT NULL DEFAULT '',
    dead BOOLEAN NOT NULL DEFAULT false, dead_reason TEXT, dead_at TIMESTAMPTZ,
    created_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp()
);
ALTER TABLE scrap_instagram_accounts
    ADD COLUMN IF NOT EXISTS device JSONB,
    ADD COLUMN IF NOT EXISTS cookies JSONB,
    ADD COLUMN IF NOT EXISTS login_credentials JSONB,
    ALTER COLUMN android_authorization DROP NOT NULL,
    ADD COLUMN IF NOT EXISTS cooldown_until TIMESTAMPTZ,
    ADD COLUMN IF NOT EXISTS session_state JSONB;
CREATE TABLE IF NOT EXISTS scrap_instagram_attempts (
    id UUID PRIMARY KEY, source_id TEXT NOT NULL, legacy_used BOOLEAN NOT NULL DEFAULT false,
    succeeded BOOLEAN, error_code TEXT, created_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp(),
    finished_at TIMESTAMPTZ
);

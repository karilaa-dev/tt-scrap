CREATE TABLE IF NOT EXISTS scrap_ownership (
    singleton BOOLEAN PRIMARY KEY CHECK(singleton),
    token UUID NOT NULL
);
CREATE TABLE IF NOT EXISTS scrap_proxies (
    id BIGSERIAL PRIMARY KEY,
    server_key TEXT NOT NULL UNIQUE,
    proxy_url TEXT,
    created_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp()
);
CREATE TABLE IF NOT EXISTS scrap_identities (
    id UUID PRIMARY KEY,
    proxy_id BIGINT NOT NULL REFERENCES scrap_proxies(id),
    ordinal SMALLINT NOT NULL CHECK(ordinal BETWEEN 0 AND 9),
    session JSONB NOT NULL,
    assignment_count BIGINT NOT NULL DEFAULT 0 CHECK(assignment_count >= 0),
    revision BIGINT NOT NULL DEFAULT 0 CHECK(revision >= 0),
    last_used_at TIMESTAMPTZ,
    created_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp(),
    UNIQUE(proxy_id,ordinal)
);
ALTER TABLE scrap_identities ADD COLUMN IF NOT EXISTS revision BIGINT NOT NULL DEFAULT 0;
ALTER TABLE scrap_identities ADD COLUMN IF NOT EXISTS health JSONB NOT NULL DEFAULT '{}'::jsonb;
ALTER TABLE scrap_proxies ADD COLUMN IF NOT EXISTS health JSONB NOT NULL DEFAULT '{}'::jsonb;
UPDATE scrap_identities SET session=jsonb_set(session,'{identity,deviceToken}','""'::jsonb),
    revision=revision+1,updated_at=clock_timestamp()
WHERE session->'identity'->>'kind'='registered' AND NOT(session->'identity' ? 'deviceToken');
-- Only the original eager pool's never-used placeholders can be discarded.
DELETE FROM scrap_identities WHERE assignment_count=0 AND last_used_at IS NULL
    AND session->'identity'->>'kind'='local'
    AND (session->'sdk' IS NULL OR session->'sdk'='null'::jsonb)
    AND NOT(session->'identity' ? 'deviceId') AND NOT(session->'identity' ? 'installId');

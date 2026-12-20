INSERT INTO scrap_identities AS t
    (id, proxy_id, ordinal, session, assignment_count, revision, health, last_used_at)
SELECT id, proxy_id, ordinal, session, assignments, 1, health, finished
FROM jsonb_to_recordset($1::jsonb) AS s(
    id UUID, proxy_id BIGINT, ordinal SMALLINT, session JSONB,
    assignments BIGINT, health JSONB, finished TIMESTAMPTZ
)
ON CONFLICT(id) DO UPDATE SET
    session=EXCLUDED.session,
    assignment_count=EXCLUDED.assignment_count,
    revision=t.revision+1,
    health=EXCLUDED.health,
    last_used_at=EXCLUDED.last_used_at,
    updated_at=clock_timestamp()
WHERE t.proxy_id=EXCLUDED.proxy_id AND t.ordinal=EXCLUDED.ordinal

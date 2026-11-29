CREATE TABLE reviews (
    account TEXT NOT NULL,
    digest TEXT NOT NULL,
    folder TEXT NOT NULL,
    verdict TEXT NOT NULL CHECK (verdict IN ('confirmed', 'rejected')),
    ts REAL NOT NULL,
    PRIMARY KEY (account, digest, folder)
);

CREATE TABLE suggestions (
    id INTEGER PRIMARY KEY,
    account TEXT NOT NULL,
    digest TEXT NOT NULL,
    folder TEXT NOT NULL,
    source TEXT NOT NULL,
    confidence REAL,
    created REAL NOT NULL,
    resolved TEXT CHECK (resolved IN ('moved', 'kept', 'dismissed')),
    resolved_at REAL,
    UNIQUE (account, digest, folder)
);

DROP VIEW training_messages;
CREATE VIEW training_messages AS
SELECT m.* FROM filed_messages m
WHERE lower(m.folder) != 'misc' AND lower(m.folder) NOT LIKE 'misc/%'
AND NOT EXISTS (
    SELECT 1 FROM reviews r
    WHERE r.account = m.account AND r.digest = m.digest AND r.folder = m.folder AND r.verdict = 'rejected'
)
AND (
    EXISTS (
        SELECT 1 FROM reviews r
        WHERE r.account = m.account AND r.digest = m.digest AND r.folder = m.folder AND r.verdict = 'confirmed'
    )
    OR NOT EXISTS (
        SELECT 1 FROM decisions d JOIN messages source ON source.id = d.message_id
        WHERE source.account = m.account AND source.digest = m.digest
        AND d.apply_state = 'done' AND d.action = 'file' AND d.dest = m.folder
        AND d.stage NOT IN ('manual', 'refile')
    )
)
AND NOT EXISTS (
    SELECT 1 FROM filed_messages other
    WHERE other.account = m.account AND other.digest = m.digest AND other.folder != m.folder
)
AND m.id = (
    SELECT MAX(copy.id) FROM filed_messages copy
    WHERE copy.account = m.account AND copy.digest = m.digest
);

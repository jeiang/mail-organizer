CREATE TABLE route_nodes (
    account TEXT NOT NULL,
    key TEXT NOT NULL,
    parent TEXT,
    position INTEGER NOT NULL,
    question TEXT NOT NULL DEFAULT '',
    description TEXT NOT NULL DEFAULT '',
    folder TEXT,
    PRIMARY KEY (account, key)
);

ALTER TABLE ai_verdicts ADD COLUMN confidence REAL;

-- Set for answers about mail already filed, which do not show how well new mail is routed.
ALTER TABLE ai_verdicts ADD COLUMN recheck INTEGER NOT NULL DEFAULT 0;

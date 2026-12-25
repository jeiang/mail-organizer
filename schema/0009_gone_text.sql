-- Mail that is gone keeps its row for the history, without its text.
DELETE FROM message_fts WHERE rowid IN (SELECT id FROM messages WHERE gone_at IS NOT NULL);
UPDATE messages SET card = NULL WHERE gone_at IS NOT NULL;

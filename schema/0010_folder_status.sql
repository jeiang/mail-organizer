-- The folder's STATUS when its last complete sync started; the same answer again means nothing changed.
ALTER TABLE mailboxes ADD COLUMN status TEXT;

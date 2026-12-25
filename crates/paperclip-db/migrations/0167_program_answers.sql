-- What programs say with an answer (P57): labels, by which name they work, and
-- that it is not to be passed on to other places.
ALTER TABLE issue_comments ADD COLUMN kv_labels TEXT NOT NULL DEFAULT '{}';
ALTER TABLE issue_comments ADD COLUMN actor_profile TEXT;
ALTER TABLE issue_comments ADD COLUMN no_sync INTEGER NOT NULL DEFAULT 0;

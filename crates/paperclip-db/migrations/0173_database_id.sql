-- Which database this is, wherever its file lies. Copies of it have that in
-- their names, so that no other database takes them for its own (P68). It is
-- given when it is first asked for.
ALTER TABLE instance_settings ADD COLUMN database_id TEXT;

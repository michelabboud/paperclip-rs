-- P10 S5d: what the task of a run said when only the routine's person, or
-- the routine itself, had a say in it. Such a run may use that person's own
-- secrets, for as long as the task still says the same.
ALTER TABLE routine_runs ADD COLUMN own_words_mark TEXT;

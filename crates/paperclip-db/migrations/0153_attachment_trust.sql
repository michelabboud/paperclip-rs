-- How far to trust a file that a run attached (W2-07), as for comments and
-- documents.
ALTER TABLE issue_attachments ADD COLUMN source_trust TEXT;

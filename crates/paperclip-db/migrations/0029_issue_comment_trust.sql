-- Issue comment sourceTrust (Phase 11 contract S1.6, migration
-- 0029): server-derived low-trust stamp on issue comments, TEXT
-- JSON NULL when standard/board-authored. `documents.source_trust`
-- already exists (0010); `issues.source_trust` stays deferred.

ALTER TABLE issue_comments ADD COLUMN source_trust TEXT;

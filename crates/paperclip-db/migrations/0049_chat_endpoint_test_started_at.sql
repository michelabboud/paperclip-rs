-- Phase 26 C1 (contract E26-5, migration 0049): setup-test
-- start stamp on chat_endpoints. NULL = no setup test in
-- flight (fresh endpoint, or cleared by finish). House TEXT
-- style; PG mirror sealed deferred like 0034-0048.
ALTER TABLE chat_endpoints ADD COLUMN test_started_at TEXT;

-- P10 S5c: deliveries a webhook got while it was being tested. The same one
-- sent again later is still a test, and starts nothing.
CREATE TABLE routine_webhook_test_receipts (
  trigger_id TEXT NOT NULL REFERENCES routine_triggers (id) ON DELETE CASCADE,
  delivery_key_hash TEXT NOT NULL,
  company_id TEXT NOT NULL REFERENCES companies (id),
  created_at TEXT NOT NULL,
  PRIMARY KEY (trigger_id, delivery_key_hash)
);

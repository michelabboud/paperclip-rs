-- Budgets that hold (P92).

-- How much of a budget is held for each run while it works.
ALTER TABLE budget_policies ADD COLUMN reservation_sub_cents BIGINT NOT NULL DEFAULT 0
  CHECK (reservation_sub_cents >= 0);

-- Until now nobody could say what to do about usage without a price, and it
-- stopped nobody. So it stays for these.
UPDATE budget_policies SET unpriced_usage_policy = 'allow';

-- There were two names for a month. Where both are set the last one counts, as
-- before. The other stays, but does nothing any more.
UPDATE budget_policies SET window_kind = 'replaced', is_active = 0
WHERE window_kind IN ('month', 'calendar_month_utc') AND EXISTS (
  SELECT 1 FROM budget_policies o
  WHERE o.company_id = budget_policies.company_id AND o.scope_type = budget_policies.scope_type
    AND o.scope_id = budget_policies.scope_id AND o.metric = budget_policies.metric
    AND o.window_kind IN ('month', 'calendar_month_utc')
    AND (o.updated_at > budget_policies.updated_at
      OR (o.updated_at = budget_policies.updated_at AND o.id > budget_policies.id)));
UPDATE budget_policies SET window_kind = 'calendar_month_utc' WHERE window_kind = 'month';

-- The limit at the company was kept beside its budget. The lower one holds.
UPDATE budget_policies SET amount_cents = (
  SELECT c.budget_monthly_cents FROM companies c WHERE c.id = budget_policies.scope_id)
WHERE scope_type = 'company' AND window_kind = 'calendar_month_utc' AND EXISTS (
  SELECT 1 FROM companies c WHERE c.id = budget_policies.scope_id AND c.budget_monthly_cents > 0
    AND c.budget_monthly_cents < budget_policies.amount_cents);

CREATE INDEX IF NOT EXISTS budget_reservations_held_run_idx
  ON budget_reservations (run_id) WHERE state = 'held';

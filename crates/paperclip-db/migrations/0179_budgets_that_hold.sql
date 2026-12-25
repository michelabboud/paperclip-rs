-- Budgets that hold (P92).

-- How much of a budget is held for each run while it works.
ALTER TABLE budget_policies ADD COLUMN reservation_sub_cents BIGINT NOT NULL DEFAULT 0
  CHECK (reservation_sub_cents >= 0);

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

-- The limit at the company stopped every run, whatever its budget said. A budget
-- that stops work and is lower was meant to, too; else it is taken from there.
UPDATE budget_policies SET
  amount_cents = CASE
    WHEN window_kind = 'calendar_month_utc' AND is_active = 1 AND hard_stop_enabled = 1
      AND amount_cents > 0 AND amount_cents < (
        SELECT c.budget_monthly_cents FROM companies c WHERE c.id = budget_policies.scope_id)
    THEN amount_cents
    ELSE (SELECT c.budget_monthly_cents FROM companies c WHERE c.id = budget_policies.scope_id)
  END,
  is_active = 1, hard_stop_enabled = 1
WHERE scope_type = 'company' AND window_kind IN ('month', 'calendar_month_utc') AND EXISTS (
  SELECT 1 FROM companies c WHERE c.id = budget_policies.scope_id AND c.budget_monthly_cents > 0);
-- `month` was only ever written with it, so that no limit there is none.
UPDATE budget_policies SET amount_cents = 0, is_active = 0
WHERE scope_type = 'company' AND window_kind = 'month' AND EXISTS (
  SELECT 1 FROM companies c WHERE c.id = budget_policies.scope_id AND c.budget_monthly_cents <= 0);
UPDATE budget_policies SET window_kind = 'calendar_month_utc' WHERE window_kind = 'month';

-- A limit that only stood at a company or an agent.
INSERT INTO budget_policies (id, company_id, scope_type, scope_id, window_kind, amount_cents,
  created_at, updated_at)
SELECT c.id, c.id, 'company', c.id, 'calendar_month_utc', c.budget_monthly_cents,
  c.updated_at, c.updated_at
FROM companies c WHERE c.budget_monthly_cents > 0 AND NOT EXISTS (
  SELECT 1 FROM budget_policies p WHERE p.company_id = c.id AND p.scope_type = 'company'
    AND p.scope_id = c.id AND p.metric = 'billed_cents' AND p.window_kind = 'calendar_month_utc');
INSERT INTO budget_policies (id, company_id, scope_type, scope_id, window_kind, amount_cents,
  created_at, updated_at)
SELECT a.id, a.company_id, 'agent', a.id, 'calendar_month_utc', a.budget_monthly_cents,
  a.updated_at, a.updated_at
FROM agents a WHERE a.budget_monthly_cents > 0 AND NOT EXISTS (
  SELECT 1 FROM budget_policies p WHERE p.company_id = a.company_id AND p.scope_type = 'agent'
    AND p.scope_id = a.id AND p.metric = 'billed_cents' AND p.window_kind = 'calendar_month_utc');

-- Both places say the same from now on.
UPDATE companies SET budget_monthly_cents = (
  SELECT CASE WHEN p.is_active = 1 THEN p.amount_cents ELSE 0 END FROM budget_policies p
  WHERE p.company_id = companies.id AND p.scope_type = 'company' AND p.scope_id = companies.id
    AND p.metric = 'billed_cents' AND p.window_kind = 'calendar_month_utc')
WHERE EXISTS (SELECT 1 FROM budget_policies p
  WHERE p.company_id = companies.id AND p.scope_type = 'company' AND p.scope_id = companies.id
    AND p.metric = 'billed_cents' AND p.window_kind = 'calendar_month_utc');
UPDATE agents SET budget_monthly_cents = (
  SELECT CASE WHEN p.is_active = 1 THEN p.amount_cents ELSE 0 END FROM budget_policies p
  WHERE p.company_id = agents.company_id AND p.scope_type = 'agent' AND p.scope_id = agents.id
    AND p.metric = 'billed_cents' AND p.window_kind = 'calendar_month_utc')
WHERE EXISTS (SELECT 1 FROM budget_policies p
  WHERE p.company_id = agents.company_id AND p.scope_type = 'agent' AND p.scope_id = agents.id
    AND p.metric = 'billed_cents' AND p.window_kind = 'calendar_month_utc');

-- Until now nobody could say what to do about usage without a price, and it
-- stopped nobody. So it stays for all that is there. One of nothing is none, and
-- begins like a new one when somebody sets it again.
UPDATE budget_policies SET unpriced_usage_policy = 'allow' WHERE amount_cents > 0;

CREATE INDEX IF NOT EXISTS budget_reservations_held_run_idx
  ON budget_reservations (run_id) WHERE state = 'held';

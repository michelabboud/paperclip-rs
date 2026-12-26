-- Budgets stop what works (P93).

-- What a run said it cost so far. It counts until the run is booked.
ALTER TABLE budget_reservations ADD COLUMN observed_sub_cents BIGINT NOT NULL DEFAULT 0
  CHECK (observed_sub_cents >= 0);

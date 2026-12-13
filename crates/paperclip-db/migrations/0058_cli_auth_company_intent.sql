-- Public challenge creation stores the company selection without verifying it.
-- Keep the historical FK column for existing databases and snapshot its value.
ALTER TABLE cli_auth_challenges ADD COLUMN requested_company_intent TEXT;
UPDATE cli_auth_challenges
SET requested_company_intent = requested_company_id
WHERE requested_company_id IS NOT NULL;

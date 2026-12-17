-- Issue work products indexes (W2-05): the table itself was
-- created by 0066_company_artifacts_and_feedback; this adds
-- the query and uniqueness indexes the work-product store
-- relies on (primary-per-type and run/attachment replay).

CREATE INDEX IF NOT EXISTS issue_work_products_company_issue_type_idx
  ON issue_work_products (company_id, issue_id, type);
CREATE INDEX IF NOT EXISTS issue_work_products_company_execution_workspace_type_idx
  ON issue_work_products (company_id, execution_workspace_id, type);
CREATE INDEX IF NOT EXISTS issue_work_products_company_provider_external_id_idx
  ON issue_work_products (company_id, provider, external_id);
CREATE INDEX IF NOT EXISTS issue_work_products_company_updated_idx
  ON issue_work_products (company_id, updated_at);
CREATE UNIQUE INDEX IF NOT EXISTS issue_work_products_primary_uq
  ON issue_work_products (company_id, issue_id, type) WHERE is_primary = 1;
CREATE UNIQUE INDEX IF NOT EXISTS issue_work_products_run_attachment_uq
  ON issue_work_products (company_id, issue_id, external_id, created_by_run_id)
  WHERE type = 'artifact' AND provider = 'paperclip' AND external_id IS NOT NULL AND created_by_run_id IS NOT NULL;

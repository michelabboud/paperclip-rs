-- W2-40 E1: whether someone may read a workspace goes by the tasks in it.
CREATE INDEX issues_execution_workspace_idx
  ON issues (company_id, execution_workspace_id)
  WHERE execution_workspace_id IS NOT NULL;

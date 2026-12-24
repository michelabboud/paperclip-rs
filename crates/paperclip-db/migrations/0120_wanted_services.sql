-- W2-40 S3b: from here on, what should run is started with the server. Only
-- what somebody chose since then counts.
UPDATE project_workspaces
  SET metadata = json_remove(metadata, '$.runtimeConfig.desiredState', '$.runtimeConfig.serviceStates')
  WHERE json_valid(metadata)
    AND (json_extract(metadata, '$.runtimeConfig.desiredState') IS NOT NULL
      OR json_extract(metadata, '$.runtimeConfig.serviceStates') IS NOT NULL);

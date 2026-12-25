-- Forking a skill gave the version of the fork to the skill it came from, which
-- then had none that runs could use. It gets its own last one back.

UPDATE company_skills SET current_version_id = (
    SELECT v.id FROM company_skill_versions v
    WHERE v.company_skill_id = company_skills.id
    ORDER BY v.revision_number DESC LIMIT 1
  )
WHERE current_version_id IS NOT NULL AND NOT EXISTS (
    SELECT 1 FROM company_skill_versions v
    WHERE v.id = company_skills.current_version_id
      AND v.company_skill_id = company_skills.id
  );

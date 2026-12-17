-- Candidates for the data repair in Store::repair_skill_source_labels.
-- The old link statement matched the binding URL verbatim, without path or
-- ref. Require a surviving binding that could have written the current label.
-- A different source must own the skill through a single, same-company entry.
-- Rust checks the recorded publication metadata before applying any update.
SELECT skill.id AS skill_id, skill.company_id, skill.source_locator,
       skill.source_metadata_json, skill.access_source_id,
       origin.id AS origin_id, origin.access_scope AS origin_scope, entry.path
FROM company_skills skill
JOIN company_skill_sources stamped
  ON stamped.id = skill.access_source_id AND stamped.company_id = skill.company_id
JOIN company_skill_source_entries entry
  ON entry.skill_id = skill.id AND entry.company_id = skill.company_id
JOIN company_skill_sources origin
  ON origin.id = entry.source_id AND origin.company_id = skill.company_id
WHERE skill.source_type = 'github'
  AND skill.source_metadata_json IS NOT NULL
  AND stamped.access_scope = 'projects'
  AND entry.id IS NOT NULL
  AND origin.id <> stamped.id
  AND origin.repository_url = skill.source_locator
  AND origin.removed_at IS NULL
  AND EXISTS (
      SELECT 1 FROM project_skill_sources binding
      WHERE binding.company_id = skill.company_id
        AND binding.id IS NOT NULL
        AND binding.source_id = stamped.id
        AND binding.repository_url = skill.source_locator
  )
  AND (
      SELECT COUNT(*) FROM company_skill_source_entries other
      WHERE other.company_id = skill.company_id AND other.skill_id = skill.id
  ) = 1;

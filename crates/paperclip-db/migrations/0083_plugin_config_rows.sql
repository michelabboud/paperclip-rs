-- W3-37: plugin config row identity (TS plugin_config shape:
-- own id + last_error; storage key stays the manifest/plugin
-- TEXT key per plan Q1 — routes translate registry row -> key).
-- Backfill id from the registry join; rows without a registry
-- plugin (disk-only legacy) keep NULL id and never surface
-- through routes (route upserts fill COALESCE on conflict).
ALTER TABLE plugin_configs ADD COLUMN id TEXT;
ALTER TABLE plugin_configs ADD COLUMN last_error TEXT;
CREATE UNIQUE INDEX plugin_configs_id_idx
  ON plugin_configs (id) WHERE id IS NOT NULL;
UPDATE plugin_configs SET id = (
  SELECT id FROM plugins WHERE plugins.plugin_key = plugin_configs.plugin_id
) WHERE id IS NULL;

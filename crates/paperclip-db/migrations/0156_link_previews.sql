-- What a linked page is about, as one person saw it last (P30; TS
-- `link_previews`). The times are milliseconds since 1970.
CREATE TABLE IF NOT EXISTS link_previews (
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  viewer_id TEXT NOT NULL,
  url TEXT NOT NULL,
  preview TEXT,
  checked_at BIGINT NOT NULL,
  expires_at BIGINT NOT NULL,
  PRIMARY KEY (company_id, viewer_id, url)
);

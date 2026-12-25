-- Which acknowledgement a comment is (W4-23 part 2; TS
-- `issue_comments.fast_response_request_id`). Its `origin` is
-- `fast_response`.
ALTER TABLE issue_comments ADD COLUMN fast_response_request_id TEXT;
CREATE UNIQUE INDEX IF NOT EXISTS issue_comments_fast_response_idx
  ON issue_comments (fast_response_request_id) WHERE fast_response_request_id IS NOT NULL;

-- W2-17 (D74): a personal chat belongs to its person. Chats made before
-- 0109 did not record that, so runs of the chat's own agent could be
-- attributed to somebody else and lose the chat.
UPDATE issues SET responsible_user_id = conversation_user_id
  WHERE conversation_user_id IS NOT NULL AND responsible_user_id IS NULL;

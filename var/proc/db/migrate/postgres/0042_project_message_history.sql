ALTER TABLE message_history ADD COLUMN project_path TEXT;

-- Older prompts only have a process ID. Keep unidentifiable rows out of recall.
UPDATE message_history AS h
SET project_path = p.cwd
FROM processes AS p
WHERE p.id = h.conversation_id AND p.cwd <> '';

CREATE INDEX idx_message_history_project ON message_history(project_path, id);

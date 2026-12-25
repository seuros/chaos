-- Preserve recorded snapshots and sources. A null snapshot explicitly selects
-- the model's instructions when no text was recorded.
DROP TRIGGER journal_entries_no_update;

UPDATE journal_entries AS entry
SET payload_json = json_insert(
    entry.payload_json,
    '$.payload.source', json(p.source_json),
    '$.payload.base_instructions', NULL
)
FROM processes AS p
WHERE p.id = entry.process_id
  AND entry.item_type = 'session_meta'
  AND json_type(entry.payload_json, '$.payload') = 'object'
  AND (json_type(entry.payload_json, '$.payload.source') IS NULL
    OR json_type(entry.payload_json, '$.payload.base_instructions') IS NULL);

CREATE TRIGGER journal_entries_no_update
BEFORE UPDATE ON journal_entries
FOR EACH ROW
BEGIN
    SELECT RAISE(FAIL, 'journal_entries is append-only');
END;

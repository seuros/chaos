-- Existing values on the right take precedence, including explicit nulls.
SET LOCAL lock_timeout = '5s';
DROP TRIGGER journal_entries_no_update ON journal_entries;

UPDATE journal_entries AS entry
SET payload_json = jsonb_set(
    entry.payload_json,
    '{payload}',
    jsonb_build_object('source', p.source_json, 'base_instructions', NULL)
        || (entry.payload_json -> 'payload')
)
FROM processes AS p
WHERE p.id = entry.process_id
  AND entry.item_type = 'session_meta'
  AND jsonb_typeof(entry.payload_json -> 'payload') = 'object'
  AND NOT ((entry.payload_json -> 'payload') ?& ARRAY['source', 'base_instructions']);

CREATE TRIGGER journal_entries_no_update
BEFORE UPDATE ON journal_entries
FOR EACH ROW
EXECUTE FUNCTION chaos_raise_append_only();

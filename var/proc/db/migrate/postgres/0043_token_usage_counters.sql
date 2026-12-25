-- The right-hand usage object retains any counters already measured.
SET LOCAL lock_timeout = '5s';
DROP TRIGGER journal_entries_no_update ON journal_entries;

UPDATE journal_entries
SET payload_json = jsonb_set(
    jsonb_set(
        payload_json,
        '{payload,info,total_token_usage}',
        '{"cache_creation_input_tokens":0,"provider_request_count":0}'::jsonb
            || (payload_json #> '{payload,info,total_token_usage}')
    ),
    '{payload,info,last_token_usage}',
    '{"cache_creation_input_tokens":0,"provider_request_count":0}'::jsonb
        || (payload_json #> '{payload,info,last_token_usage}')
)
WHERE item_type = 'event_msg'
  AND payload_json #>> '{payload,type}' = 'token_count'
  AND jsonb_typeof(payload_json #> '{payload,info,total_token_usage}') = 'object'
  AND jsonb_typeof(payload_json #> '{payload,info,last_token_usage}') = 'object'
  AND (NOT ((payload_json #> '{payload,info,total_token_usage}') ?& ARRAY['cache_creation_input_tokens','provider_request_count'])
    OR NOT ((payload_json #> '{payload,info,last_token_usage}') ?& ARRAY['cache_creation_input_tokens','provider_request_count']));

CREATE TRIGGER journal_entries_no_update
BEFORE UPDATE ON journal_entries
FOR EACH ROW
EXECUTE FUNCTION chaos_raise_append_only();

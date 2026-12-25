-- Older snapshots did not measure cache writes or dispatched requests.
-- Only fill absent counters; keep measured values and null info intact.
DROP TRIGGER journal_entries_no_update;

UPDATE journal_entries
SET payload_json = json_insert(
    payload_json,
    '$.payload.info.total_token_usage.cache_creation_input_tokens', 0,
    '$.payload.info.total_token_usage.provider_request_count', 0,
    '$.payload.info.last_token_usage.cache_creation_input_tokens', 0,
    '$.payload.info.last_token_usage.provider_request_count', 0
)
WHERE item_type = 'event_msg'
  AND json_extract(payload_json, '$.payload.type') = 'token_count'
  AND json_type(payload_json, '$.payload.info.total_token_usage') = 'object'
  AND json_type(payload_json, '$.payload.info.last_token_usage') = 'object'
  AND (json_type(payload_json, '$.payload.info.total_token_usage.cache_creation_input_tokens') IS NULL
    OR json_type(payload_json, '$.payload.info.total_token_usage.provider_request_count') IS NULL
    OR json_type(payload_json, '$.payload.info.last_token_usage.cache_creation_input_tokens') IS NULL
    OR json_type(payload_json, '$.payload.info.last_token_usage.provider_request_count') IS NULL);

CREATE TRIGGER journal_entries_no_update
BEFORE UPDATE ON journal_entries
FOR EACH ROW
BEGIN
    SELECT RAISE(FAIL, 'journal_entries is append-only');
END;

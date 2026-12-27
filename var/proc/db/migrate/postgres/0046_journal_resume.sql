-- A disposable prefix cache. The journal's primary key is the cursor index:
-- no per-entry counter update or historical backfill is needed.
CREATE TABLE journal_resume_state (
    process_id TEXT PRIMARY KEY REFERENCES processes(id) ON DELETE CASCADE,
    end_seq BIGINT NOT NULL CHECK (end_seq > 0),
    body BYTEA NOT NULL
);

CREATE INDEX journal_resume_checkpoints ON journal_entries(process_id, seq)
WHERE item_type = 'compacted';

CREATE VIEW journal_resume_heads AS
SELECT p.id AS process_id,
       (SELECT MAX(seq) FROM journal_entries WHERE process_id = p.id AND item_type = 'compacted') AS checkpoint,
       COALESCE((SELECT MAX(seq) + 1 FROM journal_entries WHERE process_id = p.id), 0) AS next_seq
FROM processes p;

-- Discovery controls survive compaction. Look up IDs across the entire prefix:
-- the call can already be cached when its acknowledgement enters the delta.
CREATE INDEX journal_resume_controls ON journal_entries(process_id, seq)
WHERE item_type='response_item' AND payload_json #>> '{payload,type}'='function_call'
  AND payload_json #>> '{payload,name}' IN ('enable_tools','disable_tools');

CREATE FUNCTION journal_resume_delta(pid TEXT, lo BIGINT, hi BIGINT)
RETURNS TABLE(seq BIGINT, recorded_at BIGINT, payload TEXT, state_key TEXT) LANGUAGE SQL STABLE AS $$
    WITH candidates AS (
        SELECT j.*, CASE
          WHEN item_type='background_task' AND payload_json #>> '{payload,event}'='upsert'
            THEN 'task:' || (payload_json #>> '{payload,task,id}')
          WHEN item_type='event_msg' AND payload_json #>> '{payload,type}'='token_count'
            THEN 'usage:' || (payload_json #>> '{payload,info}' IS NOT NULL)::text
                          || (payload_json #>> '{payload,rate_limits}' IS NOT NULL)::text
        END AS slot
        FROM journal_entries j
        WHERE j.process_id=pid AND j.seq >= lo AND j.seq < hi
          AND (item_type <> 'response_item'
               OR payload_json #>> '{payload,type}' NOT IN
                  ('function_call','function_call_output','custom_tool_call','custom_tool_call_output')
               OR (payload_json #>> '{payload,type}' IN ('function_call','function_call_output')
                   AND payload_json #>> '{payload,call_id}' IN (
                       SELECT t.payload_json #>> '{payload,call_id}' FROM journal_entries t
                       WHERE t.process_id=pid AND t.seq < hi AND t.item_type='response_item'
                         AND t.payload_json #>> '{payload,type}'='function_call'
                         AND t.payload_json #>> '{payload,name}' IN ('enable_tools','disable_tools')))
               OR j.seq > (SELECT MIN(g.seq) FROM journal_entries g WHERE g.process_id=pid
                          AND g.seq < hi AND g.item_type='goal_checkpoint'))
    ), ranked AS (
        SELECT c.*, max(c.seq) OVER (PARTITION BY slot) AS latest FROM candidates c
    )
    SELECT r.seq, r.recorded_at,
           CASE WHEN item_type='response_item' AND payload_json #>> '{payload,type}'='reasoning'
                  THEN payload_json #- '{payload,encrypted_content}'
                WHEN item_type='compacted'
                  THEN jsonb_set(payload_json,'{payload,replacement_history}','[]')
                ELSE payload_json END::text, r.slot
    FROM ranked r WHERE slot IS NULL OR r.seq=latest
$$;

-- Schema migrations sometimes lift the append-only guard to rewrite payloads.
CREATE FUNCTION invalidate_journal_resume() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    DELETE FROM journal_resume_state
    WHERE process_id = OLD.process_id AND end_seq > OLD.seq;
    RETURN OLD;
END
$$;

CREATE TRIGGER journal_resume_invalidate AFTER UPDATE OR DELETE ON journal_entries
FOR EACH ROW EXECUTE FUNCTION invalidate_journal_resume();

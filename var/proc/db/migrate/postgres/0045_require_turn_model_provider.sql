SET LOCAL lock_timeout = '5s';
DROP TRIGGER journal_entries_legacy_turn_provider ON journal_entries;
DROP FUNCTION chaos_fill_legacy_turn_provider();
DROP FUNCTION chaos_legacy_turn_provider(text, bigint);

-- Enforce new writes without rescanning or changing history repaired by 0016/0017.
ALTER TABLE journal_entries ADD CONSTRAINT journal_entries_require_turn_model_provider
CHECK (
    item_type <> 'turn_context' OR (
        jsonb_typeof(payload_json #> '{payload,model_provider}') = 'string'
        -- Match Rust's str::trim (Unicode White_Space) without changing the value.
        AND btrim(payload_json #>> '{payload,model_provider}',
            U&'\0009\000A\000B\000C\000D\0020\0085\00A0\1680'
            || U&'\2000\2001\2002\2003\2004\2005\2006\2007\2008\2009\200A'
            || U&'\2028\2029\202F\205F\3000'
        ) <> ''
    ) IS TRUE
) NOT VALID;

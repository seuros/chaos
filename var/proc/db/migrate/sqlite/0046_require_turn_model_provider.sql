-- 0016/0017 repaired history. New turns must record their own provider.
DROP TRIGGER journal_entries_legacy_turn_provider;

CREATE TRIGGER journal_entries_require_turn_model_provider
BEFORE INSERT ON journal_entries
FOR EACH ROW
WHEN NEW.item_type = 'turn_context'
  AND (
      json_type(NEW.payload_json, '$.payload.model_provider') IS NOT 'text'
      -- Match Rust's str::trim (Unicode White_Space) without changing the value.
      OR trim(json_extract(NEW.payload_json, '$.payload.model_provider'), char(
          9, 10, 11, 12, 13, 32, 0x85, 0xA0, 0x1680,
          0x2000, 0x2001, 0x2002, 0x2003, 0x2004, 0x2005, 0x2006, 0x2007,
          0x2008, 0x2009, 0x200A, 0x2028, 0x2029, 0x202F, 0x205F, 0x3000
      )) = ''
  )
BEGIN
    SELECT RAISE(ABORT, 'turn_context requires a nonblank model_provider');
END;

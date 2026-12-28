use super::{MAX_CHARS, prefix};

#[test]
fn prefix_limits_characters_not_bytes() {
    for n in [0, 2048, MAX_CHARS - 1, MAX_CHARS, MAX_CHARS + 1] {
        let text = format!("{}🦀é", "界".repeat(n));
        assert_eq!(
            prefix(&text),
            text.chars().take(MAX_CHARS).collect::<String>()
        );
    }
}

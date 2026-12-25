use super::*;

#[test]
fn only_resume_last_uses_the_first_positional_as_a_prompt() {
    for (last, prompt, expected) in [
        (true, None, Some("continue")),
        (false, None, None),
        (false, Some("explicit"), Some("explicit")),
        (true, Some("explicit"), Some("explicit")),
    ] {
        let args = ResumeArgs {
            session_id: Some("continue".into()),
            last,
            all: false,
            prompt: prompt.map(str::to_owned),
        };
        assert_eq!(args.into_prompt().as_deref(), expected);
    }
}

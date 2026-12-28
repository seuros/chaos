use super::*;
use pretty_assertions::assert_eq;

#[test]
fn request_user_input_tool_description_mentions_available_modes() {
    for (request_user_input, harness_mode, expected) in [
        (false, false, "no modes"),
        (false, true, "no modes"),
        (true, false, "Default or Plan mode"),
        (true, true, "Default, Plan, Harness modes"),
    ] {
        let description = request_user_input_tool_description(CollaborationModesConfig {
            request_user_input,
            harness_mode,
        });
        assert_eq!(
            description,
            format!(
                "Request user input for one to three short questions and wait for the response. \
                 This tool is only available in {expected}."
            )
        );
    }
}

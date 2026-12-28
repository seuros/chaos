use serde_json::json;

#[test]
fn frame_len_matches_encoded_editor_request() {
    let method = "fs/write_text_file";
    let params = json!({
        "sessionId": "abc",
        "path": "/tmp/é.txt",
        "content": "λ\t\"quoted\"\\\n\0".repeat(4096),
    });
    let frame = json!({
        "jsonrpc":"2.0", "id":"reserved-request-id-budget",
        "method":method, "params":params,
    });
    assert_eq!(
        super::frame_len(method, params).unwrap(),
        serde_json::to_vec(&frame).unwrap().len()
    );
}

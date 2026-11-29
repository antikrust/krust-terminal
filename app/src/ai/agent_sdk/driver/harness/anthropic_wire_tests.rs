use serde_json::json;

use super::request_body;

#[test]
fn a_tool_round_maps_to_tool_use_and_tool_result_blocks() {
    let messages = vec![
        json!({ "role": "system", "content": "Be brief." }),
        json!({ "role": "user", "content": "Read notes.txt" }),
        json!({
            "role": "assistant",
            "content": null,
            "tool_calls": [{
                "id": "toolu_1",
                "type": "function",
                "function": { "name": "read_file", "arguments": "{\"path\":\"notes.txt\"}" },
            }],
        }),
        json!({ "role": "tool", "tool_call_id": "toolu_1", "content": "hello" }),
        json!({ "role": "user", "content": "And now?" }),
    ];
    let tools = vec![json!({
        "type": "function",
        "function": {
            "name": "read_file",
            "description": "Read a file",
            "parameters": { "type": "object", "properties": { "path": { "type": "string" } } },
        },
    })];
    let body = request_body("claude-opus-5-5", 64_000, Some("high"), true, &messages, &tools);

    assert_eq!(body["system"], "Be brief.");
    assert_eq!(body["output_config"]["effort"], "high");
    assert_eq!(body["thinking"]["display"], "summarized");
    assert_eq!(body["tools"][0]["name"], "read_file");
    assert_eq!(body["tools"][0]["input_schema"]["type"], "object");
    let turns = body["messages"].as_array().unwrap();
    assert_eq!(turns.len(), 3);
    assert_eq!(turns[1]["content"][0]["type"], "tool_use");
    assert_eq!(turns[1]["content"][0]["input"]["path"], "notes.txt");
    // The tool result and the next prompt share one user turn, result first.
    assert_eq!(turns[2]["role"], "user");
    assert_eq!(turns[2]["content"][0]["type"], "tool_result");
    assert_eq!(turns[2]["content"][0]["tool_use_id"], "toolu_1");
    assert_eq!(turns[2]["content"][1]["text"], "And now?");
}

#[test]
fn no_effort_and_no_empty_text_blocks() {
    let messages = vec![
        json!({ "role": "user", "content": "hi" }),
        json!({ "role": "assistant", "content": "" }),
    ];
    let body = request_body("claude-haiku-4-5", 32_000, None, false, &messages, &[]);
    assert!(body.get("output_config").is_none());
    assert!(body.get("thinking").is_none());
    assert!(body.get("tools").is_none());
    assert_eq!(body["messages"].as_array().unwrap().len(), 1);
}

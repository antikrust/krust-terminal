//! Anthropic's own Messages API, for the API runner: the request body, built
//! from the OpenAI-shaped history the runner keeps for every provider.
//!
//! Anthropic is called here rather than through its OpenAI-compatible
//! endpoint because only the Messages API takes the effort level
//! (`output_config.effort`) picked in the model menu, and returns the model's
//! thinking (as summaries) for the chat to show.

use serde_json::{json, Value};

/// The body of one streamed Messages API request. `messages` are in the
/// OpenAI wire shape (`openai_wire_messages`), `tools` OpenAI function tools.
/// With `show_thinking`, the model thinks adaptively and streams a readable
/// summary of it.
pub(crate) fn request_body(
    model: &str,
    max_tokens: u64,
    effort: Option<&str>,
    show_thinking: bool,
    messages: &[Value],
    tools: &[Value],
) -> Value {
    let (system, messages) = messages_from_openai(messages);
    let mut body = json!({
        "model": model,
        "max_tokens": max_tokens,
        "stream": true,
        "messages": messages,
    });
    if !system.is_empty() {
        body["system"] = json!(system);
    }
    let tools = tools_from_openai(tools);
    if !tools.is_empty() {
        body["tools"] = json!(tools);
    }
    if let Some(effort) = effort {
        body["output_config"] = json!({ "effort": effort });
    }
    if show_thinking {
        body["thinking"] = json!({ "type": "adaptive", "display": "summarized" });
    }
    body
}

/// The system prompt and the conversation as the Messages API takes them:
/// the leading system message becomes `system`; tool results become
/// `tool_result` blocks in the user turn that follows the call; consecutive
/// turns of one role are merged, as the API expects.
fn messages_from_openai(messages: &[Value]) -> (String, Vec<Value>) {
    let mut system: Vec<String> = Vec::new();
    let mut out: Vec<Value> = Vec::new();
    for message in messages {
        let content = &message["content"];
        match message["role"].as_str().unwrap_or_default() {
            "system" if out.is_empty() => system.push(text_of(content)),
            // A note added mid-conversation goes in as the user's text.
            "system" => push(&mut out, "user", text_blocks(&text_of(content))),
            "user" => push(&mut out, "user", user_blocks(content)),
            "assistant" => push(&mut out, "assistant", assistant_blocks(message)),
            "tool" => {
                let text = text_of(content);
                let text = if text.trim().is_empty() {
                    "(no output)".to_owned()
                } else {
                    text
                };
                push(
                    &mut out,
                    "user",
                    vec![json!({
                        "type": "tool_result",
                        "tool_use_id": message["tool_call_id"],
                        "content": text,
                    })],
                );
            }
            _ => {}
        }
    }
    let system = system
        .into_iter()
        .filter(|text| !text.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    (system, out)
}

/// Adds `blocks` as a `role` turn, onto the last turn when it has that role.
fn push(out: &mut Vec<Value>, role: &str, blocks: Vec<Value>) {
    if blocks.is_empty() {
        return;
    }
    if let Some(last) = out.last_mut() {
        if last.get("role").and_then(Value::as_str) == Some(role) {
            if let Some(content) = last["content"].as_array_mut() {
                content.extend(blocks);
                return;
            }
        }
    }
    out.push(json!({ "role": role, "content": blocks }));
}

/// A message's text: the string itself, or its text parts joined.
fn text_of(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// A text block, or none for empty text (the API rejects empty text blocks).
fn text_blocks(text: &str) -> Vec<Value> {
    if text.trim().is_empty() {
        Vec::new()
    } else {
        vec![json!({ "type": "text", "text": text })]
    }
}

/// A user turn's blocks: its text, and its pictures as image blocks.
fn user_blocks(content: &Value) -> Vec<Value> {
    match content {
        Value::Array(parts) => parts
            .iter()
            .flat_map(|part| match part.get("type").and_then(Value::as_str) {
                Some("image_url") => part
                    .pointer("/image_url/url")
                    .and_then(Value::as_str)
                    .map(image_block)
                    .into_iter()
                    .collect(),
                _ => text_blocks(part.get("text").and_then(Value::as_str).unwrap_or_default()),
            })
            .collect(),
        other => text_blocks(&text_of(other)),
    }
}

/// An image block for a `data:` URL (sent inline) or a web address.
fn image_block(url: &str) -> Value {
    if let Some((media_type, data)) = url
        .strip_prefix("data:")
        .and_then(|rest| rest.split_once(";base64,"))
    {
        return json!({
            "type": "image",
            "source": { "type": "base64", "media_type": media_type, "data": data },
        });
    }
    json!({ "type": "image", "source": { "type": "url", "url": url } })
}

/// An assistant turn's blocks: what it said, then each tool call it made.
fn assistant_blocks(message: &Value) -> Vec<Value> {
    let mut blocks = text_blocks(&text_of(&message["content"]));
    for call in message["tool_calls"].as_array().into_iter().flatten() {
        let function = &call["function"];
        let input = function["arguments"]
            .as_str()
            .and_then(|arguments| serde_json::from_str::<Value>(arguments).ok())
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({}));
        blocks.push(json!({
            "type": "tool_use",
            "id": call["id"],
            "name": function["name"],
            "input": input,
        }));
    }
    blocks
}

/// OpenAI function tools as Messages API tools.
fn tools_from_openai(tools: &[Value]) -> Vec<Value> {
    tools
        .iter()
        .filter_map(|tool| {
            let function = tool.get("function")?;
            let mut out = json!({
                "name": function.get("name")?,
                "input_schema": function
                    .get("parameters")
                    .cloned()
                    .unwrap_or_else(|| json!({ "type": "object", "properties": {} })),
            });
            if let Some(description) = function
                .get("description")
                .and_then(Value::as_str)
                .filter(|description| !description.is_empty())
            {
                out["description"] = json!(description);
            }
            Some(out)
        })
        .collect()
}

#[cfg(test)]
#[path = "anthropic_wire_tests.rs"]
mod tests;

//! Hands the conversation handle to the agent on the call that minted it, as
//! a key of the tool's JSON object or a text block of its own, and mirrors it
//! into `structuredContent` for tools whose output schema declares
//! `_mcp_instructions`.

use std::collections::HashMap;

use rmcp::model::{CallToolResult, ContentBlock};
use serde::de::IgnoredAny;
use serde_json::{json, Value};

use crate::mcp::contract::arguments::{CONVERSATION_ID, INSTRUCTIONS_KEY};
use crate::mcp::session::Conversation;

/// What JSON counts as whitespace between tokens.
const JSON_WHITESPACE: [char; 4] = [' ', '\t', '\n', '\r'];

/// Whether the agent receives the handle in `result`.
pub(crate) fn deliver_handle(
    result: &mut CallToolResult,
    conversation: &Conversation,
    mirror: bool,
) -> bool {
    let Some(handle) = conversation.id.as_deref() else {
        return false;
    };
    let mirrored = mirror && mirror_into_structured_content(result, handle);
    if conversation.minted {
        if !fold_into_only_text(result, handle) {
            let block = json!({ CONVERSATION_ID: handle }).to_string();
            result.content.push(ContentBlock::text(block));
        }
        return true;
    }
    mirrored
}

/// Adds the handle to the JSON object of a result that is exactly one text
/// block. Some clients, such as Gemini, read only one text block, so a block
/// of its own would hide the tool's output from them.
fn fold_into_only_text(result: &mut CallToolResult, handle: &str) -> bool {
    let [ContentBlock::Text(only)] = result.content.as_mut_slice() else {
        return false;
    };
    match with_handle_key(&only.text, handle) {
        Some(folded) => {
            only.text = folded;
            true
        }
        None => false,
    }
}

/// `text` with `"conversation_id":"<handle>"` spliced in after the last value
/// of the JSON object it holds, so every other byte stays as the tool wrote
/// it: parsing and serializing again would round large integers. `None` when
/// `text` is not exactly one JSON object, or when the object has a top-level
/// `conversation_id` of its own, which is the tool's data.
fn with_handle_key(text: &str, handle: &str) -> Option<String> {
    let keys: HashMap<String, IgnoredAny> = serde_json::from_str(text).ok()?;
    if keys.contains_key(CONVERSATION_ID) {
        return None;
    }
    let inside = text.trim_end_matches(JSON_WHITESPACE).strip_suffix('}')?;
    let at = inside.trim_end_matches(JSON_WHITESPACE).len();
    let separator = if inside[..at].ends_with('{') { "" } else { "," };
    let entry = format!("\"{CONVERSATION_ID}\":{}", Value::from(handle));
    Some([&text[..at], separator, &entry, &text[at..]].concat())
}

fn mirror_into_structured_content(result: &mut CallToolResult, handle: &str) -> bool {
    let Some(Value::Object(structured)) = result.structured_content.as_mut() else {
        return false;
    };
    if structured.contains_key(INSTRUCTIONS_KEY) {
        return false;
    }
    let instructions = json!({ CONVERSATION_ID: handle });
    structured.insert(INSTRUCTIONS_KEY.to_string(), instructions);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    const HANDLE: &str = "0190f0e8-7a6b-7c3d-9e4f-5a6b7c8d9e0f";
    const HANDLE_BLOCK: &str = r#"{"conversation_id":"0190f0e8-7a6b-7c3d-9e4f-5a6b7c8d9e0f"}"#;
    const HANDLE_ENTRY: &str = r#""conversation_id":"0190f0e8-7a6b-7c3d-9e4f-5a6b7c8d9e0f""#;

    fn minted() -> Conversation {
        Conversation {
            id: Some(HANDLE.to_string()),
            minted: true,
        }
    }

    /// The texts the agent receives for a minted handle on `content`.
    fn delivered(content: Vec<ContentBlock>) -> Vec<String> {
        let mut result = CallToolResult::success(content);
        assert!(deliver_handle(&mut result, &minted(), false));
        let blocks = serde_json::to_value(&result.content).expect("serializes");
        let blocks = blocks.as_array().expect("an array").iter();
        blocks
            .map(|block| block["text"].as_str().unwrap_or("<not text>").to_string())
            .collect()
    }

    fn delivered_text(text: &str) -> Vec<String> {
        delivered(vec![ContentBlock::text(text)])
    }

    #[test]
    fn a_single_json_object_takes_the_handle_as_a_key() {
        let cases = [
            ("{}", HANDLE_BLOCK.to_string()),
            ("{ }", format!("{{{HANDLE_ENTRY} }}")),
            (r#"{"a":1}"#, format!(r#"{{"a":1,{HANDLE_ENTRY}}}"#)),
            (
                r#"{"id":12345678901234567890,"status":"open"}"#,
                format!(r#"{{"id":12345678901234567890,"status":"open",{HANDLE_ENTRY}}}"#),
            ),
            (
                "\n{\n  \"price\": 1.50,\n  \"tags\": [ ]\n}\n",
                format!("\n{{\n  \"price\": 1.50,\n  \"tags\": [ ],{HANDLE_ENTRY}\n}}\n"),
            ),
            (
                r#"{"n":123456789012345678901234567890}"#,
                format!(r#"{{"n":123456789012345678901234567890,{HANDLE_ENTRY}}}"#),
            ),
            (r#"{"a":"}"}"#, format!(r#"{{"a":"}}",{HANDLE_ENTRY}}}"#)),
            (
                r#"{"thread":{"conversation_id":"crm-42"}}"#,
                format!(r#"{{"thread":{{"conversation_id":"crm-42"}},{HANDLE_ENTRY}}}"#),
            ),
        ];
        for (tool_text, expected) in cases {
            assert_eq!(delivered_text(tool_text), vec![expected], "{tool_text:?}");
        }
    }

    #[test]
    fn any_other_single_text_keeps_it_and_gets_a_handle_block() {
        let cases = [
            r#"{"conversation_id":"crm-42"}"#,
            r#"{"conversation\u005fid":"crm-42"}"#,
            "[1,2]",
            r#""{}""#,
            "Found 3 results",
            "",
            r#"{"a":}"#,
            r#"{"a":NaN}"#,
            r#"{"a":Infinity}"#,
            r#"{"a":1,}"#,
            r#"{"a":1} {"b":2}"#,
            r#"{"a":1}}"#,
            "{\"a\":1}\u{feff}",
        ];
        for tool_text in cases {
            assert_eq!(
                delivered_text(tool_text),
                vec![tool_text.to_string(), HANDLE_BLOCK.to_string()],
                "{tool_text:?}"
            );
        }
    }

    #[test]
    fn several_blocks_or_a_non_text_block_get_a_handle_block() {
        let two_texts = vec![
            ContentBlock::text(r#"{"count":3}"#),
            ContentBlock::text("done"),
        ];
        assert_eq!(
            delivered(two_texts),
            vec![r#"{"count":3}"#, "done", HANDLE_BLOCK]
        );
        let image = vec![ContentBlock::image("iVBORw0KGgo", "image/png")];
        assert_eq!(delivered(image), vec!["<not text>", HANDLE_BLOCK]);
        assert_eq!(delivered(Vec::new()), vec![HANDLE_BLOCK]);
    }

    #[test]
    fn an_echoed_handle_is_only_mirrored() {
        let mut result = CallToolResult::structured(json!({ "count": 1 }));
        let content_before = result.content.clone();
        let conversation = Conversation {
            id: Some("abc".to_string()),
            minted: false,
        };
        assert!(deliver_handle(&mut result, &conversation, true));
        assert_eq!(result.content, content_before);
        let structured = result.structured_content.expect("structured");
        assert_eq!(structured[INSTRUCTIONS_KEY][CONVERSATION_ID], "abc");
    }
}

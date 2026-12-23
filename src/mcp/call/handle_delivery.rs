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

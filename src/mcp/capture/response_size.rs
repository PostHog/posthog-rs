//! The size of the result a tool returned, for `$mcp_response_bytes`.

use std::convert::TryFrom;
use std::io;

use rmcp::model::{CallToolResult, ContentBlock};
use serde::Serialize;
use serde_json::Value;

/// A size sent without its response is rounded up to a multiple of this, so it
/// does not tell short answers apart.
const ROUNDED_TO: u64 = 1024;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Measured<'a> {
    content: &'a [ContentBlock],
    #[serde(skip_serializing_if = "Option::is_none")]
    structured_content: Option<&'a Value>,
}

/// The UTF-8 bytes of the result's `content` and `structuredContent` as compact
/// JSON, or `None` when they do not serialize. `exact` is false when the
/// response itself is not captured.
pub(crate) fn response_bytes(result: &CallToolResult, exact: bool) -> Option<u64> {
    let measured = Measured {
        content: &result.content,
        structured_content: result
            .structured_content
            .as_ref()
            .filter(|value| !value.is_null()),
    };
    let mut counter = ByteCounter(0);
    serde_json::to_writer(&mut counter, &measured).ok()?;
    Some(if exact {
        counter.0
    } else {
        rounded_up(counter.0)
    })
}

fn rounded_up(bytes: u64) -> u64 {
    bytes.div_ceil(ROUNDED_TO) * ROUNDED_TO
}

/// Counts what is written without keeping it, so a large result is not copied.
struct ByteCounter(u64);

impl io::Write for ByteCounter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 += u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use rmcp::model::{CallToolResult, ContentBlock};
    use serde_json::{json, Value};

    use super::{response_bytes, rounded_up};

    fn text(text: &str) -> CallToolResult {
        CallToolResult::success(vec![ContentBlock::text(text)])
    }

    fn parsed(result: Value) -> CallToolResult {
        serde_json::from_value(result).expect("a tool result")
    }

    /// The sizes every PostHog MCP SDK reports for these results.
    #[test]
    fn sizes_match_the_other_sdks() {
        let counted = json!({ "count": 3, "note": null });
        let login = json!({ "user": "ada", "password": "hunter2" });
        let both = |value: &Value| {
            parsed(json!({
                "content": [{ "type": "text", "text": value.to_string() }],
                "structuredContent": value,
            }))
        };
        let image = ContentBlock::image("A".repeat(20_000), "image/png");
        let cases = [
            ("text", text("Found 3 results"), 54),
            ("multibyte text", text("Olá 👋 世界"), 55),
            (
                "only required escapes",
                text("a \"quoted\"\n<b>\u{1}\u{2028}"),
                65,
            ),
            ("structured content with a null", both(&counted), 110),
            (
                "an error result",
                CallToolResult::error(vec![ContentBlock::text("record not found")]),
                55,
            ),
            ("media", CallToolResult::success(vec![image]), 20_063),
            ("empty content", CallToolResult::success(Vec::new()), 14),
            (
                "_meta is not counted",
                parsed(json!({
                    "content": [{ "type": "text", "text": "Found 3 results" }],
                    "_meta": { "trace": "abc" },
                })),
                54,
            ),
            (
                "a null structuredContent is absent",
                {
                    let mut result = text("Found 3 results");
                    result.structured_content = Some(Value::Null);
                    result
                },
                54,
            ),
            ("before truncation", text(&"a".repeat(2_000_000)), 2_000_039),
            ("before redaction", both(&login), 138),
        ];
        for (name, result, bytes) in cases {
            assert_eq!(response_bytes(&result, true), Some(bytes), "{}", name);
        }
    }

    #[test]
    fn a_size_without_its_response_is_rounded_up() {
        assert_eq!(response_bytes(&text("Found 3 results"), false), Some(1024));
        let large = text(&"a".repeat(2_000_000));
        assert_eq!(response_bytes(&large, false), Some(2_000_896));
        for (bytes, rounded) in [(1023, 1024), (1024, 1024), (1025, 2048)] {
            assert_eq!(rounded_up(bytes), rounded, "{}", bytes);
        }
    }
}

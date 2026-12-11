//! `$mcp_client_capabilities`: the optional capabilities a request declares.
//!
//! On the 2026-07-28 revision a client declares its capabilities on every
//! request, under `_meta["io.modelcontextprotocol/clientCapabilities"]`. The
//! event records the declaration as a sorted array of tokens built from the
//! object's keys, never its values, so every SDK sends the same array for the
//! same request and nothing the client wrote as a value reaches PostHog.
//!
//! The value comes from the `_meta` of the request that produced the event and
//! nowhere else: never `initialize`'s `params.capabilities`, a session token,
//! or state kept on the server, which serves many clients at once.

use std::collections::BTreeSet;

use serde_json::{Map, Value};

use crate::mcp::contract::limits::{MAX_CAPABILITY_TOKENS, MAX_CAPABILITY_TOKEN_LENGTH};

pub(crate) const CLIENT_CAPABILITIES_META_KEY: &str = "io.modelcontextprotocol/clientCapabilities";
const ELICITATION: &str = "elicitation";
const BARE_ELICITATION: &str = "elicitation.form";

/// The tokens a request's `_meta` declares, or `None` when it holds no object
/// under the client capabilities key.
pub(crate) fn from_meta(meta: Option<&Map<String, Value>>) -> Option<Vec<String>> {
    tokens(meta?.get(CLIENT_CAPABILITIES_META_KEY)?)
}

/// The tokens `capabilities` declares, or `None` when it is not an object.
///
/// A top-level key whose value is an object is a token, and so is
/// `<key>.<child>` for each of its keys whose value is an object. Nothing
/// deeper is read. An empty `elicitation` object also declares
/// `elicitation.form`, since the revision reads it as form mode. Tokens over
/// 128 code points are left out; the rest are sorted by code point,
/// deduplicated, and capped at 32. An object that yields no token gives `[]`.
pub(crate) fn tokens(capabilities: &Value) -> Option<Vec<String>> {
    let capabilities = capabilities.as_object()?;
    let mut kept = SmallestTokens::default();
    for (key, value) in capabilities {
        let Some(children) = value.as_object().filter(|_| !key.is_empty()) else {
            continue;
        };
        if key == ELICITATION && children.is_empty() {
            kept.keep(BARE_ELICITATION.to_string());
        }
        // Lengths are checked before a token is built: a long key repeated in
        // every child token would cost far more than the request did. A key
        // too long to be a token has no child short enough either.
        let key_length = code_points(key);
        if key_length > MAX_CAPABILITY_TOKEN_LENGTH {
            continue;
        }
        kept.keep(key.clone());
        // What a child may take after the key and the dot.
        let room = MAX_CAPABILITY_TOKEN_LENGTH - key_length;
        for (child, value) in children {
            if !child.is_empty() && value.is_object() && code_points(child) < room {
                kept.keep(format!("{key}.{child}"));
            }
        }
    }
    Some(kept.0.into_iter().collect())
}

/// Code points, counted no further than one past the token limit.
fn code_points(text: &str) -> usize {
    text.chars().take(MAX_CAPABILITY_TOKEN_LENGTH + 1).count()
}

/// The smallest distinct tokens seen so far. `str` orders by UTF-8 bytes,
/// which is code point order. Holding no more than the cap keeps memory flat
/// however many keys a request declares.
#[derive(Default)]
struct SmallestTokens(BTreeSet<String>);

impl SmallestTokens {
    fn keep(&mut self, token: String) {
        self.0.insert(token);
        if self.0.len() > MAX_CAPABILITY_TOKENS {
            self.0.pop_last();
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn tokens_of(capabilities: Value) -> Option<Vec<String>> {
        tokens(&capabilities)
    }

    fn strings(tokens: &[&str]) -> Option<Vec<String>> {
        Some(tokens.iter().map(|token| token.to_string()).collect())
    }

    /// The cases of posthog-python's and posthog-js's token rule tests, and
    /// the arrays both send for them, so every SDK sends the same array for
    /// the same request.
    #[test]
    fn tokens_follow_the_rule() {
        let cases = [
            (
                "the spec example",
                json!({
                    "sampling": { "tools": {} },
                    "elicitation": { "form": {}, "url": {} },
                    "extensions": { "io.modelcontextprotocol/ui": { "mimeTypes": ["x"] } },
                    "roots": { "listChanged": true },
                }),
                vec![
                    "elicitation",
                    "elicitation.form",
                    "elicitation.url",
                    "extensions",
                    "extensions.io.modelcontextprotocol/ui",
                    "roots",
                    "sampling",
                    "sampling.tools",
                ],
            ),
            (
                "a bare elicitation, which is form mode",
                json!({ "elicitation": {} }),
                vec!["elicitation", "elicitation.form"],
            ),
            (
                "a URL-only elicitation",
                json!({ "elicitation": { "url": {} } }),
                vec!["elicitation", "elicitation.url"],
            ),
            (
                "a setting inside elicitation, which is not form mode",
                json!({ "elicitation": { "form": true } }),
                vec!["elicitation"],
            ),
            ("an empty object", json!({}), vec![]),
            (
                "a capability the SDK does not know",
                json!({ "futureThing": { "mode": {} } }),
                vec!["futureThing", "futureThing.mode"],
            ),
            (
                "values that are not objects",
                json!({ "a": true, "b": 1, "c": "x", "d": [{}], "e": null, "f": { "g": [], "h": null } }),
                vec!["f"],
            ),
            (
                "nothing deeper than one level",
                json!({ "a": { "b": { "c": { "d": {} } } } }),
                vec!["a", "a.b"],
            ),
            ("empty keys", json!({ "": {}, "a": { "": {} } }), vec!["a"]),
            (
                "a non-empty elicitation",
                json!({ "elicitation": { "x": 1 } }),
                vec!["elicitation"],
            ),
            (
                "an elicitation below the top level",
                json!({ "nested": { "elicitation": {} } }),
                vec!["nested", "nested.elicitation"],
            ),
            (
                "an empty elicitation that is not an object",
                json!({ "elicitation": [] }),
                vec![],
            ),
            (
                "a child token equal to a top-level key",
                json!({ "a.b": {}, "a": { "b": {} } }),
                vec!["a", "a.b"],
            ),
            // The parity cases both SDKs ran.
            (
                "a declaration with settings and a deep extension",
                json!({
                    "sampling": { "tools": {}, "context": {} },
                    "roots": { "listChanged": true },
                    "extensions": { "io.modelcontextprotocol/ui": { "mimeTypes": ["x"] } },
                    "experimental": { "a": { "b": { "c": {} } } },
                }),
                vec![
                    "experimental",
                    "experimental.a",
                    "extensions",
                    "extensions.io.modelcontextprotocol/ui",
                    "roots",
                    "sampling",
                    "sampling.context",
                    "sampling.tools",
                ],
            ),
            (
                "keys that are empty or name no object",
                json!({ "": {}, "a": { "": {} }, "b": [], "c": null, "d": 1 }),
                vec!["a"],
            ),
            (
                "keys past U+FFFF, which sort after U+FFFF",
                json!({ "\u{1D4B3}": { "z": {} }, "\u{FFFF}": {}, "z": {} }),
                vec!["z", "\u{FFFF}", "\u{1D4B3}", "\u{1D4B3}.z"],
            ),
        ];
        for (name, capabilities, expected) in cases {
            assert_eq!(tokens_of(capabilities), strings(&expected), "{name}");
        }
    }

    #[test]
    fn a_value_that_is_not_an_object_gives_no_tokens() {
        for value in [
            json!(null),
            json!([]),
            json!("sampling"),
            json!(1),
            json!(true),
        ] {
            assert_eq!(tokens_of(value.clone()), None, "{value}");
        }
    }

    #[test]
    fn tokens_are_read_from_the_meta_key_only() {
        let meta = |value: Value| value.as_object().cloned();
        let declared = meta(json!({ CLIENT_CAPABILITIES_META_KEY: { "roots": {} } }));
        assert_eq!(from_meta(declared.as_ref()), strings(&["roots"]));
        let elsewhere = meta(json!({ "clientCapabilities": { "roots": {} }, "roots": {} }));
        assert_eq!(from_meta(elsewhere.as_ref()), None);
        let not_an_object = meta(json!({ CLIENT_CAPABILITIES_META_KEY: ["roots"] }));
        assert_eq!(from_meta(not_an_object.as_ref()), None);
        assert_eq!(from_meta(None), None);
    }

    #[test]
    fn long_tokens_are_left_out_then_sorted_by_code_point_and_capped() {
        let mut capabilities = Map::new();
        for index in 0..40 {
            capabilities.insert(format!("k{index:02}"), json!({}));
        }
        // "a…a.b" is 130 code points.
        capabilities.insert("a".repeat(128), json!({ "b": {} }));
        // 128 code points, 256 bytes: kept.
        capabilities.insert("é".repeat(128), json!({}));
        // Sorts before lower case by code point.
        capabilities.insert("Z".to_string(), json!({}));

        let tokens = tokens(&Value::Object(capabilities)).unwrap();

        assert_eq!(tokens.len(), 32);
        let mut sorted = tokens.clone();
        sorted.sort();
        assert_eq!(tokens, sorted);
        assert_eq!(tokens[..2], ["Z".to_string(), "a".repeat(128)]);
        assert!(!tokens.contains(&format!("{}.b", "a".repeat(128))));
        assert_eq!(tokens[31], "k29");
        assert_eq!(
            tokens_of(json!({ "é".repeat(128): {} })),
            Some(vec!["é".repeat(128)])
        );
        assert_eq!(tokens_of(json!({ "é".repeat(129): {} })), Some(vec![]));
    }

    #[test]
    fn astral_characters_count_and_sort_as_one_code_point() {
        let astral = "\u{1F600}";
        let capabilities = json!({
            astral.repeat(128): {},
            astral.repeat(129): {},
            "\u{FF5E}": {},
            astral: { "\u{FF5E}": {} },
        });
        assert_eq!(
            tokens_of(capabilities),
            Some(vec![
                "\u{FF5E}".to_string(),
                astral.to_string(),
                format!("{astral}.\u{FF5E}"),
                astral.repeat(128),
            ])
        );
        // An astral key, its dot and 126 letters are 128 code points.
        let capabilities = json!({ astral: { "a".repeat(126): {}, "a".repeat(127): {} } });
        assert_eq!(
            tokens_of(capabilities),
            Some(vec![
                astral.to_string(),
                format!("{astral}.{}", "a".repeat(126))
            ])
        );
    }

    #[test]
    fn keeps_the_same_32_tokens_as_sorting_every_token_would() {
        // A seeded generator, so a failure names an input that can be replayed.
        let mut seed: u64 = 42;
        let mut next = |bound: u64| {
            seed = (seed * 1_103_515_245 + 12_345) % (1 << 31);
            seed % bound
        };
        let alphabet = ["a", "b", "Z", ".", "é", "\u{FF5E}", "\u{1F600}", ""];
        for _run in 0..200 {
            let mut capabilities = Map::new();
            for _ in 0..next(60) {
                let mut children = Map::new();
                for _ in 0..next(6) {
                    let name: String = (0..=next(4))
                        .map(|_| alphabet[next(alphabet.len() as u64) as usize])
                        .collect();
                    let value = if next(3) == 0 { json!(true) } else { json!({}) };
                    children.insert(name, value);
                }
                let name: String = (0..=next(4))
                    .map(|_| alphabet[next(alphabet.len() as u64) as usize])
                    .collect();
                capabilities.insert(name, Value::Object(children));
            }
            let mut every = BTreeSet::new();
            for (key, children) in &capabilities {
                let children = children.as_object().unwrap();
                if key.is_empty() {
                    continue;
                }
                if key == ELICITATION && children.is_empty() {
                    every.insert(BARE_ELICITATION.to_string());
                }
                every.insert(key.clone());
                for (child, value) in children {
                    if !child.is_empty() && value.is_object() {
                        every.insert(format!("{key}.{child}"));
                    }
                }
            }
            let expected: Vec<String> = every.into_iter().take(32).collect();
            assert_eq!(
                tokens(&Value::Object(capabilities.clone())),
                Some(expected),
                "{capabilities:?}"
            );
        }
    }

    #[test]
    fn a_long_key_with_many_children_builds_no_token_for_them() {
        let children: Map<String, Value> = (0..4_096)
            .map(|index| (format!("c{index}"), json!({})))
            .collect();
        let capabilities = json!({ "k".repeat(16_384): children, "roots": {} });
        assert_eq!(tokens_of(capabilities), strings(&["roots"]));
    }
}

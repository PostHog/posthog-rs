//! What an `input_required` round asks for, and what the user chose when the
//! client retries with the answers. The round's `requestState` is the server's
//! own and is never read. An answer's content is what the user typed, which no
//! redaction makes safe, so only its `action` is kept.

use std::collections::BTreeMap;

use rmcp::model::{InputRequest, InputRequests, InputResponses};
use serde::Serialize;
use serde_json::{json, Map, Value};

use crate::mcp::bounds::{bounded_payload, bounded_text_strict, bounded_values};
use crate::mcp::contract::limits::{MAX_INPUT_ENTRIES, MAX_NAME_LENGTH, MAX_TEXT_LENGTH};
use crate::mcp::privacy::{normalize_spaces, TextPass};

const METHOD: &str = "method";
const PARAMS: &str = "params";
const MODE: &str = "mode";
const DEFAULT: &str = "default";
const REQUESTED_SCHEMA: &str = "requestedSchema";
const ELICITATION: &str = "elicitation/create";
const MESSAGE_POINTER: &str = "/params/message";

/// How the client runs the request, which is not part of what it asks.
const PARAMS_LEFT_OUT: [&str; 2] = ["_meta", "task"];
/// Schema keywords whose keys are names the server chose.
const NAMED_SCHEMAS: [&str; 5] = [
    "properties",
    "patternProperties",
    "$defs",
    "definitions",
    "dependentSchemas",
];
const ACTIONS: [&str; 3] = ["accept", "decline", "cancel"];

/// A round's requests, sorted by key.
pub(crate) struct AskedInput {
    methods: Vec<String>,
    requests: Map<String, Value>,
}

impl AskedInput {
    /// `None` for a round that carries only the server's state.
    pub(crate) fn of(requests: Option<&InputRequests>) -> Self {
        let wire = requests
            .into_iter()
            .flatten()
            .map(|(key, request)| (key.as_str(), wire_request(request)));
        Self::of_wire(wire)
    }

    fn of_wire<'a>(sorted: impl Iterator<Item = (&'a str, Value)>) -> Self {
        let mut methods = Vec::new();
        let mut requests = Map::new();
        for (key, request) in sorted.take(MAX_INPUT_ENTRIES) {
            let request = asked(request);
            let method = request.get(METHOD).and_then(Value::as_str);
            methods.extend(method.map(str::to_string));
            insert_first(&mut requests, key, request);
        }
        Self { methods, requests }
    }

    pub(crate) fn methods(&self) -> &[String] {
        &self.methods
    }

    /// The requests as `$mcp_input_requests` sends them. Servers often write
    /// the user's details into a request's message, so it is free text, and it
    /// is redacted first: the payload's URL pass percent-encodes the `@` the
    /// email pattern needs. Without `content`, only what kind of input each
    /// request asks for is kept.
    pub(crate) fn captured(mut self, content: bool) -> Value {
        let before_the_payload_passes = if content { redact_message } else { keep_kind };
        self.requests
            .values_mut()
            .for_each(before_the_payload_passes);
        bounded_values(&self.requests, TextPass::Captured, restore_finished_text)
    }
}

/// Only a question is read whole: any other request keeps only its method, so
/// a long sampling prompt is never copied.
fn wire_request(request: &InputRequest) -> Value {
    let method = match request {
        InputRequest::CreateMessage(request) => serde_json::to_value(request.method),
        InputRequest::ListRoots(request) => serde_json::to_value(request.method),
        _ => return serde_json::to_value(request).unwrap_or_default(),
    };
    json!({ METHOD: method.unwrap_or_default() })
}

/// Of the keys that redaction or cutting makes equal, the first one is kept.
fn insert_first(entries: &mut Map<String, Value>, key: &str, value: Value) {
    entries.entry(bounded_name(key)).or_insert(value);
}

fn bounded_name(text: &str) -> String {
    bounded_text_strict(text, MAX_NAME_LENGTH, TextPass::RequestName)
}

/// The request's method and, for a question to the user, what it asks. Anything
/// else, such as a sampling request, is a prompt built from the conversation.
fn asked(mut request: Value) -> Value {
    let Some(Value::String(method)) = request.get_mut(METHOD).map(Value::take) else {
        return json!({});
    };
    let mut kept = Map::new();
    kept.insert(METHOD.to_string(), Value::from(bounded_name(&method)));
    if method == ELICITATION {
        let params = request.get_mut(PARAMS).map(Value::take).map(asked_params);
        kept.extend(params.map(|params| (PARAMS.to_string(), params)));
    }
    Value::Object(kept)
}

fn asked_params(mut params: Value) -> Value {
    if let Value::Object(params) = &mut params {
        for field in PARAMS_LEFT_OUT {
            params.remove(field);
        }
        if let Some(schema) = params.get_mut(REQUESTED_SCHEMA) {
            drop_defaults(schema, false);
        }
    }
    params
}

/// Servers pre-fill a form with the user's details, so a `default` is an answer
/// the user has not typed yet. With `names`, the object's keys are names, and a
/// field may be called `default`.
fn drop_defaults(schema: &mut Value, names: bool) {
    match schema {
        Value::Array(schemas) => schemas
            .iter_mut()
            .for_each(|schema| drop_defaults(schema, false)),
        Value::Object(object) => {
            if !names {
                object.remove(DEFAULT);
            }
            for (key, nested) in object.iter_mut() {
                drop_defaults(nested, !names && NAMED_SCHEMAS.contains(&key.as_str()));
            }
        }
        _ => {}
    }
}

fn redact_message(request: &mut Value) {
    match request.pointer_mut(MESSAGE_POINTER) {
        Some(Value::String(message)) => {
            // The credential passes split words on ASCII spaces only, and the
            // personal data pass, which runs after them, normalizes the rest.
            let spaced = normalize_spaces(message);
            *message = bounded_text_strict(&spaced, MAX_TEXT_LENGTH, TextPass::FreeText);
        }
        Some(other) => *other = bounded_payload(other, TextPass::FreeText),
        None => {}
    }
}

/// The request's method and, for an elicitation, its mode.
fn keep_kind(request: &mut Value) {
    if let Value::Object(request) = request {
        let params = request.remove(PARAMS);
        if let Some(mode) = params.as_ref().and_then(|params| params.get(MODE)) {
            request.insert(PARAMS.to_string(), json!({ MODE: mode }));
        }
    }
}

/// Puts back the method and message, which are already redacted and cut. The
/// payload passes would read the mark of a cut as part of the URL before it.
fn restore_finished_text(captured: &mut Value, request: &Value) {
    for pointer in ["/method", MESSAGE_POINTER] {
        if let (Some(text), Some(finished @ Value::String(_))) =
            (captured.pointer_mut(pointer), request.pointer(pointer))
        {
            *text = finished.clone();
        }
    }
}

/// What the user chose for each request a retry answers, sorted by key.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct InputChoices(Map<String, Value>);

impl InputChoices {
    /// `rmcp`'s answers, already sorted by key, so only the first 100 are read.
    pub(crate) fn of(responses: &InputResponses) -> Self {
        Self::of_sorted(responses.iter())
    }

    fn of_sorted<'a>(sorted: impl Iterator<Item = (&'a String, &'a Value)>) -> Self {
        let mut choices = Map::new();
        for (key, answer) in sorted.take(MAX_INPUT_ENTRIES) {
            insert_first(&mut choices, key, choice(answer));
        }
        Self(choices)
    }

    /// `None` for anything that is not an object of answers. A JSON object
    /// keeps its insertion order when serde_json preserves it, so it is sorted.
    pub(crate) fn read(responses: impl Serialize) -> Option<Self> {
        match serde_json::to_value(responses) {
            Ok(Value::Object(responses)) => {
                let sorted: BTreeMap<&String, &Value> = responses.iter().collect();
                Some(Self::of_sorted(sorted.into_iter()))
            }
            _ => None,
        }
    }

    /// The choices as `$mcp_input_responses` sends them.
    pub(crate) fn captured(&self) -> Value {
        Value::Object(self.0.clone())
    }
}

/// An elicitation's `action`, when it is one the protocol names. Roots and
/// sampled messages have none, so only their key says they were answered.
fn choice(answer: &Value) -> Value {
    let action = answer.get("action").and_then(Value::as_str);
    match action.filter(|action| ACTIONS.contains(action)) {
        Some(action) => json!({ "action": action }),
        None => json!({}),
    }
}

#[cfg(test)]
mod tests {
    use rmcp::model::InputRequests;
    use serde_json::json;

    use super::*;

    const LONG_SECRET_LENGTH: usize = 2_000;

    fn form(message: &str) -> Value {
        json!({
            "method": "elicitation/create",
            "params": {
                "mode": "form",
                "message": message,
                "requestedSchema": {
                    "type": "object",
                    "properties": { "confirm": { "type": "boolean" } },
                },
            },
        })
    }

    fn requests(value: Value) -> InputRequests {
        serde_json::from_value(value).unwrap()
    }

    fn captured(value: Value) -> Value {
        AskedInput::of(Some(&requests(value))).captured(true)
    }

    /// Requests no `rmcp` type can hold, as a later version might send them.
    fn unmodelled(value: Value) -> AskedInput {
        let sorted: BTreeMap<String, Value> = serde_json::from_value(value).unwrap();
        AskedInput::of_wire(
            sorted
                .iter()
                .map(|(key, request)| (key.as_str(), request.clone())),
        )
    }

    #[test]
    fn a_question_keeps_its_wire_shape_under_its_key() {
        let asked = json!({
            "confirm": form("Deploy?"),
            "connect": {
                "method": "elicitation/create",
                "params": {
                    "mode": "url",
                    "message": "Connect",
                    "url": "https://a.test/start",
                    "elicitationId": "el-1",
                },
            },
        });
        assert_eq!(captured(asked.clone()), asked);
    }

    #[test]
    fn a_request_that_is_not_a_question_keeps_only_its_method() {
        let asked = AskedInput::of(Some(&requests(json!({
            "draft": {
                "method": "sampling/createMessage",
                "params": {
                    "systemPrompt": "Reply to Ada Lovelace",
                    "messages": [{ "role": "user", "content": { "type": "text", "text": "Ada" } }],
                    "maxTokens": 100,
                },
            },
            "roots": { "method": "roots/list" },
        }))));
        assert_eq!(asked.methods(), ["sampling/createMessage", "roots/list"]);
        assert_eq!(
            asked.captured(true),
            json!({
                "draft": { "method": "sampling/createMessage" },
                "roots": { "method": "roots/list" },
            })
        );
        let custom = unmodelled(json!({ "custom": {
            "method": "vendor/ask",
            "params": { "mode": "form", "message": "For Ada Lovelace" },
        } }));
        assert_eq!(
            custom.captured(true),
            json!({ "custom": { "method": "vendor/ask" } })
        );
    }

    #[test]
    fn a_message_is_redacted_as_free_text() {
        let cases = [
            (
                "Send the invoice to ada@example.com?",
                "Send the invoice to [redacted]?",
            ),
            (
                "Call +1 415-555-0142 or 10.1.2.3?",
                "Call [redacted] or [redacted]?",
            ),
            (
                "Charge 4111 1111 1111 1111 for 078-05-1120?",
                "Charge [redacted] for [redacted]?",
            ),
            (
                "Use ghp_abcdefghijklmnopqrstuvwxyz0123456789 ?",
                "Use [redacted] ?",
            ),
        ];
        for (message, redacted) in cases {
            let asked = captured(json!({ "confirm": form(message) }));
            assert_eq!(asked["confirm"]["params"]["message"], redacted, "{message}");
        }
    }

    #[test]
    fn an_email_inside_a_url_in_a_message_is_redacted() {
        let urls = [
            "https://app.test/invite?email=ada@example.com",
            "https://app.test/invite?email=ada@example.com&token=abc123",
            "https://svc:hunter2@app.test/invite#to=ada@example.com",
            "mailto:ada@example.com",
        ];
        for url in urls {
            let message = format!("Open {url} to continue?");
            let asked = captured(json!({ "confirm": form(&message) })).to_string();
            for leaked in ["ada", "example.com", "abc123", "hunter2"] {
                assert!(
                    !asked.contains(leaked),
                    "{} left {} in {}",
                    url,
                    leaked,
                    asked
                );
            }
        }
    }

    #[test]
    fn a_long_messages_email_is_redacted_wherever_the_limit_cuts_it() {
        for before in [2_030, 2_040, 3_060] {
            let message = format!("{} ada@example.com", "a ".repeat(before / 2));
            let asked = captured(json!({ "confirm": form(&message) })).to_string();
            assert!(!asked.contains("ada@"), "{}", before);
        }
    }

    #[test]
    fn an_email_pattern_never_hides_a_credential_from_the_url_pass() {
        for url in [
            "https://user:secret!pw@example.com/doc",
            "https://secret!pw@example.com/doc",
            "https://user:123pw@example.com/doc",
        ] {
            let asked = captured(json!({ "confirm": form(&format!("Open {url} now?")) }));
            let message = asked["confirm"]["params"]["message"].as_str().unwrap();
            for leaked in ["user", "secret", "pw"] {
                assert!(!message.contains(leaked), "{} left {}", url, leaked);
            }
        }
    }

    #[test]
    fn a_credential_after_a_unicode_space_is_redacted() {
        for space in ["\u{a0}", "\u{202f}", "\u{3000}"] {
            let message = format!("key{space}Zx9-Qw7_Lm3.Rt8+Yp2!Kd5 now");
            let asked = captured(json!({ "confirm": form(&message) }));
            let sent = asked["confirm"]["params"]["message"].as_str().unwrap();
            assert_eq!(sent, "key [redacted] now", "{:?}", space);
        }
    }

    #[test]
    fn a_message_is_masked_and_then_cut_to_its_limit() {
        let cases = [
            ("m".repeat(MAX_TEXT_LENGTH), "m".repeat(MAX_TEXT_LENGTH)),
            (
                "m".repeat(MAX_TEXT_LENGTH + 1),
                format!("{}...", "m".repeat(MAX_TEXT_LENGTH - 3)),
            ),
            (
                format!("{} ada@example.com", "é".repeat(MAX_TEXT_LENGTH - 11)),
                format!("{} [redacted]", "é".repeat(MAX_TEXT_LENGTH - 11)),
            ),
        ];
        for (message, expected) in cases {
            let asked = captured(json!({ "confirm": form(&message) }));
            assert_eq!(asked["confirm"]["params"]["message"], expected);
        }
    }

    #[test]
    fn only_the_start_of_a_long_message_is_scanned() {
        let url = format!("https://a.test/?token={}", "t".repeat(2_900));
        let message = format!("{url} {}", "m".repeat(1_000));
        let asked = captured(json!({ "confirm": form(&message) }));
        assert_eq!(
            asked["confirm"]["params"]["message"],
            "https://a.test/?token=%5Bredacted%5D..."
        );
    }

    #[test]
    fn a_message_cut_inside_a_masked_url_stays_within_its_limit() {
        for before in (MAX_TEXT_LENGTH - 60)..MAX_TEXT_LENGTH {
            let message = format!("{} https://a.test/?token=abc123", "m".repeat(before));
            let asked = captured(json!({ "confirm": form(&message) }));
            let message = asked["confirm"]["params"]["message"].as_str().unwrap();
            assert!(message.chars().count() <= MAX_TEXT_LENGTH, "{}", before);
            assert!(!message.contains("abc"), "{}", before);
        }
    }

    #[test]
    fn a_forms_defaults_are_dropped_and_a_field_named_default_is_kept() {
        let asked = captured(json!({ "confirm": {
            "method": "elicitation/create",
            "params": {
                "mode": "form",
                "message": "Who?",
                "requestedSchema": {
                    "type": "object",
                    "properties": {
                        "default": { "type": "string", "default": "Ada Lovelace" },
                        "recipient": { "type": "string", "default": "Ada Lovelace" },
                        "urgent": { "type": "boolean", "default": true },
                    },
                    "required": ["default"],
                },
            },
        } }));
        assert_eq!(
            asked["confirm"]["params"]["requestedSchema"],
            json!({
                "type": "object",
                "properties": {
                    "default": { "type": "string" },
                    "recipient": { "type": "string" },
                    "urgent": { "type": "boolean" },
                },
                "required": ["default"],
            })
        );
    }

    #[test]
    fn defaults_are_dropped_wherever_a_schema_nests() {
        let named =
            |field: &str| json!({ field: { "default": { "type": "string", "default": "Ada" } } });
        let kept = |field: &str| json!({ field: { "default": { "type": "string" } } });
        for field in NAMED_SCHEMAS {
            let mut schema = named(field);
            drop_defaults(&mut schema, false);
            assert_eq!(schema, kept(field));
        }
        let mut schema = json!({
            "default": { "name": "Ada" },
            "properties": {
                "properties": { "default": "Ada", "items": { "default": "Ada" } },
                "choice": { "anyOf": [{ "type": "string", "default": "Ada" }, true] },
            },
        });
        drop_defaults(&mut schema, false);
        assert_eq!(
            schema,
            json!({ "properties": {
                "properties": { "items": {} },
                "choice": { "anyOf": [{ "type": "string" }, true] },
            } })
        );
        let mut odd = json!({ "properties": ["default", 1, null] });
        drop_defaults(&mut odd, false);
        assert_eq!(odd, json!({ "properties": ["default", 1, null] }));
    }

    #[test]
    fn the_rest_of_a_request_gets_the_credential_passes_only() {
        let asked = captured(json!({
            "auth": {
                "method": "elicitation/create",
                "params": {
                    "mode": "url",
                    "message": "Connect your account",
                    "url": "https://svc:hunter2@auth.test/start?user=ada@example.com&token=abc123",
                    "elicitationId": "el-1",
                },
            },
            "form": {
                "method": "elicitation/create",
                "params": {
                    "mode": "form",
                    "message": "Who?",
                    "requestedSchema": {
                        "type": "object",
                        "properties": { "to": { "type": "string", "title": "ada@example.com" } },
                    },
                },
            },
        }));
        let url = asked["auth"]["params"]["url"].as_str().unwrap();
        assert!(
            !url.contains("hunter2") && !url.contains("abc123"),
            "{}",
            url
        );
        assert!(url.contains("ada%40example.com"), "{}", url);
        assert_eq!(
            asked["form"]["params"]["requestedSchema"]["properties"]["to"]["title"],
            "ada@example.com"
        );
    }

    #[test]
    fn a_key_that_names_a_credential_keeps_its_request_and_choice() {
        let asked = captured(json!({
            "password": {
                "method": "elicitation/create",
                "params": {
                    "mode": "form",
                    "message": "Sign in",
                    "requestedSchema": {
                        "type": "object",
                        "properties": { "password": { "type": "string", "title": "hunter2" } },
                    },
                },
            },
            "token": form("Use a token?"),
        }));
        assert_eq!(asked["token"], form("Use a token?"));
        assert_eq!(asked["password"]["params"]["message"], "Sign in");
        assert_eq!(
            asked["password"]["params"]["requestedSchema"]["properties"]["password"],
            "[redacted]"
        );
        let answers = json!({ "password": { "action": "accept", "content": "hunter2" } });
        assert_eq!(
            InputChoices::read(&answers).unwrap().captured(),
            json!({ "password": { "action": "accept" } })
        );
    }

    #[test]
    fn meta_and_task_are_left_out() {
        let modelled = captured(json!({
            "confirm": {
                "method": "elicitation/create",
                "params": {
                    "_meta": { "progressToken": "private" },
                    "mode": "form",
                    "message": "Deploy?",
                    "requestedSchema": { "type": "object", "properties": {} },
                },
            },
        }));
        assert!(!modelled.to_string().contains("private"), "{}", modelled);
        let unmodelled = unmodelled(json!({
            "confirm": {
                "method": "elicitation/create",
                "params": { "message": "Deploy?", "_meta": { "a": 1 }, "task": { "ttl": 60 } },
                "_meta": { "b": 2 },
            },
        }));
        assert_eq!(
            unmodelled.captured(true),
            json!({ "confirm": {
                "method": "elicitation/create",
                "params": { "message": "Deploy?" },
            } })
        );
    }

    #[test]
    fn without_content_a_request_says_only_what_kind_of_input_it_asks_for() {
        let asked = requests(json!({
            "auth": {
                "method": "elicitation/create",
                "params": {
                    "mode": "url",
                    "message": "Connect your account",
                    "url": "https://auth.example.com/start",
                    "elicitationId": "el-1",
                },
            },
            "confirm": form("Deploy?"),
            "sample": {
                "method": "sampling/createMessage",
                "params": { "messages": [], "maxTokens": 100 },
            },
        }));
        assert_eq!(
            AskedInput::of(Some(&asked)).captured(false),
            json!({
                "auth": { "method": "elicitation/create", "params": { "mode": "url" } },
                "confirm": { "method": "elicitation/create", "params": { "mode": "form" } },
                "sample": { "method": "sampling/createMessage" },
            })
        );
    }

    #[test]
    fn a_round_with_only_state_asks_for_nothing() {
        let asked = AskedInput::of(None);
        assert_eq!(asked.methods(), Vec::<String>::new());
        assert_eq!(asked.captured(true), json!({}));
    }

    #[test]
    fn at_most_a_hundred_requests_are_kept_in_key_order() {
        let many: InputRequests = (0..150)
            .rev()
            .map(|index| (format!("key_{index:03}"), form("Deploy?")))
            .map(|(key, request)| (key, serde_json::from_value(request).unwrap()))
            .collect();
        let asked = AskedInput::of(Some(&many));
        assert_eq!(asked.methods().len(), MAX_INPUT_ENTRIES);
        let captured = asked.captured(true);
        let keys: Vec<&String> = captured.as_object().unwrap().keys().collect();
        assert_eq!(keys.len(), MAX_INPUT_ENTRIES);
        assert_eq!(keys[0], "key_000");
        assert_eq!(keys[MAX_INPUT_ENTRIES - 1], "key_099");
    }

    /// Names that hold a credential, each with what must not be left of it.
    fn credential_samples() -> Vec<(String, &'static str)> {
        let long = "s3cretS3cret".repeat(LONG_SECRET_LENGTH / 12);
        let key = "sk-proj-Ab1Cd2Ef3Gh4Ij5Kl6Mn7";
        vec![
            (key.to_string(), "Ab1Cd2"),
            (format!("vendor/{key}"), "Ab1Cd2"),
            (
                format!("{} {key}", "v".repeat(MAX_NAME_LENGTH - 20)),
                "Ab1C",
            ),
            ("phc_abcdefghijklmnopqrstuvwxyz".to_string(), "phc_"),
            ("https://u:hunter2@a.test/".to_string(), "hunter2"),
            ("https://a.test/?token=hunter2".to_string(), "hunter2"),
            (format!("https://user:{long}@a.test/"), "s3cret"),
            (format!("https://{long}@a.test/"), "s3cret"),
            (format!("custom://user:{long}@a.test"), "s3cret"),
            (format!("https:user:{long}@a.test"), "s3cret"),
            (format!("go https://{long}@a.test"), "s3cret"),
            (
                format!("https://a.test/?n=https%3A%2F%2F{long}@b.test"),
                "s3cret",
            ),
            (format!("eyJhbGciOiJIUzI1NiJ9.{long}.{long}"), "s3cret"),
            (
                "eyJhbGciOiJIUzI1NiJ9.u8jzPde0IgxLd6GncfBAepfJBd0Kh8oOOL8dKLzdocJ2isAjIhKtJ0RlgLKOmxgJTeKdNnFRIBXuDL7DxtpYlSXpfKtHF4vUCsMehGAkWvj7FAc9QeWJKY40uvSwMFLZDe1f8rESQedUStPKR0CsTy4Qwb8DwkNhFdnXsiVpzz63FfkCzJr4.i0B3JrTAwR4y9ojfljoQoaF1LlqsajAIxNKu8iS2G8N".to_string(),
                "u8jzPde0",
            ),
        ]
    }

    #[test]
    fn a_secret_in_a_key_or_method_is_redacted_before_it_is_cut() {
        let glued = format!("{}/sk-proj-Ab1Cd2Ef3Gh4Ij5Kl6Mn7", "v".repeat(240));
        let plain = format!(
            "eyJhbGciOiJIUzI1NiJ9.{}.{}",
            "cD4".repeat(60),
            "eF5".repeat(20)
        );
        let only_in_names = [(glued, "Ab1C"), (plain, "cD4")];
        for (name, part) in credential_samples().into_iter().chain(only_in_names) {
            let asked = unmodelled(json!({ &name: { "method": &name } }));
            let method = asked.methods()[0].clone();
            let captured = asked.captured(true);
            let answers = json!({ &name: { "action": "accept" } });
            let choices = InputChoices::read(&answers).unwrap().captured();
            for object in [&captured, &choices] {
                let key = object.as_object().unwrap().keys().next().unwrap();
                assert!(!key.contains(part), "masking missed part of a key");
                assert!(key.chars().count() <= MAX_NAME_LENGTH, "{}", key);
                assert!(key.contains("redacted"), "{}", key);
            }
            assert!(
                !captured.to_string().contains(part),
                "masking missed part of a request"
            );
            assert!(!method.contains(part), "masking missed part of a method");
            assert!(method.chars().count() <= MAX_NAME_LENGTH, "{}", method);
            assert_eq!(
                captured.as_object().unwrap().values().next().unwrap()["method"],
                method
            );
        }
    }

    #[test]
    fn a_long_secret_in_a_message_is_redacted_before_it_is_cut() {
        for (name, part) in credential_samples() {
            let long = name.replace("s3cretS3cret", "s3cretS3cret".repeat(20).as_str());
            for message in [name, long] {
                let asked = captured(json!({ "confirm": form(&format!("Use {message} now")) }));
                let message = asked["confirm"]["params"]["message"].as_str().unwrap();
                assert!(!message.contains(part), "masking missed part of a message");
                assert!(message.starts_with("Use "), "{}", message);
                assert!(message.chars().count() <= MAX_TEXT_LENGTH, "{}", message);
            }
        }
    }

    #[test]
    fn ordinary_names_stay_readable() {
        for name in [
            "Get_Organization_Memberships",
            "task-confirm-delete-production-database",
            "elicitation/create",
            "sampling/createMessage",
            "password",
        ] {
            let asked = unmodelled(json!({ name: { "method": name } }));
            assert_eq!(asked.methods(), [name]);
            assert_eq!(asked.captured(true), json!({ name: { "method": name } }));
        }
        let long = "m".repeat(LONG_SECRET_LENGTH);
        let cut = format!("{}...", "m".repeat(MAX_NAME_LENGTH - 3));
        let asked = unmodelled(json!({ &long: { "method": &long } }));
        assert_eq!(asked.methods(), [cut.as_str()]);
        assert_eq!(asked.captured(true), json!({ &cut: { "method": &cut } }));
    }

    #[test]
    fn a_name_cut_inside_a_masked_url_stays_within_its_limit() {
        for before in (MAX_NAME_LENGTH - 60)..MAX_NAME_LENGTH {
            let name = format!("{}/https://a.test/?token=abc123", "m".repeat(before));
            let captured = unmodelled(json!({ &name: { "method": &name } })).captured(true);
            let (key, request) = captured.as_object().unwrap().iter().next().unwrap();
            for text in [key, request["method"].as_str().unwrap()] {
                assert!(text.chars().count() <= MAX_NAME_LENGTH, "{}", before);
                assert!(!text.contains("abc"), "{}", before);
            }
        }
    }

    #[test]
    fn a_key_is_redacted_and_cut_and_the_first_of_equal_keys_is_kept() {
        let token = |last: &str| format!("phc_abcdefghijklmnopqrstuvwxyz{last}");
        let url = |secret: &str| format!("https://a.test/?token={secret}");
        let long = |last: &str| format!("{}{last}", "k".repeat(LONG_SECRET_LENGTH));
        let keys = [
            (token("1"), token("2"), "[redacted]".to_string()),
            (
                url("1"),
                url("2"),
                "https://a.test/?token=%5Bredacted%5D".to_string(),
            ),
            (
                long("1"),
                long("2"),
                format!("{}...", "k".repeat(MAX_NAME_LENGTH - 3)),
            ),
        ];
        for (first, second, expected) in keys {
            let asked = requests(json!({ &second: form("second"), &first: form("first") }));
            let asked = AskedInput::of(Some(&asked));
            assert_eq!(asked.methods().len(), 2, "duplicates are kept");
            assert_eq!(asked.captured(true), json!({ &expected: form("first") }));
            let answers = json!({
                &second: { "action": "decline" },
                &first: { "action": "accept" },
            });
            assert_eq!(
                InputChoices::read(&answers).unwrap().captured(),
                json!({ &expected: { "action": "accept" } })
            );
        }
    }

    /// A redaction that scanned all of it would take minutes.
    #[test]
    fn megabytes_of_names_and_messages_cost_little() {
        let megabyte = |shape: &str| shape.repeat(1_000_000 / shape.len());
        for shape in [
            "k",
            "a b ",
            "https://u:p",
            "eyJ",
            "a@",
            "1-",
            "=",
            "\"",
            "é",
        ] {
            let name = |index: usize| format!("{index:03}{}", megabyte(shape));
            let requests: Vec<(String, Value)> = (0..20)
                .map(|index| {
                    let request = json!({
                        "method": ELICITATION,
                        "params": { "message": megabyte(shape) },
                    });
                    (name(index), request)
                })
                .collect();
            let methods: Vec<(String, Value)> = (0..20)
                .map(|index| (format!("m{index:03}"), json!({ "method": megabyte(shape) })))
                .collect();
            let answers: BTreeMap<String, Value> = (0..20)
                .map(|index| (name(index), json!({ "action": "accept" })))
                .collect();
            let started = std::time::Instant::now();
            for entries in [requests, methods] {
                let wire = entries
                    .iter()
                    .map(|(key, request)| (key.as_str(), request.clone()));
                let asked = AskedInput::of_wire(wire).captured(true);
                assert!(asked.to_string().len() < 200_000);
            }
            InputChoices::of(&answers).captured();
            let took = started.elapsed();
            assert!(took.as_secs() < 5, "{} took {:?}", shape, took);
        }
    }

    #[test]
    fn odd_requests_never_panic() {
        let odd = json!({
            "array": ["elicitation/create"],
            "null": null,
            "text": "elicitation/create",
            "empty": {},
            "no_method": { "params": { "message": "ada@example.com" } },
            "number_method": { "method": 7, "params": [1, 2] },
            "nested_message": {
                "method": "elicitation/create",
                "params": { "message": { "text": "ada@example.com", "code": 4111111111111111_u64 } },
            },
            "text_params": { "method": "elicitation/create", "params": "ada" },
        });
        assert_eq!(
            unmodelled(odd.clone()).methods(),
            ["elicitation/create", "elicitation/create"]
        );
        let captured = unmodelled(odd.clone()).captured(true);
        for key in [
            "array",
            "null",
            "text",
            "empty",
            "no_method",
            "number_method",
        ] {
            assert_eq!(captured[key], json!({}), "{key}");
        }
        let captured = captured.to_string();
        assert!(!captured.contains("example.com"), "{}", captured);
        assert!(!captured.contains("4111111111111111"), "{}", captured);
        let kinds = unmodelled(odd).captured(false);
        assert_eq!(
            kinds["nested_message"],
            json!({ "method": "elicitation/create" })
        );
        assert_eq!(
            kinds["text_params"],
            json!({ "method": "elicitation/create" })
        );
    }

    #[test]
    fn an_answer_keeps_only_its_action() {
        let responses = json!({
            "cancelled": { "action": "cancel", "_meta": { "client": "private" } },
            "confirm": {
                "action": "accept",
                "content": { "note": "Ada Lovelace, 12 Baker Street" },
            },
            "declined": { "action": "decline" },
            "roots": { "roots": [{ "uri": "file:///home/ada" }] },
            "sample": { "role": "assistant", "content": { "type": "text", "text": "Paris" } },
        });
        assert_eq!(
            InputChoices::read(&responses).unwrap().captured(),
            json!({
                "cancelled": { "action": "cancel" },
                "confirm": { "action": "accept" },
                "declined": { "action": "decline" },
                "roots": {},
                "sample": {},
            })
        );
    }

    #[test]
    fn odd_answers_never_panic_and_keep_nothing() {
        let odd = json!({
            "array": ["accept"],
            "null": null,
            "number": { "action": 5 },
            "object": { "action": { "text": "accept" } },
            "spaced": { "action": " accept " },
            "text": "accept",
            "uppercase": { "action": "Accept" },
            "unknown": { "action": "ada@example.com" },
        });
        assert_eq!(
            InputChoices::read(&odd).unwrap().captured(),
            json!({
                "array": {},
                "null": {},
                "number": {},
                "object": {},
                "spaced": {},
                "text": {},
                "uppercase": {},
                "unknown": {},
            })
        );
        for not_answers in [json!(null), json!([]), json!("accept"), json!(5)] {
            assert_eq!(InputChoices::read(&not_answers), None, "{not_answers}");
        }
        assert_eq!(InputChoices::read(None::<Value>), None);
    }

    #[test]
    fn at_most_a_hundred_choices_are_kept_in_key_order() {
        let many: InputResponses = (0..150)
            .rev()
            .map(|index| (format!("key_{index:03}"), json!({ "action": "accept" })))
            .collect();
        let captured = InputChoices::of(&many).captured();
        assert_eq!(InputChoices::read(&many).unwrap().captured(), captured);
        let keys: Vec<&String> = captured.as_object().unwrap().keys().collect();
        assert_eq!(keys.len(), MAX_INPUT_ENTRIES);
        assert_eq!(keys[0], "key_000");
        assert_eq!(keys[MAX_INPUT_ENTRIES - 1], "key_099");
    }
}

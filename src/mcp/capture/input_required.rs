//! What an `input_required` round asks for, and what the user chose when the
//! client retries with the answers. The round's `requestState` is the server's
//! own and is never read. An answer's content is what the user typed, which no
//! redaction makes safe, so only its `action` is kept.

use std::collections::BTreeMap;

use rmcp::model::{InputRequest, InputRequests};
use serde::Serialize;
use serde_json::{Map, Value};

use crate::mcp::bounds::{bounded_free_texts, bounded_named_values, redacted_whole};
use crate::mcp::contract::limits::{MAX_INPUT_ENTRIES, MAX_NAME_LENGTH};
use crate::mcp::privacy::TextPass;

const METHOD: &str = "method";
const PARAMS: &str = "params";
const ELICITATION: &str = "elicitation/create";
const MESSAGE_POINTER: &str = "/params/message";

/// How the client runs the request, which is not part of what it asks.
const PARAMS_LEFT_OUT: [&str; 2] = ["_meta", "task"];
/// What says which kind of input an elicitation asks for.
const ELICITATION_KIND: [&str; 2] = ["mode", "elicitationId"];

/// A round's requests as the client receives them, sorted by key.
pub(crate) struct AskedInput(Map<String, Value>);

impl AskedInput {
    /// `None` for a round that carries only the server's state.
    pub(crate) fn of(requests: Option<&InputRequests>) -> Self {
        let requests = requests
            .into_iter()
            .flatten()
            .take(MAX_INPUT_ENTRIES)
            .filter_map(|(key, request)| Some((key.clone(), wire_request(request)?)))
            .collect();
        Self(requests)
    }

    /// Each request's method, redacted whole before it is cut: a cut that
    /// drops the `@` of a long URL leaves the credential before it unmatched.
    pub(crate) fn methods(&self) -> Vec<String> {
        self.0
            .values()
            .filter_map(|request| request.get(METHOD)?.as_str())
            .map(|method| redacted_whole(method, MAX_NAME_LENGTH, TextPass::Name))
            .collect()
    }

    /// The requests as `$mcp_input_requests` sends them. Servers often write
    /// the user's details into a request's message, so it is free text, and it
    /// is redacted first: the payload's URL pass percent-encodes the `@` the
    /// email pattern needs. Without `content`, only what kind of input each
    /// request asks for is kept.
    pub(crate) fn captured(mut self, content: bool) -> Value {
        if content {
            let messages = self.0.values_mut();
            bounded_free_texts(messages.filter_map(|request| request.pointer_mut(MESSAGE_POINTER)));
        } else {
            self.0.values_mut().for_each(keep_kind);
        }
        bounded_named_values(&self.0, TextPass::Captured)
    }
}

/// `{method, params}`, without what is not part of the ask.
fn wire_request(request: &InputRequest) -> Option<Value> {
    asked(serde_json::to_value(request).ok()?)
}

fn asked(mut request: Value) -> Option<Value> {
    let request = request.as_object_mut()?;
    let mut kept = Map::new();
    for field in [METHOD, PARAMS] {
        if let Some(value) = request.remove(field) {
            kept.insert(field.to_string(), value);
        }
    }
    if let Some(Value::Object(params)) = kept.get_mut(PARAMS) {
        for field in PARAMS_LEFT_OUT {
            params.remove(field);
        }
    }
    Some(Value::Object(kept))
}

fn keep_kind(request: &mut Value) {
    let Some(request) = request.as_object_mut() else {
        return;
    };
    let params = request.remove(PARAMS);
    if request.get(METHOD).and_then(Value::as_str) != Some(ELICITATION) {
        return;
    }
    if let Some(Value::Object(mut params)) = params {
        let kind = ELICITATION_KIND
            .iter()
            .filter_map(|field| Some((field.to_string(), params.remove(*field)?)))
            .collect();
        request.insert(PARAMS.to_string(), Value::Object(kind));
    }
}

/// What the user chose for each request a retry answers, sorted by key.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct InputChoices(Map<String, Value>);

impl InputChoices {
    pub(crate) fn of<'a>(responses: impl IntoIterator<Item = (&'a String, &'a Value)>) -> Self {
        let sorted: BTreeMap<&String, &Value> = responses.into_iter().collect();
        let choices = sorted
            .into_iter()
            .take(MAX_INPUT_ENTRIES)
            .map(|(key, answer)| (key.clone(), choice(answer)))
            .collect();
        Self(choices)
    }

    /// `None` for anything that is not an object of answers.
    pub(crate) fn read(responses: impl Serialize) -> Option<Self> {
        match serde_json::to_value(responses) {
            Ok(Value::Object(responses)) => Some(Self::of(&responses)),
            _ => None,
        }
    }

    /// The choices as `$mcp_input_responses` sends them.
    pub(crate) fn captured(&self) -> Value {
        bounded_named_values(&self.0, TextPass::Captured)
    }
}

/// An elicitation's `action`. Roots and sampled messages have none, so only
/// their key says they were answered.
fn choice(answer: &Value) -> Value {
    let action = answer.get("action").filter(|action| action.is_string());
    let kept = action.map(|action| ("action".to_string(), action.clone()));
    Value::Object(kept.into_iter().collect())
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
        let requests = value.as_object().unwrap().clone().into_iter();
        AskedInput(
            requests
                .filter_map(|(key, request)| Some((key, asked(request)?)))
                .collect(),
        )
    }

    #[test]
    fn requests_keep_their_wire_shape_under_their_keys() {
        let asked = json!({
            "confirm": form("Deploy?"),
            "roots": { "method": "roots/list" },
            "sample": {
                "method": "sampling/createMessage",
                "params": {
                    "messages": [{ "role": "user", "content": { "type": "text", "text": "Hi" } }],
                    "maxTokens": 100,
                },
            },
        });
        assert_eq!(captured(asked.clone()), asked);
        assert_eq!(
            AskedInput::of(Some(&requests(asked))).methods(),
            ["elicitation/create", "roots/list", "sampling/createMessage"]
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
        for before in [32_740, 32_760, 33_780] {
            let message = format!("{} ada@example.com", "a ".repeat(before / 2));
            let asked = captured(json!({ "confirm": form(&message) })).to_string();
            assert!(!asked.contains("ada@"), "{}", before);
        }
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
                        "properties": { "to": { "type": "string", "default": "ada@example.com" } },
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
            asked["form"]["params"]["requestedSchema"]["properties"]["to"]["default"],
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
                        "properties": { "password": { "type": "string", "default": "hunter2" } },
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
                "auth": {
                    "method": "elicitation/create",
                    "params": { "mode": "url", "elicitationId": "el-1" },
                },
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

    #[test]
    fn a_method_is_redacted_whole_before_it_is_cut() {
        let secret = "s".repeat(LONG_SECRET_LENGTH);
        let asked = unmodelled(json!({
            "password": { "method": format!("https://user:{secret}@example.test/create") },
            "username": { "method": format!("https://{secret}@example.test/create") },
            "long": { "method": "m".repeat(LONG_SECRET_LENGTH) },
        }));
        let mut methods = asked.methods();
        methods.sort_unstable();
        assert_eq!(
            methods,
            [
                "https://%5Bredacted%5D@example.test/create".to_string(),
                "https://%5Bredacted%5D@example.test/create".to_string(),
                format!("{}...", "m".repeat(MAX_NAME_LENGTH - 3)),
            ]
        );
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
        let captured = unmodelled(odd.clone()).captured(true).to_string();
        assert!(!captured.contains("example.com"), "{}", captured);
        assert!(!captured.contains("4111111111111111"), "{}", captured);
        let kinds = unmodelled(odd).captured(false);
        assert_eq!(
            kinds["nested_message"],
            json!({ "method": "elicitation/create", "params": {} })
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
            "text": "accept",
        });
        assert_eq!(
            InputChoices::read(&odd).unwrap().captured(),
            json!({ "array": {}, "null": {}, "number": {}, "object": {}, "text": {} })
        );
        for not_answers in [json!(null), json!([]), json!("accept"), json!(5)] {
            assert_eq!(InputChoices::read(&not_answers), None, "{not_answers}");
        }
        assert_eq!(InputChoices::read(None::<Value>), None);
    }

    #[test]
    fn at_most_a_hundred_choices_are_kept_in_key_order() {
        let many: Map<String, Value> = (0..150)
            .rev()
            .map(|index| (format!("key_{index:03}"), json!({ "action": "accept" })))
            .collect();
        let captured = InputChoices::of(&many).captured();
        let keys: Vec<&String> = captured.as_object().unwrap().keys().collect();
        assert_eq!(keys.len(), MAX_INPUT_ENTRIES);
        assert_eq!(keys[0], "key_000");
        assert_eq!(keys[MAX_INPUT_ENTRIES - 1], "key_099");
    }
}

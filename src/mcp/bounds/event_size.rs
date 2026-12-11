//! Keeps an event's properties within the byte bound without dropping a
//! required property. Payloads shrink first, then the other optional
//! properties, largest first. A round's requests shrink with its parameters but
//! are never dropped: each keeps at least its method. The error message is cut,
//! never dropped, and a required list, such as a listing's tool names, loses
//! entries from its end only as a last resort. Each entry's size is measured
//! once and updated as it shrinks. The client's capability tokens are never
//! shortened: they are dropped whole, after every other optional property.
//! Filler, such as the host's request context, comes last: it takes only the
//! room the event's own properties leave.

use std::collections::HashMap;

use serde_json::{Map, Value};

use super::text::truncate;
use crate::mcp::contract::limits::{HOST_PROPERTIES_HEADROOM, MAX_EVENT_BYTES};
use crate::mcp::contract::properties::{
    CLIENT_CAPABILITIES, ERROR_MESSAGE, INPUT_REQUESTS, INPUT_RESPONSES, PARAMETERS, RESPONSE,
};

/// Each group shrinks together.
const PAYLOADS: [&[&str]; 2] = [&[RESPONSE], &[PARAMETERS, INPUT_REQUESTS]];
/// Objects with one entry per request of a round, under the request's name.
const BY_REQUEST: [&str; 2] = [INPUT_REQUESTS, INPUT_RESPONSES];
const REQUEST_METHOD: &str = "method";
const SHORT_REQUEST_NAME: usize = 64;
const SHRINK_CAPS: [usize; 4] = [4_096, 1_024, 256, 64];
const LAST_RESORT_CAP: usize = 256;
const BUDGET: usize = MAX_EVENT_BYTES - HOST_PROPERTIES_HEADROOM;

pub(crate) fn fit_event_size(
    properties: &mut Map<String, Value>,
    required: &[&str],
    filler: &Map<String, Value>,
) {
    let mut sized = SizedProperties::measure(properties);
    sized.fit(required);
    sized.fill(filler);
}

struct SizedProperties<'a> {
    properties: &'a mut Map<String, Value>,
    entry_sizes: HashMap<String, usize>,
    total: usize,
}

impl<'a> SizedProperties<'a> {
    fn measure(properties: &'a mut Map<String, Value>) -> Self {
        let entry_sizes: HashMap<String, usize> = properties
            .iter()
            .map(|(key, value)| (key.clone(), entry_size(key, value)))
            .collect();
        let total = 1 + entry_sizes.values().sum::<usize>();
        Self {
            properties,
            entry_sizes,
            total,
        }
    }

    fn fit(&mut self, required: &[&str]) {
        if self.fits() {
            return;
        }
        for group in PAYLOADS {
            if self.shrink_or_drop(group) {
                return;
            }
        }
        for key in self.optional_keys_largest_first(required) {
            if self.shrink_or_drop(&[key.as_str()]) {
                return;
            }
        }
        // A shortened token would name a capability no client declared, so
        // the tokens go whole, and only once the rest has given way.
        if self.properties.contains_key(CLIENT_CAPABILITIES) {
            self.drop(CLIENT_CAPABILITIES);
            if self.fits() {
                return;
            }
        }
        self.replace_strings(ERROR_MESSAGE, LAST_RESORT_CAP);
        for key in required {
            if self.fits() {
                return;
            }
            self.drop_trailing_entries(key);
        }
    }

    /// Adds the filler's entries the event lacks, in order, while they fit.
    fn fill(&mut self, filler: &Map<String, Value>) {
        for (key, value) in filler {
            let size = entry_size(key, value);
            if self.properties.contains_key(key) || self.total + size > BUDGET {
                continue;
            }
            self.properties.insert(key.clone(), value.clone());
            self.update(key, Some(size));
        }
    }

    fn fits(&self) -> bool {
        self.total <= BUDGET
    }

    /// Whether the event fits once `keys` are shrunk together or, failing that,
    /// reduced or dropped one after the other.
    fn shrink_or_drop(&mut self, keys: &[&str]) -> bool {
        for cap in SHRINK_CAPS {
            keys.iter().for_each(|key| self.replace_strings(key, cap));
            if self.fits() {
                return true;
            }
        }
        keys.iter().any(|key| self.reduce_or_drop(key))
    }

    /// Whether the event fits once `key` is reduced to what must stay of it or,
    /// when none of it must, dropped.
    fn reduce_or_drop(&mut self, key: &str) -> bool {
        if key == INPUT_REQUESTS {
            // The client's answers give way before the server's questions.
            self.edit(INPUT_RESPONSES, shorten_names);
            if self.fits() {
                return true;
            }
            self.edit(key, keep_methods);
        }
        if BY_REQUEST.contains(&key) && !self.fits() {
            self.edit(key, shorten_names);
        }
        if key != INPUT_REQUESTS && !self.fits() {
            self.drop(key);
        }
        self.fits()
    }

    fn optional_keys_largest_first(&self, required: &[&str]) -> Vec<String> {
        let mut optional: Vec<(&String, &usize)> = self
            .entry_sizes
            .iter()
            .filter(|(key, _)| {
                !required.contains(&key.as_str())
                    && key.as_str() != ERROR_MESSAGE
                    && key.as_str() != CLIENT_CAPABILITIES
            })
            .collect();
        optional.sort_by(|left, right| right.1.cmp(left.1).then_with(|| left.0.cmp(right.0)));
        optional.into_iter().map(|(key, _)| key.clone()).collect()
    }

    fn replace_strings(&mut self, key: &str, cap: usize) {
        match key {
            INPUT_REQUESTS => self.edit(key, |requests| truncate_params(requests, cap)),
            _ => self.edit(key, |value| truncate_strings(value, cap)),
        }
    }

    fn edit(&mut self, key: &str, change: impl FnOnce(&mut Value)) {
        if let Some(value) = self.properties.get_mut(key) {
            change(value);
            let size = entry_size(key, value);
            self.update(key, Some(size));
        }
    }

    fn drop_trailing_entries(&mut self, key: &str) {
        let Some(Value::Array(items)) = self.properties.get_mut(key) else {
            return;
        };
        let mut size = self.entry_sizes.get(key).copied().unwrap_or(0);
        let mut total = self.total;
        while total > BUDGET {
            let Some(item) = items.pop() else {
                break;
            };
            let item_size = json_length(&item) + 1;
            size -= item_size;
            total -= item_size;
        }
        self.entry_sizes.insert(key.to_string(), size);
        self.total = total;
    }

    fn drop(&mut self, key: &str) {
        self.properties.remove(key);
        self.update(key, None);
    }

    fn update(&mut self, key: &str, size: Option<usize>) {
        let previous = self.entry_sizes.remove(key).unwrap_or(0);
        self.total -= previous;
        if let Some(size) = size {
            self.entry_sizes.insert(key.to_string(), size);
            self.total += size;
        }
    }
}

fn truncate_strings(value: &mut Value, cap: usize) {
    match value {
        Value::String(text) => *text = truncate(text, cap),
        Value::Array(items) => items
            .iter_mut()
            .for_each(|item| truncate_strings(item, cap)),
        Value::Object(object) => object
            .values_mut()
            .for_each(|nested| truncate_strings(nested, cap)),
        _ => {}
    }
}

/// Leaves each request's method whole.
fn truncate_params(requests: &mut Value, cap: usize) {
    if let Value::Object(requests) = requests {
        let params = requests
            .values_mut()
            .filter_map(|request| request.get_mut("params"));
        params.for_each(|params| truncate_strings(params, cap));
    }
}

fn keep_methods(requests: &mut Value) {
    let Value::Object(requests) = requests else {
        return;
    };
    for request in requests.values_mut() {
        let method = request.get(REQUEST_METHOD).cloned();
        let kept = method.map(|method| (REQUEST_METHOD.to_string(), method));
        *request = Value::Object(kept.into_iter().collect());
    }
}

/// A name this makes equal to an earlier one gets a number, so no entry is
/// lost.
fn shorten_names(by_request: &mut Value) {
    let Value::Object(entries) = by_request else {
        return;
    };
    for (name, value) in std::mem::take(entries) {
        let mut short = truncate(&name, SHORT_REQUEST_NAME);
        let mut number = 1;
        while entries.contains_key(&short) {
            number += 1;
            let suffix = format!("~{number}");
            let room = SHORT_REQUEST_NAME - suffix.len();
            short = format!("{}{suffix}", truncate(&name, room));
        }
        entries.insert(short, value);
    }
}

/// The bytes an entry adds to compact JSON, its separating comma included.
fn entry_size(key: &str, value: &Value) -> usize {
    json_length(&Value::from(key)) + 1 + json_length(value) + 1
}

fn json_length(value: &Value) -> usize {
    serde_json::to_vec(value).map_or(0, |bytes| bytes.len())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::mcp::contract::properties::{
        CLIENT_NAME, INPUT_REQUEST_METHODS, LISTED_TOOL_NAMES, TOOL_DESCRIPTION, TOOL_NAME,
    };

    fn serialized_size(properties: &Map<String, Value>) -> usize {
        serde_json::to_vec(properties).expect("serializes").len()
    }

    fn properties(value: Value) -> Map<String, Value> {
        value.as_object().cloned().expect("object")
    }

    fn capability_tokens() -> Value {
        let tokens: Vec<String> = (0..32)
            .map(|index| format!("{index:02}{}", "c".repeat(126)))
            .collect();
        json!(tokens)
    }

    #[test]
    fn capability_tokens_stay_whole_while_other_properties_give_way() {
        // The tokens are the largest optional property, and cutting them
        // would be enough to fit; the description gives way instead.
        let names: Vec<String> = (0..1_450).map(|index| format!("{index:062}")).collect();
        let mut map = properties(json!({
            LISTED_TOOL_NAMES: names,
            CLIENT_CAPABILITIES: capability_tokens(),
            TOOL_DESCRIPTION: "d".repeat(3_000),
        }));
        assert!(serialized_size(&map) > BUDGET);
        fit_event_size(&mut map, &[LISTED_TOOL_NAMES], &Map::new());
        assert!(serialized_size(&map) <= BUDGET);
        assert_eq!(map[CLIENT_CAPABILITIES], capability_tokens());
        assert!(map[TOOL_DESCRIPTION].as_str().unwrap().len() < 3_000);
    }

    #[test]
    fn capability_tokens_are_dropped_whole_when_nothing_else_can_give_way() {
        // Fits alone, but not with the tokens.
        let names: Vec<String> = (0..1_500).map(|index| format!("{index:062}")).collect();
        let mut map = properties(json!({
            LISTED_TOOL_NAMES: names,
            CLIENT_CAPABILITIES: capability_tokens(),
        }));
        fit_event_size(&mut map, &[LISTED_TOOL_NAMES], &Map::new());
        assert!(serialized_size(&map) <= BUDGET);
        assert!(!map.contains_key(CLIENT_CAPABILITIES));
        assert_eq!(map[LISTED_TOOL_NAMES].as_array().unwrap().len(), 1_500);
    }

    #[test]
    fn measured_size_matches_serialization() {
        let mut map = properties(json!({ "a": "b", "list": [1, 2], "nested": { "x": null } }));
        let sized = SizedProperties::measure(&mut map);
        let measured = sized.total;
        assert_eq!(measured, serialized_size(&map));
    }

    #[test]
    fn payloads_shrink_before_anything_else() {
        let huge = "x".repeat(200_000);
        let mut map = properties(json!({
            TOOL_NAME: "export",
            TOOL_DESCRIPTION: "exports",
            RESPONSE: { "content": [{ "type": "text", "text": huge }] },
        }));
        fit_event_size(&mut map, &[TOOL_NAME], &Map::new());
        assert!(serialized_size(&map) <= BUDGET);
        assert_eq!(map[TOOL_DESCRIPTION], "exports");
        assert!(map[RESPONSE]["content"][0]["text"].as_str().is_some());
    }

    #[test]
    fn required_properties_survive_and_the_error_message_is_cut() {
        let mut map = properties(json!({
            TOOL_NAME: "t".repeat(60_000),
            ERROR_MESSAGE: "e".repeat(60_000),
            TOOL_DESCRIPTION: "d".repeat(60_000),
        }));
        fit_event_size(&mut map, &[TOOL_NAME], &Map::new());
        assert!(serialized_size(&map) <= BUDGET);
        assert!(map.contains_key(TOOL_NAME));
        assert!(map.contains_key(ERROR_MESSAGE));
    }

    /// An `$mcp_input_required` event, fitted.
    fn fitted_round(optional: Value) -> Map<String, Value> {
        let mut map = properties(json!({ TOOL_NAME: "deploy", CLIENT_NAME: "agent" }));
        map.extend(properties(optional));
        let required = [TOOL_NAME, INPUT_REQUESTS, INPUT_REQUEST_METHODS];
        fit_event_size(&mut map, &required, &Map::new());
        assert!(serialized_size(&map) <= BUDGET);
        map
    }

    /// A request whose size is in numbers, which no cap on strings shortens.
    fn wide_request() -> Value {
        let numbers: Vec<Value> = (0..100).map(Value::from).collect();
        json!({ "method": "elicitation/create", "params": { "schema": vec![numbers; 6] } })
    }

    #[test]
    fn a_rounds_requests_shrink_with_its_parameters() {
        let map = fitted_round(json!({
            PARAMETERS: { "note": "p".repeat(60_000) },
            INPUT_REQUESTS: { "confirm": { "method": "a/b", "params": { "url": "u".repeat(60_000) } } },
        }));
        let note = map[PARAMETERS]["note"].as_str().unwrap().len();
        let url = &map[INPUT_REQUESTS]["confirm"]["params"]["url"];
        assert_eq!(note, SHRINK_CAPS[0]);
        assert_eq!(url.as_str().unwrap().len(), SHRINK_CAPS[0]);
        assert_eq!(map[CLIENT_NAME], "agent");
    }

    #[test]
    fn a_rounds_parameters_are_dropped_before_its_requests_are_reduced() {
        let requests = json!({ "confirm": wide_request() });
        let map = fitted_round(json!({
            PARAMETERS: vec![json!(0); 60_000],
            INPUT_REQUESTS: requests,
        }));
        assert!(!map.contains_key(PARAMETERS));
        assert_eq!(map[INPUT_REQUESTS], requests);
    }

    #[test]
    fn a_rounds_requests_keep_at_least_their_methods() {
        let requests: Map<String, Value> = (0..100)
            .map(|index| (format!("key_{index:03}"), wide_request()))
            .collect();
        let methods = vec!["elicitation/create"; 100];
        let map = fitted_round(json!({
            INPUT_REQUESTS: requests,
            INPUT_REQUEST_METHODS: methods,
        }));
        let kept = map[INPUT_REQUESTS].as_object().expect("requests");
        assert_eq!(kept.len(), 100);
        for request in kept.values() {
            assert_eq!(request, &json!({ "method": "elicitation/create" }));
        }
        assert_eq!(map[INPUT_REQUEST_METHODS], json!(methods));
        assert_eq!(map[CLIENT_NAME], "agent");
    }

    #[test]
    fn a_rounds_methods_stay_whole_however_small_its_params_get() {
        let method = "m".repeat(256);
        let map = fitted_round(json!({
            INPUT_REQUESTS: { "confirm": {
                "method": method,
                "params": { "fields": vec!["f".repeat(2_000); 600] },
            } },
        }));
        let request = &map[INPUT_REQUESTS]["confirm"];
        assert_eq!(request["method"], method.as_str());
        let field = request["params"]["fields"][0].as_str().unwrap();
        assert_eq!(field.len(), SHRINK_CAPS[3]);
    }

    #[test]
    fn shortened_names_that_become_equal_are_numbered() {
        let name = |index: usize| format!("{}{index:03}", "\u{1}".repeat(253));
        let requests: Map<String, Value> = (0..100)
            .map(|index| (name(index), json!({ "method": "roots/list" })))
            .collect();
        let map = fitted_round(json!({ INPUT_REQUESTS: requests }));
        let kept = map[INPUT_REQUESTS].as_object().expect("requests");
        assert_eq!(kept.len(), 100);
        assert!(kept
            .keys()
            .all(|key| key.chars().count() <= SHORT_REQUEST_NAME));
    }

    #[test]
    fn a_clients_answers_give_way_before_the_servers_questions() {
        let question = |region: &str| {
            format!("confirm_the_deletion_of_the_production_database_cluster_in_region_{region}")
        };
        let answers: Map<String, Value> = (0..100)
            .map(|index| {
                let key = format!("{index:03}{}", "\u{1}".repeat(1_997));
                (key, json!({ "action": "accept" }))
            })
            .collect();
        let map = fitted_round(json!({
            INPUT_REQUESTS: {
                question("us_east_1"): { "method": "elicitation/create" },
                question("eu_west_1"): { "method": "elicitation/create" },
            },
            INPUT_RESPONSES: answers,
        }));
        let kept = map[INPUT_REQUESTS].as_object().expect("requests");
        assert!(
            kept.contains_key(&question("us_east_1")),
            "{:?}",
            kept.keys()
        );
        assert!(
            kept.contains_key(&question("eu_west_1")),
            "{:?}",
            kept.keys()
        );
    }

    #[test]
    fn names_that_escape_to_many_bytes_are_shortened_and_every_entry_kept() {
        let by_name = |value: Value| -> Map<String, Value> {
            let name = |index: usize| format!("{index:03}{}", "\u{1}".repeat(253));
            (0..100).map(|index| (name(index), value.clone())).collect()
        };
        let map = fitted_round(json!({
            INPUT_REQUESTS: by_name(json!({ "method": "roots/list" })),
            INPUT_RESPONSES: by_name(json!({ "action": "accept" })),
        }));
        for (key, value) in [
            (INPUT_REQUESTS, json!({ "method": "roots/list" })),
            (INPUT_RESPONSES, json!({ "action": "accept" })),
        ] {
            let entries = map[key].as_object().expect("entries");
            assert_eq!(entries.len(), 100, "{key}");
            assert!(entries.values().all(|entry| entry == &value), "{}", key);
        }
        assert_eq!(map[CLIENT_NAME], "agent");
    }

    #[test]
    fn a_required_list_loses_entries_from_its_end_as_a_last_resort() {
        let names: Vec<Value> = (0..3_000)
            .map(|index| Value::from(format!("tool_number_{index:05}")))
            .collect();
        let mut map = properties(json!({ LISTED_TOOL_NAMES: names }));
        fit_event_size(&mut map, &[LISTED_TOOL_NAMES], &Map::new());
        assert!(serialized_size(&map) <= BUDGET);
        let kept = map[LISTED_TOOL_NAMES].as_array().expect("names");
        assert!(kept.len() > 1_000);
        assert_eq!(kept[0], "tool_number_00000");
    }
}

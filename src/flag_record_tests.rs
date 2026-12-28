use std::collections::HashMap;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::*;
use crate::feature_flags::{FeatureFlagsResponse, FlagValue};

const SOURCE: &str = include_str!("../tests/fixtures/feature_flag_rules_v2/SOURCE.json");
const READERS: &str = include_str!("../tests/fixtures/feature_flag_rules_v2/readers.json");
const VALUES: &str =
    include_str!("../tests/fixtures/feature_flag_rules_v2/v2_value_evaluation.json");

fn parse(json: &str) -> Value {
    serde_json::from_str(json).unwrap()
}

fn read(raw: Value) -> FlagDetail {
    read_flag_detail("flag".into(), raw).expect("not marked failed")
}

fn record(detail: &FlagDetail) -> &FlagRecord {
    detail.record.as_deref().unwrap()
}

/// The JSON object that holds the member `path` names, and the member's name.
fn parent<'a>(root: &'a mut Value, path: &'a str) -> (&'a mut Map<String, Value>, &'a str) {
    let (parent, name) = path.rsplit_once('/').unwrap();
    let parent = root.pointer_mut(parent).unwrap().as_object_mut().unwrap();
    (parent, name)
}

fn reader_response(fixture: &Value, case: &Value) -> Value {
    let mut response = fixture["templates"][case["template"].as_str().unwrap()].clone();
    for path in case["remove"].as_array().into_iter().flatten() {
        let (parent, name) = parent(&mut response, path.as_str().unwrap());
        parent.remove(name);
    }
    for (path, value) in case["set"].as_object().into_iter().flatten() {
        let (parent, name) = parent(&mut response, path);
        parent.insert(name.into(), value.clone());
    }
    response
}

fn flags(response: Value) -> HashMap<String, FlagDetail> {
    match serde_json::from_value(response).unwrap() {
        FeatureFlagsResponse::V2 { flags, .. } => flags,
        FeatureFlagsResponse::Legacy { .. } => panic!("detailed response expected"),
    }
}

#[test]
fn contract_fixtures_are_unchanged() {
    let source = parse(SOURCE);
    for (name, contents) in [
        ("readers.json", READERS),
        ("v2_value_evaluation.json", VALUES),
    ] {
        let digest: String = Sha256::digest(contents.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        assert_eq!(source["files"][name]["sha256"], digest, "{name}");
    }
}

#[test]
fn reads_every_contract_reader_case() {
    let fixture = parse(READERS);
    for case in fixture["cases"].as_array().unwrap() {
        let id = &case["id"];
        let expected = &case["reader"];
        let key = expected["requested_key"].as_str().unwrap();
        let response = reader_response(&fixture, case);
        let raw = response["flags"].get(key).cloned();
        let flags = flags(response);

        for (sibling, expected) in case["sibling_expectations"]
            .as_object()
            .into_iter()
            .flatten()
        {
            assert_eq!(expected["error_code"], "PARSE_ERROR", "{id}");
            assert!(record(&flags[sibling]).unreadable_field.is_some(), "{}", id);
        }
        let failed = raw.as_ref().is_some_and(|raw| raw["failed"] == true);
        let Some(detail) = flags.get(key) else {
            assert!(raw.is_none() || failed, "{}", id);
            continue;
        };
        assert!(!failed, "{}", id);
        assert_eq!(detail.key, key, "{id}");
        let record = record(detail);
        let unreadable = expected["error_code"] == "PARSE_ERROR";
        assert_eq!(record.unreadable_field.is_some(), unreadable, "{id}");
        assert_eq!(
            json!(record.config_version),
            expected["config_version"],
            "{id}"
        );
        if expected["error_code"].is_null() {
            assert_eq!(record.value.as_ref(), Some(&expected["value"]), "{id}");
        } else {
            assert_eq!(record.value, None, "{id}");
            assert!(!detail.enabled, "{}", id);
        }
    }
}

#[test]
fn renders_every_contract_value_like_an_older_record() {
    let fixture = parse(VALUES);
    let mut read_cases = 0;
    for case in fixture["cases"].as_array().unwrap() {
        let Some(legacy) = case.get("legacy") else {
            continue;
        };
        read_cases += 1;
        let metadata = json!({"id": 1, "version": 2, "config_version": 2, "payload": null});
        let response = json!({"flags": {"flag": {
            "key": "flag", "value": case["expected"]["value"], "metadata": metadata
        }}});
        let detail = &flags(response.clone())["flag"];
        assert_eq!(json!(detail.enabled), legacy["enabled"], "{}", case["id"]);
        assert_eq!(json!(detail.variant), legacy["variant"], "{}", case["id"]);

        let response: FeatureFlagsResponse = serde_json::from_value(response).unwrap();
        let (values, payloads) = response.normalize();
        assert_eq!(json!(values["flag"]), legacy["value"], "{}", case["id"]);
        let payload = Some(&legacy["payload"]).filter(|payload| !payload.is_null());
        assert_eq!(payloads.get("flag"), payload, "{}", case["id"]);
    }
    assert!(read_cases > 0);
}

#[test]
fn keeps_the_typed_record() {
    let detail = read(json!({
        "key": "another-key",
        "value": "compact",
        "reason": {"code": "experiment_split", "condition_index": 1, "description": "Matched rule 2"},
        "metadata": {
            "id": 7, "version": 3, "description": "Layout", "has_experiment": true,
            "payload": "{\"columns\":2}", "config_version": 2, "rule_type": "experiment",
            "rule_id": "rule", "variant_key": "arm_a", "forced_variant": true
        }
    }));
    assert_eq!(detail.key, "flag", "the map key is the flag key");
    assert_eq!(
        *record(&detail),
        FlagRecord {
            typed: true,
            value: Some(json!("compact")),
            unreadable_field: None,
            id: Some(7),
            version: Some(3),
            reason_code: Some("experiment_split".into()),
            condition_index: Some(1),
            config_version: Some(2),
            rule_type: Some("experiment".into()),
            rule_id: Some("rule".into()),
            variant_key: Some("arm_a".into()),
            forced_variant: Some(true),
        }
    );
    let reason = detail.reason.unwrap();
    assert_eq!(reason.description.as_deref(), Some("Matched rule 2"));
    let metadata = detail.metadata.unwrap();
    assert_eq!(metadata.payload, Some(json!("{\"columns\":2}")));
    assert_eq!(metadata.has_experiment, Some(true));
}

#[test]
fn a_wrongly_typed_known_field_makes_the_record_unreadable() {
    let wrong = json!([1]);
    let shared = [
        "key",
        "failed",
        "reason",
        "reason.code",
        "reason.condition_index",
        "reason.description",
        "metadata",
        "metadata.id",
        "metadata.version",
        "metadata.description",
        "metadata.has_experiment",
    ];
    let rule_context = [
        "metadata.config_version",
        "metadata.rule_type",
        "metadata.rule_id",
        "metadata.variant_key",
        "metadata.forced_variant",
        "metadata.experiment_id",
    ];
    let typed = json!({"value": true, "reason": {}, "metadata": {"payload": "1"}});
    let older = json!({"enabled": true, "reason": {}, "metadata": {"payload": "1"}});
    let with = |base: &Value, field: &str| {
        let mut raw = base.clone();
        let path = format!("/{}", field.replace('.', "/"));
        let (parent, name) = parent(&mut raw, &path);
        parent.insert(name.into(), wrong.clone());
        read(raw)
    };
    let assert_unreadable = |base: &Value, field: &str| {
        let detail = with(base, field);
        assert_eq!(record(&detail).unreadable_field, Some(field));
        assert_eq!(record(&detail).value, None);
        assert!(!detail.enabled && detail.variant.is_none() && detail.metadata.is_none());
    };

    for field in shared {
        assert_unreadable(&typed, field);
        assert_unreadable(&older, field);
    }
    assert_unreadable(&typed, "value");
    assert_unreadable(&older, "enabled");
    assert_unreadable(&older, "variant");
    for field in rule_context {
        assert_unreadable(&typed, field);
        // An older record's rule context is not read, whatever its type.
        let detail = with(&older, field);
        assert_eq!(record(&detail).unreadable_field, None, "{field}");
        assert_eq!(record(&detail).config_version, Some(1), "{field}");
        assert!(detail.enabled, "{}", field);
    }
    for raw in [json!(null), json!(true), json!("on"), json!([])] {
        assert_eq!(record(&read(raw)).unreadable_field, Some("record"));
    }
}

#[test]
fn null_fields_read_as_absent() {
    let detail = read(json!({
        "key": null, "value": true, "failed": null, "reason": null,
        "metadata": {"id": null, "version": null, "has_experiment": null, "rule_id": null}
    }));
    assert!(detail.enabled);
    assert_eq!((record(&detail).id, record(&detail).version), (None, None));
    let metadata = detail.metadata.unwrap();
    assert_eq!((metadata.id, metadata.version), (0, 0));
}

#[test]
fn reads_integral_numbers_that_fit() {
    let id = |id: Value| {
        let detail = read(json!({"value": true, "metadata": {"id": id}}));
        (record(&detail).id, record(&detail).unreadable_field)
    };
    assert_eq!(id(json!(201.0)), (Some(201), None));
    assert_eq!(id(json!(u64::MAX)), (Some(u64::MAX), None));
    for wrong in [json!(1.5), json!(-1), json!(1e300)] {
        assert_eq!(id(wrong), (None, Some("metadata.id")));
    }
}

#[test]
fn a_number_or_object_value_is_its_own_payload() {
    for value in [json!(0), json!(-1.5), json!({}), json!({"columns": 2})] {
        for metadata in [json!(null), json!({"payload": "\"other\""})] {
            let detail = read(json!({"value": value, "metadata": metadata}));
            assert!(detail.enabled);
            assert_eq!(detail.variant, None);
            assert_eq!(detail.metadata.unwrap().payload.as_ref(), Some(&value));
        }
    }
}

#[test]
fn an_older_record_takes_its_value_from_variant_then_enabled() {
    for (raw, value, typed) in [
        (
            json!({"enabled": true, "variant": "blue"}),
            json!("blue"),
            FlagValue::String("blue".into()),
        ),
        (
            json!({"enabled": true, "variant": null}),
            json!(true),
            FlagValue::Boolean(true),
        ),
        (
            json!({"enabled": false}),
            json!(false),
            FlagValue::Boolean(false),
        ),
    ] {
        let detail = read(raw.clone());
        assert_eq!(record(&detail).value, Some(value));
        assert!(!record(&detail).typed);
        let response: FeatureFlagsResponse =
            serde_json::from_value(json!({"flags": {"flag": raw}})).unwrap();
        assert_eq!(response.normalize().0["flag"], typed);
    }
}

#[test]
fn a_failed_record_has_no_value_whatever_it_carries() {
    for raw in [
        json!({"failed": true}),
        json!({"failed": true, "value": "blue", "metadata": {"payload": "1"}}),
        json!({"failed": true, "value": [], "metadata": 1}),
        json!({"failed": true, "enabled": true, "variant": "blue"}),
    ] {
        assert!(read_flag_detail("flag".into(), raw).is_none());
    }
}

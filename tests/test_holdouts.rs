//! Experiment holdouts: a held-out identifier resolves to `holdout-<id>` before the
//! release conditions (sdk-specs local-feature-flag-evaluator, "Experiment holdouts
//! precede release conditions" and "Holdout membership uses backend-compatible
//! bucketing").
//!
//! Holdout hashes of `holdout-<value>`: user-1 0.17805599206573022,
//! user-5 0.6563813925994418, acme 0.9269703562845474.

use posthog::{FlagCache, FlagValue, LocalEvaluationResponse, LocalEvaluator};
use serde_json::{json, Value};
use std::collections::HashMap;

const USER_1_HOLDOUT_HASH: f64 = 0.17805599206573022;

type Properties = HashMap<String, Value>;

fn holdout(exclusion_percentage: Value) -> Value {
    json!({"id": 727, "exclusion_percentage": exclusion_percentage})
}

/// A flag that selects "control" for everyone, with `filters` merged over that and
/// `fields` over the flag.
fn checkout(filters: Value, fields: Value) -> Value {
    let mut flag = json!({
        "key": "checkout",
        "active": true,
        "filters": {
            "groups": [{"properties": [], "rollout_percentage": 100.0, "variant": "control"}],
            "multivariate": {"variants": [
                {"key": "control", "rollout_percentage": 50.0},
                {"key": "test", "rollout_percentage": 50.0}
            ]}
        }
    });
    for (key, value) in filters.as_object().unwrap() {
        flag["filters"][key] = value.clone();
    }
    for (key, value) in fields.as_object().unwrap() {
        flag[key] = value.clone();
    }
    flag
}

fn evaluator(flags: Vec<Value>) -> LocalEvaluator {
    let response: LocalEvaluationResponse = serde_json::from_value(json!({
        "flags": flags,
        "group_type_mapping": {"0": "company"},
        "cohorts": {}
    }))
    .unwrap();
    let cache = FlagCache::new();
    cache.update(response);
    LocalEvaluator::new(cache)
}

struct Inputs {
    distinct_id: &'static str,
    person_properties: Properties,
    groups: HashMap<String, String>,
    group_properties: HashMap<String, Properties>,
}

fn person(distinct_id: &'static str) -> Inputs {
    Inputs {
        distinct_id,
        person_properties: HashMap::new(),
        groups: HashMap::new(),
        group_properties: HashMap::new(),
    }
}

impl Inputs {
    fn device_id(mut self, device_id: &str) -> Self {
        self.person_properties
            .insert("$device_id".to_string(), json!(device_id));
        self
    }

    fn company(mut self, key: &str) -> Self {
        self.groups.insert("company".to_string(), key.to_string());
        self.group_properties
            .insert("company".to_string(), HashMap::new());
        self
    }

    fn property(mut self, key: &str, value: Value) -> Self {
        self.person_properties.insert(key.to_string(), value);
        self
    }
}

/// `None` when the flag is inconclusive. Single and bulk evaluation must agree, and
/// so must simple evaluation, which can't read flag dependencies, for "checkout".
fn evaluate(flags: Vec<Value>, key: &str, inputs: &Inputs) -> Option<FlagValue> {
    let evaluator = evaluator(flags);
    let single = evaluator
        .evaluate_flag(
            key,
            inputs.distinct_id,
            &inputs.person_properties,
            &inputs.groups,
            &inputs.group_properties,
        )
        .ok()
        .map(|value| value.expect("the flag is defined"));
    let simple = evaluator
        .evaluate_flag_simple(
            key,
            inputs.distinct_id,
            &inputs.person_properties,
            &inputs.groups,
            &inputs.group_properties,
        )
        .ok()
        .map(|value| value.expect("the flag is defined"));
    let bulk = evaluator
        .evaluate_all_flags(
            inputs.distinct_id,
            &inputs.person_properties,
            &inputs.groups,
            &inputs.group_properties,
        )
        .remove(key)
        .expect("the flag is defined")
        .ok();
    assert_eq!(single, bulk, "single vs bulk");
    if key == "checkout" {
        assert_eq!(single, simple, "single vs simple");
    }
    single
}

fn held_out() -> Option<FlagValue> {
    Some(FlagValue::String("holdout-727".to_string()))
}

fn control() -> Option<FlagValue> {
    Some(FlagValue::String("control".to_string()))
}

#[test]
fn partial_membership_uses_the_holdout_hash() {
    let flag = checkout(json!({"holdout": holdout(json!(20))}), json!({}));
    assert_eq!(
        evaluate(vec![flag.clone()], "checkout", &person("user-1")),
        held_out()
    );
    assert_eq!(
        evaluate(vec![flag], "checkout", &person("user-5")),
        control()
    );
}

#[test]
fn a_full_holdout_wins_over_targeting_rollout_and_variant_overrides() {
    let flag = checkout(
        json!({
            "holdout": holdout(json!(100)),
            "groups": [{
                "properties": [{"key": "plan", "value": "pro", "operator": "exact", "type": "person"}],
                "rollout_percentage": 0.0,
                "variant": "test"
            }]
        }),
        json!({}),
    );
    assert_eq!(
        evaluate(vec![flag], "checkout", &person("user-5")),
        held_out()
    );
}

#[test]
fn an_inactive_flag_stays_off() {
    let flag = checkout(
        json!({"holdout": holdout(json!(100))}),
        json!({"active": false}),
    );
    assert_eq!(
        evaluate(vec![flag], "checkout", &person("user-1")),
        Some(FlagValue::Boolean(false))
    );
}

#[test]
fn the_exclusion_percentage_is_clamped() {
    for (percentage, expected) in [
        (json!(150), held_out()),
        (json!(100.0), held_out()),
        (json!(0), control()),
        (json!(-10), control()),
    ] {
        let flag = checkout(json!({"holdout": holdout(percentage.clone())}), json!({}));
        assert_eq!(
            evaluate(vec![flag], "checkout", &person("user-1")),
            expected,
            "exclusion percentage {percentage}"
        );
    }
}

#[test]
fn the_boundary_is_inclusive() {
    let boundary = USER_1_HOLDOUT_HASH * 100.0;
    for (percentage, expected) in [(boundary + 1e-9, held_out()), (boundary - 1e-9, control())] {
        let flag = checkout(json!({"holdout": holdout(json!(percentage))}), json!({}));
        assert_eq!(
            evaluate(vec![flag], "checkout", &person("user-1")),
            expected,
            "exclusion percentage {percentage}"
        );
    }
}

#[test]
fn an_incomplete_or_malformed_holdout_is_ignored() {
    for holdout in [
        json!(null),
        json!("727"),
        json!([727, 100]),
        json!({}),
        json!({"exclusion_percentage": 100}),
        json!({"id": null, "exclusion_percentage": 100}),
        json!({"id": "727", "exclusion_percentage": 100}),
        json!({"id": 727.5, "exclusion_percentage": 100}),
        json!({"id": 727}),
        json!({"id": 727, "exclusion_percentage": null}),
        json!({"id": 727, "exclusion_percentage": "100"}),
    ] {
        let flag = checkout(json!({"holdout": holdout.clone()}), json!({}));
        assert_eq!(
            evaluate(vec![flag], "checkout", &person("user-1")),
            control(),
            "holdout {holdout}"
        );
    }
}

#[test]
fn a_malformed_holdout_does_not_drop_other_flags() {
    let malformed = checkout(json!({"holdout": {"id": "x"}}), json!({"key": "malformed"}));
    let flag = checkout(json!({"holdout": holdout(json!(100))}), json!({}));
    assert_eq!(
        evaluate(vec![malformed, flag], "checkout", &person("user-1")),
        held_out()
    );
}

#[test]
fn a_group_flag_hashes_the_flag_level_group_key() {
    let flag = checkout(
        json!({"holdout": holdout(json!(20)), "aggregation_group_type_index": 0}),
        json!({}),
    );
    assert_eq!(
        evaluate(
            vec![flag.clone()],
            "checkout",
            &person("user-5").company("user-1")
        ),
        held_out()
    );
    assert_eq!(
        evaluate(vec![flag], "checkout", &person("user-1").company("user-5")),
        control()
    );
}

#[test]
fn per_condition_person_aggregation_keeps_the_flag_level_group_key() {
    let flag = checkout(
        json!({
            "holdout": holdout(json!(20)),
            "aggregation_group_type_index": 0,
            "groups": [{
                "properties": [],
                "rollout_percentage": 100.0,
                "variant": "control",
                "aggregation_group_type_index": null
            }]
        }),
        json!({}),
    );
    assert_eq!(
        evaluate(vec![flag], "checkout", &person("user-1").company("user-5")),
        control()
    );
}

#[test]
fn a_group_flag_without_a_group_key_is_inconclusive_unless_the_holdout_is_zero() {
    let company_beta = |percentage: Value| {
        json!({
            "key": "company-beta",
            "active": true,
            "filters": {
                "aggregation_group_type_index": 0,
                "holdout": holdout(percentage),
                "groups": [{"properties": [], "rollout_percentage": 100.0}]
            }
        })
    };
    for percentage in [json!(50), json!(100)] {
        assert_eq!(
            evaluate(
                vec![company_beta(percentage)],
                "company-beta",
                &person("user-1")
            ),
            None
        );
    }
    assert_eq!(
        evaluate(
            vec![company_beta(json!(50))],
            "company-beta",
            &person("user-1").company("")
        ),
        None
    );
    assert_eq!(
        evaluate(
            vec![company_beta(json!(0))],
            "company-beta",
            &person("user-1")
        ),
        Some(FlagValue::Boolean(false))
    );
    // An empty key is no key, so the 0% holdout needs none and the only
    // condition is skipped, whether or not group properties were passed.
    let mut empty_key_without_properties = person("user-1");
    empty_key_without_properties
        .groups
        .insert("company".to_string(), String::new());
    for inputs in [person("user-1").company(""), empty_key_without_properties] {
        assert_eq!(
            evaluate(vec![company_beta(json!(0))], "company-beta", &inputs),
            Some(FlagValue::Boolean(false))
        );
    }
    assert_eq!(
        evaluate(
            vec![company_beta(json!(50))],
            "company-beta",
            &person("user-1").company("acme")
        ),
        Some(FlagValue::Boolean(true))
    );
}

#[test]
fn a_device_bucketed_flag_hashes_the_device_id() {
    let flag = checkout(
        json!({"holdout": holdout(json!(20))}),
        json!({"bucketing_identifier": "device_id"}),
    );
    assert_eq!(
        evaluate(
            vec![flag.clone()],
            "checkout",
            &person("user-5").device_id("user-1")
        ),
        held_out()
    );
    assert_eq!(
        evaluate(
            vec![flag],
            "checkout",
            &person("user-1").device_id("user-5")
        ),
        control()
    );
}

#[test]
fn a_device_bucketed_flag_without_a_device_id_needs_one_for_any_nonzero_holdout() {
    // The person condition needs the device ID too, so a group condition decides
    // the flag once the holdout lets it.
    let flag = |percentage: Value| {
        checkout(
            json!({"holdout": holdout(percentage), "groups": [
                {"properties": [], "rollout_percentage": 100.0, "variant": "control"},
                {"properties": [], "rollout_percentage": 100.0, "variant": "test", "aggregation_group_type_index": 0}
            ]}),
            json!({"bucketing_identifier": "device_id"}),
        )
    };
    let inputs = person("user-1").company("acme");
    for percentage in [json!(20), json!(100)] {
        assert_eq!(
            evaluate(vec![flag(percentage.clone())], "checkout", &inputs),
            None,
            "exclusion percentage {percentage}"
        );
    }
    assert_eq!(
        evaluate(vec![flag(json!(0))], "checkout", &inputs),
        Some(FlagValue::String("test".to_string()))
    );
}

#[test]
fn enrollment_wins_over_a_full_holdout() {
    let flag = checkout(
        json!({"holdout": holdout(json!(100)), "feature_enrollment": true}),
        json!({}),
    );
    for enrolled in [true, false] {
        assert_eq!(
            evaluate(
                vec![flag.clone()],
                "checkout",
                &person("user-1").property("$feature_enrollment/checkout", json!(enrolled))
            ),
            Some(FlagValue::Boolean(enrolled))
        );
    }
}

#[test]
fn bulk_and_dependency_evaluation_see_the_holdout_variant() {
    let parent = checkout(json!({"holdout": holdout(json!(100))}), json!({}));
    let dependent = |value: &str| {
        json!({
            "key": "dependent",
            "active": true,
            "filters": {"groups": [{
                "properties": [{"key": "checkout", "type": "flag", "value": value, "operator": "flag_evaluates_to", "dependency_chain": ["checkout"]}],
                "rollout_percentage": 100.0
            }]}
        })
    };
    let evaluator = evaluator(vec![parent.clone(), dependent("holdout-727")]);
    let all =
        evaluator.evaluate_all_flags("user-5", &HashMap::new(), &HashMap::new(), &HashMap::new());
    assert_eq!(all["checkout"].as_ref().ok().cloned(), held_out());
    assert_eq!(
        all["dependent"].as_ref().ok().cloned(),
        Some(FlagValue::Boolean(true))
    );

    assert_eq!(
        evaluate(
            vec![parent, dependent("control")],
            "dependent",
            &person("user-5")
        ),
        Some(FlagValue::Boolean(false))
    );
}

#[test]
fn definitions_keep_the_holdout_through_serialization() {
    let flag = checkout(json!({"holdout": holdout(json!(20))}), json!({}));
    let response: LocalEvaluationResponse =
        serde_json::from_value(json!({"flags": [flag], "group_type_mapping": {}, "cohorts": {}}))
            .unwrap();
    let round_tripped: LocalEvaluationResponse =
        serde_json::from_value(serde_json::to_value(&response).unwrap()).unwrap();
    let cache = FlagCache::new();
    cache.update(round_tripped);
    let evaluator = LocalEvaluator::new(cache);
    assert_eq!(
        evaluator
            .evaluate_flag(
                "checkout",
                "user-1",
                &HashMap::new(),
                &HashMap::new(),
                &HashMap::new()
            )
            .unwrap(),
        held_out()
    );
}

#[cfg(feature = "async-client")]
mod client {
    use super::*;
    use httpmock::prelude::*;
    use posthog::{ClientOptionsBuilder, EvaluateFlagsOptions};

    async fn client(server: &MockServer, flags: Vec<Value>) -> posthog::Client {
        server.mock(|when, then| {
            when.method(GET).path("/flags/definitions/");
            then.status(200).json_body(json!({
                "flags": flags.clone(),
                "group_type_mapping": {"0": "company"},
                "cohorts": {}
            }));
        });
        let options = ClientOptionsBuilder::default()
            .api_key("phc_test".to_string())
            .host(server.base_url())
            .secret_key("phx_test".to_string())
            .enable_local_evaluation(true)
            .build()
            .unwrap();
        posthog::client(options).await
    }

    fn options(only_evaluate_locally: bool) -> EvaluateFlagsOptions {
        let mut options = EvaluateFlagsOptions::default();
        options.only_evaluate_locally = only_evaluate_locally;
        options.flag_keys = Some(vec!["checkout".to_string()]);
        options
    }

    #[tokio::test]
    async fn a_holdout_resolves_locally_with_its_payload() {
        let server = MockServer::start_async().await;
        let remote = server.mock(|when, then| {
            when.method(POST).path("/flags/");
            then.status(500);
        });
        let flag = checkout(
            json!({
                "holdout": holdout(json!(20)),
                "payloads": {"holdout-727": {"held": true}, "control": {"held": false}}
            }),
            json!({}),
        );
        let client = client(&server, vec![flag]).await;

        for only_evaluate_locally in [true, false] {
            let flags = client
                .evaluate_flags("user-1", options(only_evaluate_locally))
                .await
                .unwrap();
            assert_eq!(flags.get_flag("checkout"), held_out());
            assert_eq!(
                flags.get_flag_payload("checkout"),
                Some(json!({"held": true}))
            );
        }

        let flags = client
            .evaluate_flags("user-5", options(false))
            .await
            .unwrap();
        assert_eq!(flags.get_flag("checkout"), control());
        assert_eq!(
            flags.get_flag_payload("checkout"),
            Some(json!({"held": false}))
        );
        remote.assert_calls(0);
    }
}

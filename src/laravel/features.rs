//! A Laravel feature store that reads PostHog feature flags.

use std::collections::HashMap;
use std::sync::Arc;

use laravel::context::Context;

use laravel::feature::{FeatureStore, ScopeKey, StoredValues};

use crate::{Client, EvaluateFlagsOptions, FeatureFlagEvaluations, FlagValue};

/// The `FEATURE_STORE` name that selects [`PostHogFeatureStore`].
pub const FEATURE_STORE: &str = "posthog";

/// A Laravel feature store, selected with `FEATURE_STORE=posthog`, whose
/// values are PostHog's feature flags for each user.
///
/// A user's flags are evaluated for its `auth_id`, the ID in the scope key,
/// such as `42` in `User|42`. Guests and application-wide features have no
/// PostHog identity, so their `#[flag]` functions decide as usual. A boolean
/// flag is the feature's `bool`, and a multivariate flag's variant is a JSON
/// string, which a rich value such as an enum decodes. A flag that PostHog
/// doesn't return is resolved by its `#[flag]` function and isn't stored.
///
/// A request evaluates each user's flags once, with one `/flags` request, and
/// every check in the request reads that evaluation.
///
/// PostHog's flags are read-only here: updating, forgetting, or purging a
/// feature logs a warning and changes nothing. Change flags in PostHog. Flags
/// that only PostHog defines are available by name through
/// `user.features().find(name)`.
pub struct PostHogFeatureStore {
    client: Arc<Client>,
}

impl PostHogFeatureStore {
    pub(super) fn new(client: Arc<Client>) -> Self {
        Self { client }
    }

    /// The flags of the scope's PostHog identity, evaluated once per request
    /// and identity: Laravel checks features one at a time, and each
    /// evaluation is a `/flags` request. Reading a flag's value sends its
    /// `$feature_flag_called` event.
    async fn flags(
        &self,
        scope: &ScopeKey,
    ) -> laravel::Result<Option<Arc<FeatureFlagEvaluations>>> {
        let Some(distinct_id) = distinct_id(scope) else {
            return Ok(None);
        };
        let distinct_id = distinct_id.to_string();
        if Context::current().is_none() {
            return evaluate(&self.client, distinct_id).await.map(Some);
        }
        // `once_for` closures can't capture, so the client is resolved inside.
        laravel::once_for(distinct_id, async |distinct_id| {
            let client = laravel::resolve::<Client>().await?;
            evaluate(&client, distinct_id).await
        })
        .await
        .map(Some)
    }
}

async fn evaluate(
    client: &Client,
    distinct_id: String,
) -> laravel::Result<Arc<FeatureFlagEvaluations>> {
    let mut context = super::context::recall().unwrap_or_default();
    context.distinct_id = Some(distinct_id);
    let flags = client
        .evaluate_flags_with_context(&context, EvaluateFlagsOptions::default())
        .await
        .map_err(|error| {
            laravel::Error::msg(format!("PostHog couldn't evaluate feature flags: {error}"))
        })?;
    Ok(Arc::new(flags))
}

/// The PostHog distinct ID in a user's scope key, `Kind|id`. Laravel's guest
/// and application-wide keys have no `|`.
fn distinct_id(scope: &ScopeKey) -> Option<&str> {
    let (_, id) = scope.as_str().split_once('|')?;
    let id = id.trim();
    (!id.is_empty()).then_some(id)
}

fn to_json(value: &FlagValue) -> String {
    match value {
        FlagValue::Boolean(enabled) => enabled.to_string(),
        FlagValue::String(variant) => serde_json::Value::String(variant.clone()).to_string(),
    }
}

fn read_only(operation: &str, feature: &str) {
    tracing::warn!(
        feature,
        "PostHog feature flags are read-only in Laravel, so `{operation}` changed nothing. Change the flag in PostHog."
    );
}

impl FeatureStore for PostHogFeatureStore {
    async fn get_many(
        &self,
        features: &[&str],
        scopes: &[ScopeKey],
    ) -> laravel::Result<StoredValues> {
        let mut values = HashMap::new();
        for scope in scopes {
            let Some(flags) = self.flags(scope).await? else {
                continue;
            };
            for feature in features {
                if let Some(value) = flags.get_flag(feature) {
                    values.insert(((*feature).to_string(), scope.clone()), to_json(&value));
                }
            }
        }
        Ok(values)
    }

    async fn add(&self, _: &str, _: &ScopeKey, _: &str) -> laravel::Result<Option<String>> {
        Ok(None)
    }

    async fn set(&self, feature: &str, _: &ScopeKey, _: &str) -> laravel::Result<()> {
        read_only("set", feature);
        Ok(())
    }

    async fn update_all(&self, feature: &str, _: &str) -> laravel::Result<()> {
        read_only("update_all", feature);
        Ok(())
    }

    async fn forget(&self, feature: &str, _: &ScopeKey) -> laravel::Result<()> {
        read_only("forget", feature);
        Ok(())
    }

    async fn purge(&self, features: &[&str]) -> laravel::Result<()> {
        for feature in features {
            read_only("purge", feature);
        }
        Ok(())
    }

    async fn stored_names(&self) -> laravel::Result<Vec<String>> {
        Ok(Vec::new())
    }

    async fn defined_for(&self, scope: &ScopeKey) -> laravel::Result<Vec<String>> {
        Ok(self
            .flags(scope)
            .await?
            .map(|flags| flags.keys())
            .unwrap_or_default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_user_scope_names_its_distinct_id() {
        assert_eq!(distinct_id(&ScopeKey::new("User", 42)), Some("42"));
        assert_eq!(
            distinct_id(&ScopeKey::new("Team", "acme|eu")),
            Some("acme|eu")
        );
        assert_eq!(distinct_id(&ScopeKey::new("User", " ")), None);
    }

    #[test]
    fn flag_values_are_the_json_laravel_decodes() {
        assert_eq!(to_json(&FlagValue::Boolean(true)), "true");
        assert_eq!(
            to_json(&FlagValue::String("seafoam-green".into())),
            "\"seafoam-green\""
        );
    }
}

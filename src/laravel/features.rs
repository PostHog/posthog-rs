//! A Laravel feature store that reads PostHog feature flags.

use std::collections::HashMap;
use std::sync::Arc;

use laravel::context::Context;

use laravel::feature::{FeatureStore, ScopeKey, StoredValues};

use futures_util::future::join_all;

use crate::{Client, EvaluateFlagsOptions, FeatureFlagEvaluations, FlagValue, RequestContext};

/// The `FEATURE_STORE` name that selects [`PostHogFeatureStore`].
pub const FEATURE_STORE: &str = "posthog";

/// A Laravel feature store, selected with `FEATURE_STORE=posthog`, whose
/// values are PostHog's feature flags for each scope.
///
/// A scope's flags are evaluated for the ID in its scope key, such as `42` in
/// `User|42`, as the PostHog distinct ID, as the PHP integration's Pennant
/// driver does. A user's ID is its `auth_id`, so its flags match the events it
/// captures. Another scope, such as a `Team`, is evaluated as the distinct ID
/// in its key too, so give it IDs that no user has, such as `team-42`. Target
/// groups with [`PostHogServiceProvider::with_groups`](super::PostHogServiceProvider::with_groups):
/// the request's groups are sent for the request's own identity. Guests and
/// application-wide features have no PostHog identity, so their `#[flag]`
/// functions decide as usual. A boolean flag is the feature's `bool`, and a
/// multivariate flag's variant is a JSON string, which a rich value such as
/// an enum decodes. A flag that PostHog doesn't return is resolved by its
/// `#[flag]` function and isn't stored.
///
/// A request evaluates each scope's flags once, with one `/flags` request, and
/// every check in the request reads that evaluation. When PostHog can't
/// evaluate a scope's flags, the store logs a warning and its `#[flag]`
/// functions decide, so a PostHog outage doesn't fail the request.
///
/// PostHog's flags are read-only here: updating, forgetting, or purging a
/// feature logs a warning and changes nothing. Change flags in PostHog. Flags
/// that only PostHog defines are available by name through
/// `user.features().find(name)`.
pub struct PostHogFeatureStore {
    client: Arc<Client>,
}

/// At most this many scopes' flags are evaluated at once when Laravel loads a
/// feature for many scopes.
const MAX_CONCURRENT_EVALUATIONS: usize = 8;

impl PostHogFeatureStore {
    pub(super) fn new(client: Arc<Client>) -> Self {
        Self { client }
    }

    /// The flags of the scope's PostHog identity, evaluated once per request
    /// and scope: Laravel checks features one at a time, and each evaluation
    /// is a `/flags` request. Reading a flag's value sends its
    /// `$feature_flag_called` event. `None` when the scope has no PostHog
    /// identity or PostHog couldn't evaluate its flags.
    async fn flags(&self, scope: &ScopeKey) -> Option<Arc<FeatureFlagEvaluations>> {
        distinct_id(scope.as_str())?;
        if Context::current().is_none() {
            return evaluate(&self.client, scope.as_str().to_string()).await;
        }
        // `once_for` closures can't capture, so the client is resolved inside.
        laravel::once_for(scope.as_str().to_string(), async |scope| {
            let client = match laravel::resolve::<Client>().await {
                Ok(client) => client,
                Err(error) => {
                    tracing::warn!("PostHog couldn't evaluate feature flags: {error}");
                    return None;
                }
            };
            evaluate(&client, scope).await
        })
        .await
    }
}

/// Evaluates the flags of the scope keyed `scope`. The request's identity
/// keeps its context, such as its groups and session. Any other identity is
/// evaluated on its own, so it doesn't take the request's visitor.
async fn evaluate(client: &Client, scope: String) -> Option<Arc<FeatureFlagEvaluations>> {
    let distinct_id = distinct_id(&scope)?.to_string();
    let context = super::context::recall()
        .filter(|context| context.get_distinct_id() == Some(distinct_id.as_str()))
        .unwrap_or_else(|| RequestContext::new().distinct_id(distinct_id.clone()));
    let options = EvaluateFlagsOptions {
        groups: context
            .properties
            .get("$groups")
            .and_then(|groups| serde_json::from_value(groups.clone()).ok()),
        ..EvaluateFlagsOptions::default()
    };
    match client.evaluate_flags_with_context(&context, options).await {
        Ok(flags) => Some(Arc::new(flags)),
        Err(error) => {
            tracing::warn!(
                distinct_id,
                "PostHog couldn't evaluate feature flags, so their `#[flag]` functions decide: {error}"
            );
            None
        }
    }
}

/// The PostHog distinct ID in a scope key, `Kind|id`. Laravel's guest and
/// application-wide keys have no `|`.
fn distinct_id(scope: &str) -> Option<&str> {
    let (_, id) = scope.split_once('|')?;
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
        let mut evaluated = Vec::with_capacity(scopes.len());
        for chunk in scopes.chunks(MAX_CONCURRENT_EVALUATIONS) {
            evaluated.extend(join_all(chunk.iter().map(|scope| self.flags(scope))).await);
        }
        let mut values = HashMap::new();
        for (scope, flags) in scopes.iter().zip(evaluated) {
            let Some(flags) = flags else {
                continue;
            };
            for feature in features {
                let value = flags.get_flag(feature);
                // Without a readable value, the `#[flag]` function decides.
                if let Some(value) = value.filter(|_| !flags.is_unreadable(feature)) {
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
            .await
            .map(|flags| flags.keys())
            .unwrap_or_default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_scope_names_its_distinct_id() {
        assert_eq!(distinct_id(ScopeKey::new("User", 42).as_str()), Some("42"));
        assert_eq!(
            distinct_id(ScopeKey::new("Team", "acme|eu").as_str()),
            Some("acme|eu")
        );
        assert_eq!(distinct_id(ScopeKey::new("User", " ").as_str()), None);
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

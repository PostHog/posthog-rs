//! Local targeting shares the validated state transaction with identity and groups.

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use serde_json::Value;

use super::flag_state::FlagState;
use super::{Client, Snapshot};

/// Only the local targeting copy limits depth, so a value nested too deep for it
/// is left out there while the analytics call that carried it goes ahead.
fn targetable(properties: &HashMap<String, Value>) -> impl Iterator<Item = (&String, &Value)> {
    properties
        .iter()
        .filter(|(_, value)| super::within_depth(std::iter::once(*value)))
}

impl FlagState {
    pub(super) fn mirror_person(
        &mut self,
        set: &HashMap<String, Value>,
        set_once: &HashMap<String, Value>,
    ) {
        let mut set_once = targetable(set_once).peekable();
        let mut set = targetable(set).peekable();
        if set_once.peek().is_none() && set.peek().is_none() {
            return;
        }
        let person_properties = Arc::make_mut(&mut self.person_properties);
        for (key, value) in set_once {
            person_properties
                .entry(key.clone())
                .or_insert_with(|| value.clone());
        }
        person_properties.extend(set.map(|(key, value)| (key.clone(), value.clone())));
    }

    pub(super) fn mirror_group(&mut self, group_type: &str, properties: &HashMap<String, Value>) {
        let mut targetable = targetable(properties).peekable();
        if targetable.peek().is_some() {
            Arc::make_mut(&mut self.group_properties)
                .entry(group_type.to_owned())
                .or_default()
                .extend(targetable.map(|(key, value)| (key.clone(), value.clone())));
        }
    }
}

impl Snapshot {
    /// Record a direct flag-targeting change: a `*_for_flags` setter or group
    /// properties. A load already in flight then follows up with the new
    /// targeting. Analytics person properties don't call this, so, as in
    /// posthog-ios and posthog-android, they wait for the next load.
    pub(super) fn retarget_flags(&mut self) {
        // Only compared for equality, so wrapping is harmless.
        self.flag_load.targeting = self.flag_load.targeting.wrapping_add(1);
    }
}

impl Client {
    /// Merge local person targeting without emitting analytics. Null is a value,
    /// not removal. Empty input is ignored. Pass `true` for `reload` to refresh
    /// flags; `false` starts no request and keeps the last-known values, though
    /// a load already in flight continues with the new targeting.
    /// Available while opted out or person profiles are disabled.
    /// Memory changes synchronously; persistence is asynchronous. An update
    /// containing a value nested more than 100 levels deep is rejected as a whole.
    pub fn set_person_properties_for_flags(
        &self,
        properties: HashMap<String, Value>,
        reload: bool,
    ) {
        if properties.is_empty() {
            return;
        }
        self.mutate_flag_targeting(
            |flags| Arc::make_mut(&mut flags.person_properties).extend(properties),
            reload,
        );
    }

    /// Clear all local person targeting. Does not change the analytics profile.
    /// Pass `true` for `reload` to refresh flags even when already empty; `false`
    /// starts no request.
    pub fn reset_person_properties_for_flags(&self, reload: bool) {
        self.mutate_flag_targeting(
            |flags| {
                if !flags.person_properties.is_empty() {
                    flags.person_properties = Arc::default();
                }
            },
            reload,
        );
    }

    /// Merge local targeting for one nonblank group type without changing group
    /// membership or emitting analytics. Empty input is ignored. Pass `true` for
    /// `reload` to refresh flags; `false` starts no request and retains
    /// last-known flags, though a load already in flight continues with the new
    /// targeting.
    /// Available while opted out or person profiles are disabled. Updates with a
    /// value nested more than 100 levels deep are rejected as a whole, without a reload.
    pub fn set_group_properties_for_flags(
        &self,
        group_type: impl Into<String>,
        properties: HashMap<String, Value>,
        reload: bool,
    ) {
        let group_type = group_type.into();
        if group_type.trim().is_empty() || properties.is_empty() {
            return;
        }
        self.mutate_flag_targeting(
            |flags| {
                Arc::make_mut(&mut flags.group_properties)
                    .entry(group_type)
                    .or_default()
                    .extend(properties)
            },
            reload,
        );
    }

    /// Clear one group's local targeting, or all groups when `group_type` is
    /// `None`. Membership is unchanged. Blank types are ignored. Pass `true` for
    /// `reload` to refresh flags, including an already-empty scope; `false`
    /// starts no request.
    pub fn reset_group_properties_for_flags(&self, group_type: Option<&str>, reload: bool) {
        if group_type.is_some_and(|kind| kind.trim().is_empty()) {
            return;
        }
        self.mutate_flag_targeting(
            |flags| match group_type {
                Some(kind) => {
                    if flags.group_properties.contains_key(kind) {
                        Arc::make_mut(&mut flags.group_properties).remove(kind);
                    }
                }
                None => {
                    if !flags.group_properties.is_empty() {
                        flags.group_properties = Arc::default();
                    }
                }
            },
            reload,
        );
    }

    fn mutate_flag_targeting(&self, update: impl FnOnce(&mut FlagState), reload: bool) {
        if self.is_disabled() || self.closed.load(Ordering::Acquire) {
            return;
        }
        if self
            .state
            .as_ref()
            .unwrap()
            .mutate(|state| {
                update(&mut state.flags);
                state.retarget_flags();
            })
            .is_ok()
            && reload
        {
            self.reload_feature_flags();
        }
    }
}

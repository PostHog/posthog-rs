//! Reads the flag records of the `/flags?v=4` response.
//!
//! A record there carries one typed `value` (boolean, string, number, object or
//! null) instead of `enabled` and `variant`, plus a structured reason and rule
//! metadata. A record without `value` comes from a server that does not serve
//! v4: its value is `variant`, or `enabled` when there is no variant, and its
//! config version is 1.
//!
//! The public [`FlagDetail`] holds the legacy rendering of the value, so every
//! getter and event reads the same values from both records. The typed record
//! stays internal, as a [`FlagRecord`].

use std::convert::TryFrom;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use serde_json::{Map, Value};

use crate::feature_flags::{FlagDetail, FlagMetadata, FlagReason};

/// A `/flags` flag record as the SDK read it, kept for typed flag access and
/// exposure events, which are not part of the public API yet.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct FlagRecord {
    /// Whether the record carries a typed `value`, which only `/flags?v=4` sends.
    pub(crate) typed: bool,
    /// The typed value. `None` when the flag has no value or its record could
    /// not be read.
    pub(crate) value: Option<Value>,
    /// The wire path of the known field with the wrong JSON type, such as
    /// `metadata.id`. `None` for a readable record.
    pub(crate) unreadable_field: Option<&'static str>,
    /// The flag ID and version. The public [`FlagMetadata`] reads an absent one
    /// as 0.
    pub(crate) id: Option<u64>,
    pub(crate) version: Option<u32>,
    pub(crate) reason_code: Option<String>,
    pub(crate) condition_index: Option<usize>,
    /// The flag's configuration format: 1 for a record without a typed value.
    pub(crate) config_version: Option<i64>,
    pub(crate) rule_type: Option<String>,
    pub(crate) rule_id: Option<String>,
    pub(crate) variant_key: Option<String>,
    pub(crate) forced_variant: Option<bool>,
}

/// Logs, once per client, that `/flags` answered without typed values.
#[derive(Default)]
pub(crate) struct UntypedFlagsLog(AtomicBool);

impl UntypedFlagsLog {
    pub(crate) fn note(&self, untyped: bool) {
        if untyped && !self.0.swap(true, Ordering::Relaxed) {
            tracing::debug!(
                "The /flags response has no typed flag values, so the server may not \
                 support /flags?v=4. Its flags are read as config version 1."
            );
        }
    }
}

/// The path of a known field with the wrong JSON type.
type Unreadable = &'static str;

/// Reads the record stored under `key`, which is always the flag key.
///
/// Returns `None` for a record the server marked `failed`: it has no value,
/// whatever it carries. A known field with the wrong JSON type makes only this
/// record unreadable, and it then reads as disabled.
pub(crate) fn read_flag_detail(key: String, raw: Value) -> Option<FlagDetail> {
    let Value::Object(mut raw) = raw else {
        // This says nothing about the server's version.
        return Some(unreadable(key, true, "record"));
    };
    if raw.get("failed") == Some(&Value::Bool(true)) {
        return None;
    }
    let typed = raw.contains_key("value");
    Some(read_record(&key, typed, &mut raw).unwrap_or_else(|field| {
        // The value may be sensitive, so only the field is logged.
        tracing::debug!(flag = %key, field, "Unreadable flag record in the /flags response");
        unreadable(key, typed, field)
    }))
}

fn unreadable(key: String, typed: bool, field: Unreadable) -> FlagDetail {
    FlagDetail {
        key,
        enabled: false,
        variant: None,
        reason: None,
        metadata: None,
        record: Some(Arc::new(FlagRecord {
            typed,
            unreadable_field: Some(field),
            ..FlagRecord::default()
        })),
    }
}

fn read_record(
    key: &str,
    typed: bool,
    raw: &mut Map<String, Value>,
) -> Result<FlagDetail, Unreadable> {
    // A `key` that differs from the map key is ignored, but must be a string.
    string(raw, "key", "key")?;
    boolean(raw, "failed", "failed")?;
    let reason = object(raw, "reason", "reason")?
        .map(read_reason)
        .transpose()?;
    let mut record = FlagRecord {
        typed,
        reason_code: reason.as_ref().map(|reason| reason.code.clone()),
        condition_index: reason.as_ref().and_then(|reason| reason.condition_index),
        ..FlagRecord::default()
    };
    if !typed {
        // An older record's rule context, if any, is not read.
        record.config_version = Some(1);
    }
    let mut metadata = object(raw, "metadata", "metadata")?
        .map(|raw| read_metadata(raw, &mut record))
        .transpose()?;

    let (enabled, variant) = if typed {
        match raw.remove("value").unwrap_or_default() {
            Value::Null => (false, None),
            Value::Bool(enabled) => {
                record.value = Some(Value::Bool(enabled));
                (enabled, None)
            }
            Value::String(variant) => {
                record.value = Some(Value::String(variant.clone()));
                (true, Some(variant))
            }
            value @ (Value::Number(_) | Value::Object(_)) => {
                // The value is its own payload. The server sends none with it,
                // and one that is present is ignored.
                metadata
                    .get_or_insert(FlagMetadata {
                        id: 0,
                        version: 0,
                        description: None,
                        payload: None,
                        has_experiment: None,
                    })
                    .payload = Some(value.clone());
                record.value = Some(value);
                (true, None)
            }
            Value::Array(_) => return Err("value"),
        }
    } else {
        let enabled = boolean(raw, "enabled", "enabled")?;
        let variant = string(raw, "variant", "variant")?;
        record.value = match &variant {
            Some(variant) => Some(Value::String(variant.clone())),
            None => enabled.map(Value::Bool),
        };
        (enabled.unwrap_or(false), variant)
    };

    Ok(FlagDetail {
        key: key.to_owned(),
        enabled,
        variant,
        reason,
        metadata,
        record: Some(Arc::new(record)),
    })
}

fn read_reason(mut raw: Map<String, Value>) -> Result<FlagReason, Unreadable> {
    Ok(FlagReason {
        code: string(&mut raw, "code", "reason.code")?.unwrap_or_default(),
        condition_index: integer(&raw, "condition_index", "reason.condition_index")?,
        description: string(&mut raw, "description", "reason.description")?,
    })
}

fn read_metadata(
    mut raw: Map<String, Value>,
    record: &mut FlagRecord,
) -> Result<FlagMetadata, Unreadable> {
    record.id = integer(&raw, "id", "metadata.id")?;
    record.version = integer(&raw, "version", "metadata.version")?;
    if record.typed {
        record.config_version = integer(&raw, "config_version", "metadata.config_version")?;
        record.rule_type = string(&mut raw, "rule_type", "metadata.rule_type")?;
        record.rule_id = string(&mut raw, "rule_id", "metadata.rule_id")?;
        record.variant_key = string(&mut raw, "variant_key", "metadata.variant_key")?;
        record.forced_variant = boolean(&raw, "forced_variant", "metadata.forced_variant")?;
        // Checked like every known field, but not kept: only config version 1
        // records carry one.
        integer::<i64>(&raw, "experiment_id", "metadata.experiment_id")?;
    }
    Ok(FlagMetadata {
        id: record.id.unwrap_or_default(),
        version: record.version.unwrap_or_default(),
        description: string(&mut raw, "description", "metadata.description")?,
        payload: raw.remove("payload").filter(|payload| !payload.is_null()),
        has_experiment: boolean(&raw, "has_experiment", "metadata.has_experiment")?,
    })
}

// Each reader below reads an absent or null field as `None`, and fails with
// `path` when the field has another JSON type.

fn object(
    raw: &mut Map<String, Value>,
    name: &str,
    path: Unreadable,
) -> Result<Option<Map<String, Value>>, Unreadable> {
    match raw.remove(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Object(object)) => Ok(Some(object)),
        Some(_) => Err(path),
    }
}

fn string(
    raw: &mut Map<String, Value>,
    name: &str,
    path: Unreadable,
) -> Result<Option<String>, Unreadable> {
    match raw.remove(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(string)) => Ok(Some(string)),
        Some(_) => Err(path),
    }
}

fn boolean(
    raw: &Map<String, Value>,
    name: &str,
    path: Unreadable,
) -> Result<Option<bool>, Unreadable> {
    match raw.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(boolean)) => Ok(Some(*boolean)),
        Some(_) => Err(path),
    }
}

/// JSON has one number type, so an integral number such as 2.0 is an integer.
/// One that doesn't fit `T` is unreadable.
fn integer<T: TryFrom<i128>>(
    raw: &Map<String, Value>,
    name: &str,
    path: Unreadable,
) -> Result<Option<T>, Unreadable> {
    // Beyond 2^53 a float no longer names one integer.
    const MAX_EXACT: f64 = 9_007_199_254_740_992.0;
    let number = match raw.get(name) {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::Number(number)) => number,
        Some(_) => return Err(path),
    };
    let integer = number
        .as_i64()
        .map(i128::from)
        .or_else(|| number.as_u64().map(i128::from))
        .or_else(|| {
            number
                .as_f64()
                .filter(|float| float.fract() == 0.0 && float.abs() <= MAX_EXACT)
                .map(|float| float as i128)
        });
    integer
        .and_then(|integer| T::try_from(integer).ok())
        .map(Some)
        .ok_or(path)
}

#[cfg(test)]
#[path = "flag_record_tests.rs"]
mod tests;

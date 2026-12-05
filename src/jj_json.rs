//! Newline-separated JSON records from the machine-output runners.
//!
//! The runners trim the output's ends. No JSON value starts or ends with
//! whitespace, so this preserves its contents, but empty records at either
//! end are unrecoverable: `"{}\n\n"` and `"\n{}\n"` both arrive as `"{}"`.
//! Only interior empty records can therefore be rejected reliably.
//!
//! Each record must be a JSON object. ji does not trim individual lines, but
//! serde tolerates JSON whitespace around a value on a line. This is harmless:
//! jj's `json()` emits none, and no field can inject an unescaped newline.

use anyhow::{Context, Result};
use serde::{Deserialize, Deserializer, de::DeserializeOwned, de::Error as _};

/// Zero or more records, one complete JSON object per `\n`-separated line.
/// The final newline is optional; individual lines are never trimmed.
pub(crate) fn json_lines<T: DeserializeOwned>(stdout: &str, what: &str) -> Result<Vec<T>> {
    if stdout.is_empty() {
        return Ok(Vec::new());
    }
    stdout
        .strip_suffix('\n')
        .unwrap_or(stdout)
        .split('\n')
        .enumerate()
        .map(|(index, line)| {
            let number = index + 1;
            anyhow::ensure!(
                !line.is_empty(),
                "{what} contains an empty record at line {number}"
            );
            let value: serde_json::Value = serde_json::from_str(line).with_context(|| {
                format!("{what} has an invalid JSON record at line {number}: {line:?}")
            })?;
            anyhow::ensure!(
                value.is_object(),
                "{what} expected a JSON object at line {number}: {line:?}"
            );
            // Preserve duplicate fields for the record's deserializer to reject.
            serde_json::from_str(line).with_context(|| {
                format!("{what} has an invalid JSON record at line {number}: {line:?}")
            })
        })
        .collect()
}

/// Exactly one record.
pub(crate) fn json_line<T: DeserializeOwned>(stdout: &str, what: &str) -> Result<T> {
    let mut records = json_lines(stdout, what)?;
    anyhow::ensure!(
        records.len() == 1,
        "{what} expected exactly one JSON record, found {}",
        records.len()
    );
    Ok(records.remove(0))
}

/// Zero or one record (empty output is `None`).
pub(crate) fn json_opt_line<T: DeserializeOwned>(stdout: &str, what: &str) -> Result<Option<T>> {
    let mut records = json_lines(stdout, what)?;
    anyhow::ensure!(
        records.len() <= 1,
        "{what} expected at most one JSON record, found {}",
        records.len()
    );
    Ok(records.pop())
}

/// Validate a full change id while deserializing a string field.
pub(crate) fn change_id<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    let id = String::deserialize(d)?;
    if !crate::jujutsu::is_change_id(&id) {
        return Err(D::Error::custom(format!("invalid change id: {id:?}")));
    }
    Ok(id)
}

/// Validate a full commit id using the same check as preserved commits.
pub(crate) fn commit_id<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    let id = String::deserialize(d)?;
    crate::jujutsu::parse_preserved_commit_id(&id).map_err(D::Error::custom)
}

/// Validate every non-null commit id in a reference target's merge terms.
pub(crate) fn optional_commit_ids<'de, D: Deserializer<'de>>(
    d: D,
) -> Result<Vec<Option<String>>, D::Error> {
    #[derive(Deserialize)]
    struct Id(#[serde(deserialize_with = "commit_id")] String);
    Ok(Vec::<Option<Id>>::deserialize(d)?
        .into_iter()
        .map(|id| id.map(|id| id.0))
        .collect())
}

/// 128 lowercase hex digits, the shape `OpHeadId::parse` accepts.
pub(crate) fn op_id<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    let id = String::deserialize(d)?;
    crate::jujutsu::OpHeadId::parse(&id).map_err(D::Error::custom)?;
    Ok(id)
}

/// Validate every full change id in an array.
#[cfg(test)]
pub(crate) fn change_ids<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    #[derive(Deserialize)]
    struct Id(#[serde(deserialize_with = "change_id")] String);
    Ok(Vec::<Id>::deserialize(d)?
        .into_iter()
        .map(|id| id.0)
        .collect())
}

/// Validate every full operation id in an array.
pub(crate) fn op_ids<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    #[derive(Deserialize)]
    struct Id(#[serde(deserialize_with = "op_id")] String);
    Ok(Vec::<Id>::deserialize(d)?
        .into_iter()
        .map(|id| id.0)
        .collect())
}

/// A field that must be present but may be `null`; omission remains an error.
pub(crate) fn required_nullable<'de, D: Deserializer<'de>>(
    d: D,
) -> Result<Option<String>, D::Error> {
    Option::<String>::deserialize(d)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Debug, Deserialize, PartialEq)]
    #[serde(deny_unknown_fields)]
    struct Record {
        #[serde(deserialize_with = "change_id")]
        id: String,
    }

    fn record() -> String {
        serde_json::json!({"id": "k".repeat(32)}).to_string()
    }

    #[test]
    fn empty_output_obeys_cardinality() {
        assert_eq!(json_lines::<Record>("", "test").unwrap(), []);
        assert!(json_opt_line::<Record>("", "test").unwrap().is_none());
        assert!(
            json_line::<Record>("", "test")
                .unwrap_err()
                .to_string()
                .contains("exactly one")
        );
    }

    #[test]
    fn final_newline_is_optional() {
        let raw = format!("{}\n", record());
        assert_eq!(
            json_lines::<Record>(&raw, "test").unwrap(),
            json_lines::<Record>(raw.trim(), "test").unwrap()
        );
        assert_eq!(
            json_opt_line::<Record>(&raw, "test").unwrap(),
            Some(json_line::<Record>(raw.trim(), "test").unwrap())
        );
    }

    #[test]
    fn interior_empty_record_is_rejected() {
        let error =
            json_lines::<Record>(&format!("{}\n\n{}", record(), record()), "test").unwrap_err();
        assert!(error.to_string().contains("empty record"), "{error:#}");
        assert!(error.to_string().contains("line 2"), "{error:#}");
    }

    #[test]
    #[expect(
        clippy::empty_enums,
        reason = "fires inside serde's Deserialize expansion for an empty struct, not on our code"
    )]
    fn runner_trim_absorbs_empty_records_at_the_ends() {
        #[derive(Debug, Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Empty {}
        for raw in ["{}\n\n", "\n{}\n"] {
            assert_eq!(json_lines::<Empty>(raw.trim(), "test").unwrap().len(), 1);
        }
    }

    #[test]
    fn template_error_line_is_quoted() {
        let raw = "<Error: No value set to Option<Commit>>";
        let error = json_lines::<Record>(raw, "test").unwrap_err();
        assert!(error.to_string().contains(&format!("{raw:?}")), "{error:#}");
    }

    #[test]
    fn trailing_non_json_text_is_rejected() {
        for raw in [
            format!("{} trailing", record()),
            format!("{}\ntrailing", record()),
        ] {
            let error = json_lines::<Record>(&raw, "test").unwrap_err();
            assert!(error.to_string().contains("JSON record"), "{error:#}");
        }
    }

    #[test]
    fn adjacent_json_objects_are_rejected() {
        let error = json_lines::<Record>(&format!("{}{}", record(), record()), "test").unwrap_err();
        assert!(
            format!("{error:#}").contains("trailing characters"),
            "{error:#}"
        );
    }

    #[test]
    fn unknown_field_is_rejected() {
        let raw = serde_json::json!({"id": "k".repeat(32), "extra": true}).to_string();
        let error = json_lines::<Record>(&raw, "test").unwrap_err();
        assert!(format!("{error:#}").contains("unknown field"), "{error:#}");
    }

    #[test]
    fn json_object_reader_rejects_non_object_values() {
        for value in ["null", r#""text""#, "17", "2.5", "true", "false", "[]"] {
            let error =
                json_lines::<serde_json::Value>(&format!("{{}}\n{value}"), "test").unwrap_err();
            let message = error.to_string();
            assert!(message.contains("expected a JSON object"), "{message}");
            assert!(message.contains("line 2"), "{message}");
            assert!(message.contains(&format!("{value:?}")), "{message}");
        }
    }

    #[test]
    fn malformed_id_is_rejected() {
        for bad in [
            String::new(),
            "k".repeat(31),
            "K".repeat(32),
            "a".repeat(32),
        ] {
            let raw = format!("{}\n{}", record(), serde_json::json!({"id": bad}));
            let error = json_lines::<Record>(&raw, "test").unwrap_err();
            assert!(format!("{error:#}").contains("change id"), "{error:#}");
        }
    }

    #[test]
    fn nullable_field_is_required() {
        #[derive(Debug, Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Nullable {
            #[serde(deserialize_with = "required_nullable")]
            value: Option<String>,
        }
        assert!(
            json_line::<Nullable>(r#"{"value":null}"#, "test")
                .unwrap()
                .value
                .is_none()
        );
        assert_eq!(
            json_line::<Nullable>(r#"{"value":"x"}"#, "test")
                .unwrap()
                .value
                .as_deref(),
            Some("x")
        );
        let error = json_line::<Nullable>("{}", "test").unwrap_err();
        assert!(
            format!("{error:#}").contains("missing field `value`"),
            "{error:#}"
        );
    }

    #[test]
    fn single_record_readers_reject_multiple_records() {
        let raw = format!("{}\n{}", record(), record());
        assert!(
            json_line::<Record>(&raw, "test")
                .unwrap_err()
                .to_string()
                .contains("exactly one")
        );
        assert!(
            json_opt_line::<Record>(&raw, "test")
                .unwrap_err()
                .to_string()
                .contains("at most one")
        );
    }

    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Ids {
        #[serde(deserialize_with = "commit_id")]
        commit: String,
        #[serde(deserialize_with = "op_id")]
        operation: String,
        #[serde(deserialize_with = "change_ids")]
        changes: Vec<String>,
        #[serde(deserialize_with = "op_ids")]
        operations: Vec<String>,
    }

    fn ids() -> serde_json::Value {
        serde_json::json!({"commit": "a".repeat(40), "operation": "b".repeat(128), "changes": ["k".repeat(32)], "operations": ["c".repeat(128)]})
    }

    #[test]
    fn all_id_validators_accept_full_ids() {
        for length in [40, 64] {
            let mut value = ids();
            value["commit"] = "a".repeat(length).into();
            let parsed = json_line::<Ids>(&value.to_string(), "test").unwrap();
            assert_eq!(parsed.commit, "a".repeat(length));
            assert_eq!(parsed.operation, "b".repeat(128));
            assert_eq!(parsed.changes, ["k".repeat(32)]);
            assert_eq!(parsed.operations, ["c".repeat(128)]);
        }
    }

    #[test]
    fn malformed_commit_and_operation_ids_are_rejected() {
        for (field, bad, guard) in [
            ("commit", "a".repeat(39), "commit id"),
            ("commit", "A".repeat(40), "commit id"),
            ("operation", "b".repeat(127), "operation id"),
            ("operation", "B".repeat(128), "operation id"),
        ] {
            let mut value = ids();
            value[field] = bad.into();
            let error = json_line::<Ids>(&value.to_string(), "test").unwrap_err();
            assert!(format!("{error:#}").contains(guard), "{error:#}");
        }
    }

    #[test]
    fn malformed_id_inside_an_array_is_rejected() {
        for (field, guard) in [("changes", "change id"), ("operations", "operation id")] {
            let mut value = ids();
            value[field].as_array_mut().unwrap().push("invalid".into());
            let error = json_lines::<Ids>(&value.to_string(), "test").unwrap_err();
            assert!(format!("{error:#}").contains(guard), "{error:#}");
        }
    }
}

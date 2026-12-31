use super::*;

use serde::de::DeserializeOwned;
use std::path::PathBuf;

pub(super) fn project_path(project: &Path, path: impl AsRef<Path>) -> PathBuf {
    nara_core::vfs::join_native_path(project, path)
}

pub(super) fn take(args: &mut Value, key: &str) -> Value {
    args.as_object_mut()
        .and_then(|fields| fields.remove(key))
        .unwrap_or_default()
}

pub(super) fn with_args<T: DeserializeOwned>(
    args: Value,
    run: impl FnOnce(T) -> ToolOutput,
) -> ToolOutput {
    if !args.is_object() {
        return ToolOutput::invalid("Tool arguments must be a JSON object");
    }
    match serde_json::from_value(args) {
        Ok(args) => run(args),
        Err(error) => ToolOutput::invalid(error.to_string()),
    }
}

// Use typed serde structs for complete tool payloads. These helpers cover
// selectors and flags needed before choosing a worker or a tool family.
pub(super) fn require_str<'a>(args: &'a Value, key: &str) -> Result<&'a str, ToolOutput> {
    args.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ToolOutput::invalid(format!("{key} must be a non-empty string")))
}

pub(super) fn optional_bool(args: &Value, key: &str) -> Result<Option<bool>, ToolOutput> {
    args.get(key)
        .map(|v| {
            v.as_bool()
                .ok_or_else(|| ToolOutput::invalid(format!("{key} must be a boolean")))
        })
        .transpose()
}

pub(super) fn optional_u64(args: &Value, key: &str) -> Result<Option<u64>, ToolOutput> {
    args.get(key)
        .map(|v| {
            v.as_u64()
                .ok_or_else(|| ToolOutput::invalid(format!("{key} must be an unsigned integer")))
        })
        .transpose()
}

#[test]
fn malformed_selectors_flags_and_cursors_never_coerce_to_defaults() {
    for invalid in [json!(-1), json!("1"), json!(1.5), json!(null)] {
        let args = json!({"cursor":invalid,"async":invalid});
        assert!(optional_u64(&args, "cursor").is_err());
        assert!(ToolCall::parse(json!({"name":"nara_verify","arguments":args})).is_err());
    }
    assert!(require_str(&json!({"path":""}), "path").is_err());
    assert!(matches!(optional_bool(&json!({}), "async"), Ok(None)));
    assert!(matches!(
        optional_u64(&json!({"since":u64::MAX}), "since"),
        Ok(Some(u64::MAX))
    ));
}

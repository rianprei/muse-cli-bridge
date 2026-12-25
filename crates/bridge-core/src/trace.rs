//! Operator-controlled trace mode for the pro TUI.
//!
//! Port of `src/muse_cli_bridge/trace_config.py`. Trace mode mirrors the
//! gateway's live event stream plus local device audit events into the TUI.
//! Off by default; only this machine's operator can enable it, through the
//! CLI, the persisted `0600` config, or an explicit environment variable.
//! No remote invoke can change it.

use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::config::{read_private_json, trace_config_path, write_private_json};

pub const TRACE_ENV: &str = "MUSE_TRACE";
const MAX_TRACE_CONFIG_BYTES: u64 = 4096;

/// Injectable check (tests): `env_value` is the raw `MUSE_TRACE` value.
pub fn trace_enabled_with(env_value: Option<&str>, path: &Path) -> bool {
    if let Some(raw) = env_value {
        return matches!(
            raw.trim().to_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        );
    }
    match read_private_json(path, MAX_TRACE_CONFIG_BYTES) {
        Some(Value::Object(map)) => map.get("enabled") == Some(&Value::Bool(true)),
        _ => false,
    }
}

/// Return True only for an explicit, valid, private opt-in.
pub fn trace_enabled() -> bool {
    trace_enabled_with(
        std::env::var(TRACE_ENV).ok().as_deref(),
        &trace_config_path(),
    )
}

/// Persist the operator's choice with private permissions.
/// Returns the Python shape: `{"enabled": bool, "config": path}`.
pub fn set_trace_enabled_to(path: &Path, enabled: bool) -> std::io::Result<Value> {
    write_private_json(path, &json!({ "enabled": enabled }))?;
    Ok(json!({
        "enabled": enabled,
        "config": path.to_string_lossy(),
    }))
}

pub fn set_trace_enabled(enabled: bool) -> std::io::Result<Value> {
    set_trace_enabled_to(&trace_config_path(), enabled)
}

pub fn trace_path() -> PathBuf {
    trace_config_path()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::test_support::temp_dir;

    #[test]
    fn env_wins_over_config_both_ways() {
        let dir = temp_dir("trace");
        let path = dir.join("trace.json");
        assert!(!trace_enabled_with(None, &path));
        assert!(trace_enabled_with(Some(" On "), &path));
        assert!(!trace_enabled_with(Some("0"), &path));
        set_trace_enabled_to(&path, true).unwrap();
        assert!(trace_enabled_with(None, &path));
        assert!(!trace_enabled_with(Some("false"), &path));
        let result = set_trace_enabled_to(&path, false).unwrap();
        assert_eq!(result["enabled"], json!(false));
        assert!(!trace_enabled_with(None, &path));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn loose_config_does_not_enable_trace() {
        let dir = temp_dir("trace-loose");
        let path = dir.join("trace.json");
        std::fs::write(&path, r#"{"enabled": true}"#).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        assert!(!trace_enabled_with(None, &path));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

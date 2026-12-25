//! Persisted device approval posture (`approval.json`, no secrets).
//!
//! Port of the approval-mode section of `device/tools.py`:
//! `on-request` is the default and the fail-closed value — an absent,
//! insecure or malformed file can never silently enable auto-approval.
//! `trusted` auto-approves in-workspace file edits only; shell still asks.
//! `auto` executes every device command with no approval ask; it is an
//! explicit operator opt-in and is never a fallback.

use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::config::{approval_config_path, read_private_json, write_private_json};
use crate::errors::BridgeError;

pub const MAX_APPROVAL_CONFIG_BYTES: u64 = 4 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum ApprovalMode {
    /// Every mutating device action asks a human (default, fail-closed).
    #[default]
    #[serde(rename = "on-request")]
    OnRequest,
    /// Auto-approve in-workspace file edits only; shell still asks.
    #[serde(rename = "trusted")]
    Trusted,
    /// Execute every device command, including shell, with no ask.
    #[serde(rename = "auto")]
    Auto,
}

impl ApprovalMode {
    pub const ALL: [ApprovalMode; 3] = [
        ApprovalMode::OnRequest,
        ApprovalMode::Trusted,
        ApprovalMode::Auto,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            ApprovalMode::OnRequest => "on-request",
            ApprovalMode::Trusted => "trusted",
            ApprovalMode::Auto => "auto",
        }
    }

    /// Exact parse only; anything else is `None`, never a permissive default.
    pub fn parse(value: &str) -> Option<ApprovalMode> {
        match value {
            "on-request" => Some(ApprovalMode::OnRequest),
            "trusted" => Some(ApprovalMode::Trusted),
            "auto" => Some(ApprovalMode::Auto),
            _ => None,
        }
    }
}

impl std::fmt::Display for ApprovalMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Return the persisted mode from `path`; any anomaly fails closed.
pub fn load_approval_mode_from(path: &Path) -> ApprovalMode {
    let Some(data) = read_private_json(path, MAX_APPROVAL_CONFIG_BYTES) else {
        return ApprovalMode::OnRequest;
    };
    data.get("mode")
        .and_then(|mode| mode.as_str())
        .and_then(ApprovalMode::parse)
        .unwrap_or(ApprovalMode::OnRequest)
}

/// Return the persisted mode; any anomaly fails closed to `on-request`.
pub fn load_approval_mode() -> ApprovalMode {
    load_approval_mode_from(&approval_config_path())
}

/// Validate and persist one mode to `path`; return the canonical value.
///
/// Errors carry only fixed codes (`invalid_approval_mode`,
/// `state_write_failed`), mirroring Python's `ToolError` codes.
pub fn save_approval_mode_to(path: &Path, mode: &str) -> Result<ApprovalMode, BridgeError> {
    let parsed = ApprovalMode::parse(mode).ok_or_else(|| {
        BridgeError::new("invalid_approval_mode").with_code("invalid_approval_mode")
    })?;
    write_private_json(path, &json!({ "mode": parsed.as_str() }))
        .map_err(|_| BridgeError::new("state_write_failed").with_code("state_write_failed"))?;
    Ok(parsed)
}

/// Validate and persist one mode; return the canonical value.
pub fn save_approval_mode(mode: &str) -> Result<ApprovalMode, BridgeError> {
    save_approval_mode_to(&approval_config_path(), mode)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{file_mode, test_support::temp_dir};

    #[test]
    fn parse_is_exact() {
        assert_eq!(ApprovalMode::parse("auto"), Some(ApprovalMode::Auto));
        assert_eq!(ApprovalMode::parse("AUTO"), None);
        assert_eq!(ApprovalMode::parse(""), None);
        assert_eq!(ApprovalMode::default(), ApprovalMode::OnRequest);
    }

    #[test]
    fn missing_or_malformed_config_fails_closed() {
        let dir = temp_dir("approval");
        let path = dir.join("approval.json");
        assert_eq!(load_approval_mode_from(&path), ApprovalMode::OnRequest);
        std::fs::write(&path, "not json").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        assert_eq!(load_approval_mode_from(&path), ApprovalMode::OnRequest);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn loose_mode_config_cannot_enable_auto() {
        let dir = temp_dir("approval-loose");
        let path = dir.join("approval.json");
        std::fs::write(&path, r#"{"mode": "auto"}"#).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        assert_eq!(load_approval_mode_from(&path), ApprovalMode::OnRequest);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_round_trips_at_0600_and_rejects_invalid() {
        let dir = temp_dir("approval-save");
        let path = dir.join("cfg").join("approval.json");
        assert_eq!(
            save_approval_mode_to(&path, "trusted").unwrap(),
            ApprovalMode::Trusted
        );
        assert_eq!(file_mode(&path), Some(0o600));
        assert_eq!(load_approval_mode_from(&path), ApprovalMode::Trusted);
        let err = save_approval_mode_to(&path, "yolo").unwrap_err();
        assert_eq!(err.safe_code(), "invalid_approval_mode");
        assert_eq!(load_approval_mode_from(&path), ApprovalMode::Trusted);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

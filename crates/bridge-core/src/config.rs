//! Config paths and private-file primitives shared by every crate.
//!
//! Paths match the Python bridge exactly: everything operator-local lives
//! under `~/.config/muse-cli-bridge/`, resolved at call time so tests (and
//! a redirected `HOME`) are honoured. Private JSON is written `0600` under a
//! `0700` directory and read back only when it is a regular, non-symlink
//! file with no group/other permission bits — the fail-closed shape the
//! Python `load_approval_mode` / `trace_enabled` guards use.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde_json::Value;

/// Expand a leading `~` / `~/` against `home` (Python `Path.expanduser`).
pub fn expanduser_with(path: &str, home: &Path) -> PathBuf {
    if path == "~" {
        return home.to_path_buf();
    }
    if let Some(rest) = path.strip_prefix("~/") {
        return home.join(rest);
    }
    PathBuf::from(path)
}

/// The operator's home directory (`$HOME`, else the platform lookup).
pub fn home_dir() -> PathBuf {
    if let Ok(home) = std::env::var("HOME") {
        if !home.trim().is_empty() {
            return PathBuf::from(home);
        }
    }
    dirs::home_dir().unwrap_or_else(|| PathBuf::from("~"))
}

pub fn expanduser(path: &str) -> PathBuf {
    expanduser_with(path, &home_dir())
}

/// `~/.config/muse-cli-bridge` for a given home (test seam).
pub fn config_dir_with_home(home: &Path) -> PathBuf {
    home.join(".config").join("muse-cli-bridge")
}

/// `~/.config/muse-cli-bridge`, resolved at call time.
pub fn config_dir() -> PathBuf {
    config_dir_with_home(&home_dir())
}

macro_rules! config_path {
    ($name:ident, $file:literal) => {
        pub fn $name() -> PathBuf {
            config_dir().join($file)
        }
    };
}

config_path!(approval_config_path, "approval.json");
config_path!(routes_policy_path, "routes.yaml");
config_path!(trace_config_path, "trace.json");
config_path!(event_log_path, "events.jsonl");
config_path!(approval_inbox_path, "approvals.json");
config_path!(automations_path, "automations.jsonl");
config_path!(device_state_path, "device.json");
config_path!(workspaces_config_path, "workspaces.json");

/// `~/.config/muse-cli-bridge/memory` (workflow remember/recall).
pub fn memory_dir() -> PathBuf {
    config_dir().join("memory")
}

/// Activity/autonomy directory: `MUSE_BRIDGE_ACTIVITY_DIR` override wins
/// (Python `device/activity.py::_default_dir`).
pub fn activity_dir() -> PathBuf {
    match std::env::var("MUSE_BRIDGE_ACTIVITY_DIR") {
        Ok(raw) if !raw.trim().is_empty() => expanduser(raw.trim()),
        _ => config_dir(),
    }
}

/// Create `dir` (and parents) and tighten it to `0700` on Unix.
pub fn ensure_private_dir(dir: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

/// Atomically replace `path` with private `0600` JSON; never log its content.
///
/// Port of `_write_private_json`, hardened in one respect: a symlink target
/// is refused instead of followed, so a planted link cannot redirect a
/// config write outside the private directory. The write itself goes to a
/// sibling temp file and is renamed over the target.
pub fn write_private_json(path: &Path, payload: &Value) -> std::io::Result<()> {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "refusing to write through a symlink",
            ));
        }
    }
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            ensure_private_dir(parent)?;
        }
    }
    let text = format!(
        "{}\n",
        serde_json::to_string_pretty(payload).unwrap_or_default()
    );
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    let write = (|| -> std::io::Result<()> {
        let mut options = fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        file.write_all(text.as_bytes())?;
        file.flush()?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, path)
    })();
    if write.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    write
}

/// Read a private JSON config, fail-closed: `None` unless `path` is a
/// regular non-symlink file, mode has no group/other bits, size is within
/// `max_bytes`, and the content parses as JSON.
pub fn read_private_json(path: &Path, max_bytes: u64) -> Option<Value> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() || meta.len() > max_bytes {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o077 != 0 {
            return None;
        }
    }
    let raw = fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

/// Unix permission bits of `path`, or `None` when it cannot be stat'ed.
/// Metadata only — contents are never opened here.
pub fn file_mode(path: &Path) -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path)
            .ok()
            .map(|m| m.permissions().mode() & 0o7777)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::path::PathBuf;

    /// A unique temp directory per test (no `tempfile` dependency).
    pub fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "bridge-core-{tag}-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn expanduser_only_expands_leading_tilde() {
        let home = Path::new("/home/op");
        assert_eq!(expanduser_with("~", home), PathBuf::from("/home/op"));
        assert_eq!(
            expanduser_with("~/x/y", home),
            PathBuf::from("/home/op/x/y")
        );
        assert_eq!(expanduser_with("/abs", home), PathBuf::from("/abs"));
        assert_eq!(expanduser_with("rel/~", home), PathBuf::from("rel/~"));
    }

    #[test]
    fn config_paths_live_under_dot_config() {
        let dir = config_dir_with_home(Path::new("/home/op"));
        assert_eq!(dir, PathBuf::from("/home/op/.config/muse-cli-bridge"));
    }

    #[test]
    fn private_json_round_trip_is_0600_and_fail_closed() {
        let dir = test_support::temp_dir("config");
        let path = dir.join("nested").join("cfg.json");
        write_private_json(&path, &json!({"mode": "auto"})).unwrap();
        assert_eq!(file_mode(&path), Some(0o600));
        assert_eq!(
            read_private_json(&path, 4096),
            Some(json!({"mode": "auto"}))
        );
        // Loose mode and oversize both fail closed.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert_eq!(read_private_json(&path, 4096), None);
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        assert_eq!(read_private_json(&path, 2), None);
        assert_eq!(read_private_json(&dir.join("missing.json"), 4096), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn private_json_refuses_symlink_target() {
        let dir = test_support::temp_dir("config-link");
        let target = dir.join("target.json");
        std::fs::write(&target, "{}").unwrap();
        let link = dir.join("link.json");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(write_private_json(&link, &json!({"a": 1})).is_err());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "{}");
        assert_eq!(read_private_json(&link, 4096), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

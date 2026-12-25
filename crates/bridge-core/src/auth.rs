//! Discovery of already-existing credential files.
//!
//! Port of `src/muse_cli_bridge/auth.py`. Only file metadata is inspected:
//! contents are never read and never logged. Same paths and env overrides:
//!
//! | engine   | env override                    | default |
//! |----------|---------------------------------|---------|
//! | official | `MUSE_CLI_BRIDGE_AUTH_PATH`     | `~/.config/muse/auth.json` |
//! | noise    | `MUSE_CLI_BRIDGE_COOKIE_PATH`   | `~/.config/muse-cli/cookies.txt` |
//! | cdp      | `MUSE_CLI_BRIDGE_CDP_DATA_DIR`  | `<sibling muse-bridge>/data/accounts.json` |
//!
//! The CDP override names a *data directory* (credential file is
//! `<dir>/accounts.json`); the other two name the file directly.

use std::path::{Path, PathBuf};

use crate::config::{expanduser_with, file_mode, home_dir};
use crate::models::EngineKind;

/// Location and permission state of a credential file. Metadata only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Credential {
    pub kind: EngineKind,
    pub path: PathBuf,
    pub present: bool,
    /// True only when present with mode exactly `0600`.
    pub mode_ok: bool,
    /// Permission bits when present (for the doctor warning line).
    pub mode: Option<u32>,
}

impl Credential {
    pub fn name(&self) -> &'static str {
        self.kind.as_str()
    }
}

/// CDP data-dir candidates for a project root: standalone sibling layout
/// first, then the old merged layout (Python `_CDP_DATA_DIRS`).
pub fn cdp_data_dir_candidates(project_root: &Path) -> [PathBuf; 2] {
    let parent = project_root.parent().unwrap_or(project_root);
    [parent.join("muse-bridge").join("data"), parent.join("data")]
}

/// First existing CDP data dir, else the sibling-layout default.
pub fn cdp_data_dir(project_root: &Path) -> PathBuf {
    let candidates = cdp_data_dir_candidates(project_root);
    candidates
        .iter()
        .find(|dir| dir.is_dir())
        .cloned()
        .unwrap_or_else(|| candidates[0].clone())
}

/// Best-effort project-root discovery for the CDP default path: walk up
/// from the current directory and the executable looking for a checkout
/// marker. Python derives it from `__file__`; a compiled binary has no
/// equivalent, so this only affects the *default* CDP path — the env
/// override always wins.
pub fn discover_project_root() -> PathBuf {
    let mut starts: Vec<PathBuf> = Vec::new();
    if let Ok(cwd) = std::env::current_dir() {
        starts.push(cwd);
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            starts.push(dir.to_path_buf());
        }
    }
    for start in &starts {
        let mut cursor: Option<&Path> = Some(start);
        while let Some(dir) = cursor {
            if dir.join("RUST_REWRITE.md").is_file()
                || dir.join("src").join("muse_cli_bridge").is_dir()
            {
                return dir.to_path_buf();
            }
            cursor = dir.parent();
        }
    }
    starts
        .into_iter()
        .next()
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Injectable discovery (tests): `env` resolves override variables.
pub fn discover_credentials_with(
    home: &Path,
    project_root: &Path,
    env: &dyn Fn(&str) -> Option<String>,
) -> Vec<Credential> {
    // key, env override, default credential file, child appended to override
    let specs: [(EngineKind, &str, PathBuf, Option<&str>); 3] = [
        (
            EngineKind::Official,
            "MUSE_CLI_BRIDGE_AUTH_PATH",
            home.join(".config").join("muse").join("auth.json"),
            None,
        ),
        (
            EngineKind::Noise,
            "MUSE_CLI_BRIDGE_COOKIE_PATH",
            home.join(".config").join("muse-cli").join("cookies.txt"),
            None,
        ),
        (
            EngineKind::Cdp,
            "MUSE_CLI_BRIDGE_CDP_DATA_DIR",
            cdp_data_dir(project_root).join("accounts.json"),
            Some("accounts.json"),
        ),
    ];
    specs
        .into_iter()
        .map(|(kind, env_var, default, child)| {
            let path = match env(env_var) {
                Some(override_value) if !override_value.is_empty() => {
                    let base = expanduser_with(&override_value, home);
                    match child {
                        Some(child) => base.join(child),
                        None => base,
                    }
                }
                _ => default,
            };
            let present = path.exists();
            let mode = if present { file_mode(&path) } else { None };
            let mode_ok = mode == Some(0o600);
            if present && !mode_ok {
                // Path and mode only -- never the file's contents.
                tracing::warn!(
                    "credential file {} has mode {:o}, expected 0600",
                    path.display(),
                    mode.unwrap_or(0)
                );
            }
            Credential {
                kind,
                path,
                present,
                mode_ok,
                mode,
            }
        })
        .collect()
}

/// Report presence and permission state of the three known credentials, in
/// doctor order (official, noise, cdp). Contents are never opened.
pub fn discover_credentials() -> Vec<Credential> {
    discover_credentials_with(&home_dir(), &discover_project_root(), &|name| {
        std::env::var(name).ok()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::test_support::temp_dir;
    use std::collections::HashMap;

    fn env_from(map: HashMap<String, String>) -> impl Fn(&str) -> Option<String> {
        move |name| map.get(name).cloned()
    }

    fn get<'a>(creds: &'a [Credential], kind: EngineKind) -> &'a Credential {
        creds.iter().find(|c| c.kind == kind).unwrap()
    }

    #[test]
    fn loose_mode_is_rejected_without_reading_contents() {
        // Port of test_credential_discovery_rejects_loose_mode.
        let dir = temp_dir("auth-loose");
        let noise = dir.join("cookies.txt");
        std::fs::write(&noise, "hatch_sess=x").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&noise, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        let env = env_from(HashMap::from([(
            "MUSE_CLI_BRIDGE_COOKIE_PATH".to_string(),
            noise.to_string_lossy().into_owned(),
        )]));
        let creds = discover_credentials_with(&dir, &dir, &env);
        let cred = get(&creds, EngineKind::Noise);
        assert!(cred.present);
        assert!(!cred.mode_ok);
        assert!(!format!("{creds:?}").contains("hatch_sess"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_official_is_reported() {
        let dir = temp_dir("auth-missing");
        let env = env_from(HashMap::from([(
            "MUSE_CLI_BRIDGE_AUTH_PATH".to_string(),
            dir.join("auth.json").to_string_lossy().into_owned(),
        )]));
        let creds = discover_credentials_with(&dir, &dir, &env);
        assert!(!get(&creds, EngineKind::Official).present);
        assert!(!get(&creds, EngineKind::Official).mode_ok);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cdp_data_dir_env_points_at_accounts_json() {
        // Port of test_cdp_data_dir_env_points_at_accounts_json.
        let dir = temp_dir("auth-cdp");
        let env = env_from(HashMap::from([(
            "MUSE_CLI_BRIDGE_CDP_DATA_DIR".to_string(),
            dir.to_string_lossy().into_owned(),
        )]));
        let creds = discover_credentials_with(&dir, &dir, &env);
        assert!(!get(&creds, EngineKind::Cdp).present);

        let accounts = dir.join("accounts.json");
        std::fs::write(&accounts, "").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&accounts, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let creds = discover_credentials_with(&dir, &dir, &env);
        let cred = get(&creds, EngineKind::Cdp);
        assert!(cred.present && cred.mode_ok);
        assert_eq!(cred.path, accounts);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cdp_default_prefers_existing_sibling_data_dir() {
        let dir = temp_dir("auth-cdp-default");
        let project = dir.join("muse-cli-bridge");
        std::fs::create_dir_all(&project).unwrap();
        // Neither candidate exists: sibling layout is the default.
        assert_eq!(cdp_data_dir(&project), dir.join("muse-bridge").join("data"));
        // Merged layout exists: it wins over the missing sibling.
        std::fs::create_dir_all(dir.join("data")).unwrap();
        assert_eq!(cdp_data_dir(&project), dir.join("data"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn doctor_order_is_official_noise_cdp() {
        let dir = temp_dir("auth-order");
        let creds = discover_credentials_with(&dir, &dir, &|_| None);
        let names: Vec<_> = creds.iter().map(|c| c.name()).collect();
        assert_eq!(names, ["official", "noise", "cdp"]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

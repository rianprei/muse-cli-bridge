//! Doctor report logic: credential metadata downgrades engine health.
//!
//! Port of `_with_credential_status` / `_credential_health` / `_doctor`
//! in `cli.py`. Metadata only — contents are never read, and the report
//! lines carry no secret values.

use crate::auth::{discover_credentials, Credential};
use crate::models::{Health, HealthStatus};

/// Let credential metadata downgrade a health result; never read contents.
pub fn with_credential_status(health: Health, cred: &Credential) -> Health {
    if !cred.present {
        return Health::with_detail(HealthStatus::MissingAuth, "credential file not found");
    }
    if !cred.mode_ok {
        return Health::with_detail(HealthStatus::Degraded, "credential mode is not 0600");
    }
    health
}

/// Status for an engine without an implementation, from metadata only.
pub fn credential_health(cred: &Credential) -> Health {
    with_credential_status(
        Health::with_detail(HealthStatus::Unavailable, "engine not wired up yet"),
        cred,
    )
}

/// One doctor line: `<name>: <status>[ - <detail>]`.
pub fn doctor_line(name: &str, health: &Health) -> String {
    if health.detail.is_empty() {
        format!("{name}: {}", health.status)
    } else {
        format!("{name}: {} - {}", health.status, health.detail)
    }
}

/// Metadata-only doctor report (the Rust engines live in bridge-protocol;
/// until they are wired, every engine reports through this path, exactly
/// like Python's not-implemented branch).
pub fn doctor_report() -> Vec<String> {
    discover_credentials()
        .iter()
        .map(|cred| doctor_line(cred.name(), &credential_health(cred)))
        .collect()
}

/// Doctor report with live engine health injected per engine name.
pub fn doctor_report_with(health_for: &dyn Fn(&Credential) -> Health) -> Vec<String> {
    discover_credentials()
        .iter()
        .map(|cred| doctor_line(cred.name(), &with_credential_status(health_for(cred), cred)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::EngineKind;
    use std::path::PathBuf;

    fn cred(present: bool, mode_ok: bool) -> Credential {
        Credential {
            kind: EngineKind::Noise,
            path: PathBuf::from("/nonexistent/cookies.txt"),
            present,
            mode_ok,
            mode: if present { Some(0o600) } else { None },
        }
    }

    #[test]
    fn credential_metadata_downgrades_health() {
        assert_eq!(
            doctor_line("noise", &credential_health(&cred(false, false))),
            "noise: missing_auth - credential file not found"
        );
        assert_eq!(
            doctor_line("noise", &credential_health(&cred(true, false))),
            "noise: degraded - credential mode is not 0600"
        );
        assert_eq!(
            doctor_line(
                "noise",
                &with_credential_status(Health::ok(), &cred(true, true))
            ),
            "noise: ok"
        );
    }
}

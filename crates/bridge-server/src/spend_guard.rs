//! Media spend guards for the image/video generation routes.
//!
//! Concept reimplemented in Rust, inspired by ffroliva/musectl (MIT):
//! generation spends the user's Muse quota, so it is guarded opt-in.
//! When enabled (`MUSE_BRIDGE_MEDIA_SPEND=true|1|yes`) the guard
//!
//! - caps admitted generation attempts per server process
//!   (`MUSE_BRIDGE_MEDIA_MAX_ATTEMPTS`, default 10; `0` admits none),
//! - refuses a request whose fingerprint matches one admitted in the
//!   last 15 minutes (`MUSE_BRIDGE_MEDIA_REPEAT_WINDOW_SECS`, `0`
//!   disables the anti-repeat window), so an accidental double-submit
//!   or an agent retry loop cannot spend twice on the same prompt.
//!
//! Admission is recorded *before* generation runs: a request that was
//! sent upstream may have spent quota even if it later fails, so it
//! counts. A refused duplicate does not consume an attempt. Only a
//! SHA-256 fingerprint is kept in memory — never the prompt or the
//! reference bytes — and nothing is written to disk or the audit log.
//! Reads (`GET /v1/videos/{id}`, `/v1/media/{id}`, ...) are not gated.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

use crate::types::{MediaKind, MediaRequest};

pub const SPEND_ENV: &str = "MUSE_BRIDGE_MEDIA_SPEND";
pub const MAX_ATTEMPTS_ENV: &str = "MUSE_BRIDGE_MEDIA_MAX_ATTEMPTS";
pub const REPEAT_WINDOW_ENV: &str = "MUSE_BRIDGE_MEDIA_REPEAT_WINDOW_SECS";
pub const DEFAULT_MAX_ATTEMPTS: usize = 10;
pub const DEFAULT_REPEAT_WINDOW: Duration = Duration::from_secs(15 * 60);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaSpendGuardConfig {
    pub enabled: bool,
    pub max_attempts: usize,
    pub repeat_window: Duration,
}

impl Default for MediaSpendGuardConfig {
    /// Opt-in: a plain `ServerState::new` is unguarded, exactly as
    /// before; production `serve --http` opts in via the environment.
    fn default() -> Self {
        Self {
            enabled: false,
            max_attempts: DEFAULT_MAX_ATTEMPTS,
            repeat_window: DEFAULT_REPEAT_WINDOW,
        }
    }
}

impl MediaSpendGuardConfig {
    pub fn enabled() -> Self {
        Self {
            enabled: true,
            ..Self::default()
        }
    }

    pub fn from_env() -> Self {
        Self::from_values(
            std::env::var(SPEND_ENV).ok().as_deref(),
            std::env::var(MAX_ATTEMPTS_ENV).ok().as_deref(),
            std::env::var(REPEAT_WINDOW_ENV).ok().as_deref(),
        )
    }

    pub fn from_values(
        spend: Option<&str>,
        max_attempts: Option<&str>,
        repeat_secs: Option<&str>,
    ) -> Self {
        let enabled = matches!(
            spend.map(|s| s.trim().to_ascii_lowercase()).as_deref(),
            Some("true" | "1" | "yes")
        );
        let max_attempts = max_attempts
            .and_then(|s| s.trim().parse::<usize>().ok())
            .unwrap_or(DEFAULT_MAX_ATTEMPTS);
        let repeat_window = repeat_secs
            .and_then(|s| s.trim().parse::<u64>().ok())
            .map(Duration::from_secs)
            .unwrap_or(DEFAULT_REPEAT_WINDOW);
        Self {
            enabled,
            max_attempts,
            repeat_window,
        }
    }
}

/// Why a generation was refused before spending. Carries counts only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpendGuardError {
    /// Same fingerprint admitted inside the anti-repeat window.
    Duplicate { retry_after_secs: u64 },
    /// Per-process attempt cap reached.
    CapExceeded { max_attempts: usize },
}

impl SpendGuardError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Duplicate { .. } => "media_spend_guard_duplicate",
            Self::CapExceeded { .. } => "media_spend_cap_exceeded",
        }
    }

    pub fn message(&self) -> String {
        match self {
            Self::Duplicate { retry_after_secs } => format!(
                "identical media request already admitted recently; \
                 refusing to spend again (retry after {retry_after_secs}s)"
            ),
            Self::CapExceeded { max_attempts } => format!(
                "media spend guard: attempt cap of {max_attempts} per server process reached"
            ),
        }
    }
}

#[derive(Default)]
struct GuardInner {
    attempts: usize,
    seen: HashMap<[u8; 32], Instant>,
}

#[derive(Clone, Default)]
pub struct MediaSpendGuard {
    config: MediaSpendGuardConfig,
    inner: Arc<Mutex<GuardInner>>,
}

impl MediaSpendGuard {
    pub fn new(config: MediaSpendGuardConfig) -> Self {
        Self {
            config,
            inner: Arc::new(Mutex::new(GuardInner::default())),
        }
    }

    pub fn from_env() -> Self {
        Self::new(MediaSpendGuardConfig::from_env())
    }

    pub fn enabled(&self) -> bool {
        self.config.enabled
    }

    /// Admitted attempts so far (diagnostics/tests; no prompt data).
    pub fn attempts(&self) -> usize {
        self.lock().attempts
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, GuardInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Check-and-record one generation attempt. Call immediately
    /// before handing the request to the media engine.
    pub fn admit(&self, request: &MediaRequest) -> Result<(), SpendGuardError> {
        self.admit_at(request, Instant::now())
    }

    fn admit_at(&self, request: &MediaRequest, now: Instant) -> Result<(), SpendGuardError> {
        if !self.config.enabled {
            return Ok(());
        }
        let fingerprint = fingerprint(request);
        let mut inner = self.lock();
        if !self.config.repeat_window.is_zero() {
            inner
                .seen
                .retain(|_, admitted| now.duration_since(*admitted) < self.config.repeat_window);
            if let Some(admitted) = inner.seen.get(&fingerprint) {
                let remaining = self
                    .config
                    .repeat_window
                    .saturating_sub(now.duration_since(*admitted));
                return Err(SpendGuardError::Duplicate {
                    retry_after_secs: remaining.as_secs().max(1),
                });
            }
        }
        if inner.attempts >= self.config.max_attempts {
            return Err(SpendGuardError::CapExceeded {
                max_attempts: self.config.max_attempts,
            });
        }
        inner.attempts += 1;
        if !self.config.repeat_window.is_zero() {
            inner.seen.insert(fingerprint, now);
        }
        Ok(())
    }
}

/// Stable request fingerprint: kind, whitespace-normalized prompt,
/// size/seconds/format and a hash of each reference. The prompt itself
/// is never stored.
fn fingerprint(request: &MediaRequest) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(match request.kind {
        MediaKind::Image => b"image".as_slice(),
        MediaKind::Video => b"video".as_slice(),
    });
    hasher.update([0]);
    let normalized = request
        .prompt
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    hasher.update(normalized.as_bytes());
    hasher.update([0]);
    hasher.update(request.size.as_deref().unwrap_or("").as_bytes());
    hasher.update([0]);
    hasher.update(request.seconds.unwrap_or(0).to_le_bytes());
    hasher.update(request.output_format.as_deref().unwrap_or("").as_bytes());
    for reference in &request.references {
        hasher.update([0]);
        hasher.update(reference.mime_type.as_bytes());
        hasher.update(Sha256::digest(reference.data_base64.as_bytes()));
    }
    hasher.finalize().into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::MediaReference;

    fn image(prompt: &str) -> MediaRequest {
        MediaRequest {
            kind: MediaKind::Image,
            prompt: prompt.into(),
            size: None,
            seconds: None,
            output_format: None,
            references: vec![],
        }
    }

    #[test]
    fn config_env_semantics() {
        assert!(!MediaSpendGuardConfig::from_values(None, None, None).enabled);
        assert!(!MediaSpendGuardConfig::from_values(Some("false"), None, None).enabled);
        for on in ["true", "1", "yes", " TRUE "] {
            assert!(MediaSpendGuardConfig::from_values(Some(on), None, None).enabled);
        }
        let cfg = MediaSpendGuardConfig::from_values(Some("yes"), Some("3"), Some("60"));
        assert_eq!(cfg.max_attempts, 3);
        assert_eq!(cfg.repeat_window, Duration::from_secs(60));
        // Garbage falls back to the musectl-style defaults, never to open.
        let cfg = MediaSpendGuardConfig::from_values(Some("yes"), Some("many"), Some("soon"));
        assert_eq!(cfg.max_attempts, DEFAULT_MAX_ATTEMPTS);
        assert_eq!(cfg.repeat_window, DEFAULT_REPEAT_WINDOW);
    }

    #[test]
    fn disabled_guard_admits_everything_and_records_nothing() {
        let guard = MediaSpendGuard::default();
        for _ in 0..25 {
            guard.admit(&image("same prompt")).unwrap();
        }
        assert_eq!(guard.attempts(), 0);
    }

    #[test]
    fn cap_and_anti_repeat() {
        let guard = MediaSpendGuard::new(MediaSpendGuardConfig {
            enabled: true,
            max_attempts: 2,
            repeat_window: Duration::from_secs(900),
        });
        let t0 = Instant::now();
        guard.admit_at(&image("a  red\ncircle"), t0).unwrap();
        // Whitespace-normalized duplicate: refused, attempt not consumed.
        let dup = guard.admit_at(&image("a red circle"), t0).unwrap_err();
        assert_eq!(dup.code(), "media_spend_guard_duplicate");
        assert_eq!(guard.attempts(), 1);
        // Different prompt admitted; then the cap bites.
        guard.admit_at(&image("a blue square"), t0).unwrap();
        let cap = guard.admit_at(&image("a green triangle"), t0).unwrap_err();
        assert_eq!(cap, SpendGuardError::CapExceeded { max_attempts: 2 });
        // After the window the same prompt is allowed again (cap aside).
        let guard = MediaSpendGuard::new(MediaSpendGuardConfig {
            enabled: true,
            max_attempts: 10,
            repeat_window: Duration::from_secs(60),
        });
        guard.admit_at(&image("again"), t0).unwrap();
        assert!(guard
            .admit_at(&image("again"), t0 + Duration::from_secs(59))
            .is_err());
        guard
            .admit_at(&image("again"), t0 + Duration::from_secs(61))
            .unwrap();
    }

    #[test]
    fn zero_cap_admits_none_and_zero_window_disables_repeat_check() {
        let guard = MediaSpendGuard::new(MediaSpendGuardConfig {
            enabled: true,
            max_attempts: 0,
            repeat_window: Duration::ZERO,
        });
        assert_eq!(
            guard.admit(&image("x")).unwrap_err(),
            SpendGuardError::CapExceeded { max_attempts: 0 }
        );
        let guard = MediaSpendGuard::new(MediaSpendGuardConfig {
            enabled: true,
            max_attempts: 3,
            repeat_window: Duration::ZERO,
        });
        for _ in 0..3 {
            guard.admit(&image("same")).unwrap();
        }
        assert!(guard.admit(&image("same")).is_err());
    }

    #[test]
    fn fingerprint_distinguishes_kind_size_and_references() {
        let mut video = image("same");
        video.kind = MediaKind::Video;
        assert_ne!(fingerprint(&image("same")), fingerprint(&video));
        let mut sized = image("same");
        sized.size = Some("1024x1024".into());
        assert_ne!(fingerprint(&image("same")), fingerprint(&sized));
        let mut with_ref = image("same");
        with_ref.references = vec![MediaReference {
            mime_type: "image/png".into(),
            data_base64: "AAAA".into(),
            filename: "a.png".into(),
        }];
        assert_ne!(fingerprint(&image("same")), fingerprint(&with_ref));
    }
}

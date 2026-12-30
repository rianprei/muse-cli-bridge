//! Sliding-window `hatch_sess` cookie renewal.
//!
//! Concept reimplemented in Rust, inspired by yodeput/mused (MIT):
//! muse.ai issues a fresh `hatch_sess` via `Set-Cookie` when
//! `/api/auth/check` (and sibling auth calls) validate the session, so
//! capturing that header keeps the saved login fresh instead of letting
//! it expire. A background keep-alive re-runs only the auth check on a
//! slow cadence (default 6h): no chat turn, no VM wake, zero tokens.
//!
//! The cookie value is never logged, returned in an error, or placed in
//! a report. Persistence is atomic (unique temp file in the same
//! directory, mode `0600`, fsync, rename, parent-dir fsync) and keeps
//! the on-disk format the user already has: JSON jar, Netscape jar, or
//! a plain `name=value; ...` header line.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde_json::Value;

pub const COOKIE_NAME: &str = "hatch_sess";
/// Env override for the keep-alive cadence, in hours (fractions allowed).
/// `0` disables the keep-alive. Mirrors the mused knob, renamed.
pub const REFRESH_HOURS_ENV: &str = "MUSE_BRIDGE_COOKIE_REFRESH_HOURS";
pub const DEFAULT_REFRESH_HOURS: f64 = 6.0;
/// Floor for an env-provided cadence: a typo must not hammer auth/check.
const MIN_REFRESH: Duration = Duration::from_secs(60);
const MAX_COOKIE_VALUE_BYTES: usize = 8192;

/// Keep-alive cadence from the environment: unset = 6h, `0`/negative/
/// unparsable-but-zero-like = disabled only when explicitly `0`;
/// garbage falls back to the default rather than disabling silently.
pub fn refresh_interval_from_env() -> Option<Duration> {
    refresh_interval_from_value(std::env::var(REFRESH_HOURS_ENV).ok().as_deref())
}

pub fn refresh_interval_from_value(raw: Option<&str>) -> Option<Duration> {
    let hours = match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None => DEFAULT_REFRESH_HOURS,
        Some(text) => match text.parse::<f64>() {
            Ok(0.0) => return None,
            Ok(hours) if hours > 0.0 && hours.is_finite() => hours,
            _ => DEFAULT_REFRESH_HOURS,
        },
    };
    Some(Duration::from_secs_f64(hours * 3600.0).max(MIN_REFRESH))
}

/// Extract a usable rotated `hatch_sess` value from `Set-Cookie` header
/// values. Only that one cookie is taken (least privilege: unknown
/// cookies are not persisted), deletions (`Max-Age=0`, empty value) and
/// values that could break the jar/header formats are rejected. When
/// several headers rotate it, the last one wins.
pub fn rotated_hatch_sess<'a>(
    set_cookie_values: impl IntoIterator<Item = &'a str>,
) -> Option<String> {
    let mut found = None;
    for header in set_cookie_values {
        let mut segments = header.split(';');
        let Some((name, value)) = segments.next().and_then(|pair| pair.split_once('=')) else {
            continue;
        };
        if name.trim() != COOKIE_NAME {
            continue;
        }
        let value = value.trim();
        let deleted = value.is_empty()
            || segments.any(|attr| {
                let attr = attr.trim();
                attr.split_once('=').is_some_and(|(k, v)| {
                    k.trim().eq_ignore_ascii_case("max-age") && v.trim() == "0"
                })
            });
        if deleted
            || value.len() > MAX_COOKIE_VALUE_BYTES
            || value
                .bytes()
                .any(|b| b.is_ascii_control() || b == b' ' || b == b'\t' || b == b';')
        {
            continue;
        }
        found = Some(value.to_string());
    }
    found
}

/// Merge a rotated value into a `Cookie` header string, preserving the
/// other pairs (and their order) so the in-flight auth sequence and
/// later calls use the fresh cookie immediately.
pub fn merge_cookie_header(existing: &str, rotated: &str) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut replaced = false;
    for pair in existing.split(';') {
        let pair = pair.trim();
        if pair.is_empty() {
            continue;
        }
        match pair.split_once('=') {
            Some((name, _)) if name.trim() == COOKIE_NAME => {
                if !replaced {
                    parts.push(format!("{COOKIE_NAME}={rotated}"));
                    replaced = true;
                }
            }
            _ => parts.push(pair.to_string()),
        }
    }
    if !replaced {
        parts.push(format!("{COOKIE_NAME}={rotated}"));
    }
    parts.join("; ")
}

/// Render the cookie file with `rotated` applied, preserving the
/// existing format. `existing` is the current file text, if any.
fn render_cookie_file(existing: Option<&str>, rotated: &str) -> String {
    if let Some(text) = existing {
        let raw = text.trim();
        // JSON jar: {"cookies": {...}} or a flat object.
        if raw.starts_with('{') {
            if let Ok(mut parsed) = serde_json::from_str::<Value>(raw) {
                if let Some(obj) = parsed.as_object_mut() {
                    match obj.get_mut("cookies").and_then(|v| v.as_object_mut()) {
                        Some(cookies) => {
                            cookies.insert(COOKIE_NAME.into(), Value::String(rotated.to_string()));
                        }
                        None => {
                            obj.insert(COOKIE_NAME.into(), Value::String(rotated.to_string()));
                        }
                    }
                    if let Ok(rendered) = serde_json::to_string(&parsed) {
                        return format!("{rendered}\n");
                    }
                }
            }
        }
        // Netscape jar: tab-separated rows; rewrite only the muse.ai
        // hatch_sess row, keep comments and other domains untouched.
        let mut jar = false;
        let mut replaced = false;
        let mut lines: Vec<String> = Vec::new();
        for line in text.lines() {
            let stripped = line.strip_prefix("#HttpOnly_").unwrap_or(line);
            let columns: Vec<&str> = stripped.split('\t').collect();
            if columns.len() >= 7 {
                jar = true;
                let domain = columns[0].to_lowercase();
                if (domain == "muse.ai" || domain == ".muse.ai") && columns[5] == COOKIE_NAME {
                    if !replaced {
                        let prefix = if line.starts_with("#HttpOnly_") {
                            "#HttpOnly_"
                        } else {
                            ""
                        };
                        let mut cols: Vec<&str> = columns.clone();
                        cols[6] = rotated;
                        lines.push(format!("{prefix}{}", cols.join("\t")));
                        replaced = true;
                    }
                    continue;
                }
            }
            lines.push(line.to_string());
        }
        if jar {
            if !replaced {
                lines.push(format!(
                    "#HttpOnly_.muse.ai\tTRUE\t/\tTRUE\t0\t{COOKIE_NAME}\t{rotated}"
                ));
            }
            return format!("{}\n", lines.join("\n"));
        }
        // Plain header line (or anything else load_cookies accepted).
        if raw.contains('=') {
            return format!("{}\n", merge_cookie_header(raw, rotated));
        }
    }
    format!("{COOKIE_NAME}={rotated}\n")
}

/// Atomically persist `rotated` into the cookie file at `path`
/// (default `~/.config/muse-cli/cookies.txt`), mode `0600`. Errors are
/// fixed strings: no path contents, no cookie value.
pub fn persist_rotated_cookie(path: &Path, rotated: &str) -> Result<(), String> {
    let existing = std::fs::read_to_string(path).ok();
    let rendered = render_cookie_file(existing.as_deref(), rotated);
    write_atomic_0600(path, rendered.as_bytes())
}

fn write_atomic_0600(path: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;
    let parent: PathBuf = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    std::fs::create_dir_all(&parent).map_err(|_| "cookie persist failed".to_string())?;
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let unique = format!(
        ".cookies.tmp-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    );
    let tmp = parent.join(unique);
    let result = (|| -> Result<(), String> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&tmp)
            .map_err(|_| "cookie persist failed".to_string())?;
        file.write_all(bytes)
            .map_err(|_| "cookie persist failed".to_string())?;
        file.sync_all()
            .map_err(|_| "cookie persist failed".to_string())?;
        drop(file);
        std::fs::rename(&tmp, path).map_err(|_| "cookie persist failed".to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
            // Make the rename itself durable.
            if let Ok(dir) = std::fs::File::open(&parent) {
                let _ = dir.sync_all();
            }
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "muse-cookie-refresh-{tag}-{}-{}",
            std::process::id(),
            COUNTER_FOR_TESTS.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }
    static COUNTER_FOR_TESTS: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn parses_only_usable_hatch_sess_rotations() {
        let headers = [
            "other=abc; Path=/; HttpOnly",
            "hatch_sess=fresh-value; Path=/; Max-Age=2592000; HttpOnly; Secure",
        ];
        assert_eq!(rotated_hatch_sess(headers).as_deref(), Some("fresh-value"));
        // Last rotation wins; deletions and junk never replace a session.
        assert_eq!(
            rotated_hatch_sess(["hatch_sess=one", "hatch_sess=two; Path=/"]).as_deref(),
            Some("two")
        );
        assert_eq!(rotated_hatch_sess(["hatch_sess=; Max-Age=0"]), None);
        assert_eq!(rotated_hatch_sess(["hatch_sess=gone; Max-Age=0"]), None);
        assert_eq!(rotated_hatch_sess(["hatch_sess=has space"]), None);
        assert_eq!(rotated_hatch_sess(["hatch_sessx=nope"]), None);
        assert_eq!(rotated_hatch_sess(Vec::<&str>::new()), None);
    }

    #[test]
    fn merge_preserves_other_pairs() {
        assert_eq!(
            merge_cookie_header("a=1; hatch_sess=old; b=2", "new"),
            "a=1; hatch_sess=new; b=2"
        );
        assert_eq!(merge_cookie_header("a=1", "new"), "a=1; hatch_sess=new");
        assert_eq!(
            merge_cookie_header("hatch_sess=old; hatch_sess=older", "new"),
            "hatch_sess=new"
        );
    }

    #[test]
    fn interval_env_semantics() {
        assert_eq!(
            refresh_interval_from_value(None),
            Some(Duration::from_secs(6 * 3600))
        );
        assert_eq!(refresh_interval_from_value(Some("0")), None);
        assert_eq!(
            refresh_interval_from_value(Some("12")),
            Some(Duration::from_secs(12 * 3600))
        );
        // Garbage keeps the default; tiny values are floored.
        assert_eq!(
            refresh_interval_from_value(Some("soon")),
            Some(Duration::from_secs(6 * 3600))
        );
        assert_eq!(
            refresh_interval_from_value(Some("0.0001")),
            Some(Duration::from_secs(60))
        );
    }

    #[test]
    fn persist_preserves_formats_and_mode_0600() {
        // Plain header line.
        let dir = temp_dir("kv");
        let path = dir.join("cookies.txt");
        std::fs::write(&path, "other=keep; hatch_sess=old\n").unwrap();
        persist_rotated_cookie(&path, "new").unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "other=keep; hatch_sess=new\n"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        // No temp file left behind.
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);

        // JSON jar.
        let dir = temp_dir("json");
        let path = dir.join("cookies.txt");
        std::fs::write(&path, r#"{"cookies":{"hatch_sess":"old","other":"keep"}}"#).unwrap();
        persist_rotated_cookie(&path, "new").unwrap();
        let parsed: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(parsed["cookies"]["hatch_sess"], "new");
        assert_eq!(parsed["cookies"]["other"], "keep");

        // Netscape jar: other domains and comments untouched.
        let dir = temp_dir("jar");
        let path = dir.join("cookies.txt");
        std::fs::write(
            &path,
            "# Netscape HTTP Cookie File\n\
             #HttpOnly_.muse.ai\tTRUE\t/\tTRUE\t0\thatch_sess\told\n\
             other.com\tTRUE\t/\tTRUE\t0\thatch_sess\twrong\n",
        )
        .unwrap();
        persist_rotated_cookie(&path, "new").unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("#HttpOnly_.muse.ai\tTRUE\t/\tTRUE\t0\thatch_sess\tnew"));
        assert!(text.contains("other.com\tTRUE\t/\tTRUE\t0\thatch_sess\twrong"));
        assert!(text.starts_with("# Netscape HTTP Cookie File"));

        // Missing file: created as a plain header line, parents included.
        let dir = temp_dir("fresh");
        let path = dir.join("nested/cookies.txt");
        persist_rotated_cookie(&path, "new").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "hatch_sess=new\n");
    }
}

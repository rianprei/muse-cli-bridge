//! Bridge-anything contract layer: strict input validation against the
//! advertised `commands_v2` descriptor, dry-run previews for writes and
//! idempotency keys for mutating commands. The descriptor is the single
//! source of truth: a param that is not in it (or has the wrong type) is
//! refused before approval or execution, never silently coerced.

use std::sync::OnceLock;

use serde_json::{json, Map, Value};

use super::*;

/// Meta params accepted on top of the descriptor. `proactive` is stripped
/// by dispatch; `dry_run` / `idempotency_key` are handled here.
pub(crate) const META_PARAMS: [&str; 3] = ["proactive", "dry_run", "idempotency_key"];

/// Commands with a real dry-run preview (validate + report, no mutation,
/// no approval ask: nothing happens).
pub(crate) const DRY_RUN_COMMANDS: [&str; 14] = [
    "code.write",
    "code.edit",
    "code.delete",
    "code.rename",
    "code.mkdir",
    "code.copy",
    "file.write_base64",
    "system.run",
    "process.kill",
    "screen.capture",
    "clipboard.set",
    "notify.send",
    "service.restart",
    "device.batch_write",
];

fn descriptor() -> &'static Value {
    static DESC: OnceLock<Value> = OnceLock::new();
    DESC.get_or_init(commands_v2)
}

fn type_ok(kind: &str, value: &Value) -> bool {
    match kind {
        "string" => value.is_string(),
        "integer" => value.as_i64().is_some() || value.as_u64().is_some(),
        "number" => value.is_number(),
        "boolean" => value.is_boolean(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        _ => false,
    }
}

/// Validate `params` for `name` against the descriptor: required params
/// present, every param known, every value of the declared type.
/// Returns `invalid_params` (never the offending value) on any mismatch.
pub(crate) fn validate_params(name: &str, params: &Map<String, Value>) -> TResult<()> {
    let spec = descriptor()
        .get(name)
        .and_then(|v| v.as_object())
        .ok_or(ToolError("unknown_command"))?;
    let required = spec.get("required").and_then(|v| v.as_object());
    let optional = spec.get("optional").and_then(|v| v.as_object());
    if let Some(required) = required {
        for key in required.keys() {
            if !params.contains_key(key) {
                return err("invalid_params");
            }
        }
    }
    for (key, value) in params {
        if META_PARAMS.contains(&key.as_str()) {
            let ok = match key.as_str() {
                "proactive" | "dry_run" => value.is_boolean(),
                "idempotency_key" => value
                    .as_str()
                    .is_some_and(|s| !s.is_empty() && s.len() <= 128),
                _ => false,
            };
            if !ok {
                return err("invalid_params");
            }
            continue;
        }
        let declared = required
            .and_then(|m| m.get(key))
            .or_else(|| optional.and_then(|m| m.get(key)));
        let Some(declared) = declared else {
            return err("invalid_params");
        };
        let kind = declared.get("type").and_then(|v| v.as_str()).unwrap_or("");
        if !type_ok(kind, value) {
            return err("invalid_params");
        }
    }
    // dry_run / idempotency_key only where they mean something.
    if params.get("dry_run").and_then(|v| v.as_bool()) == Some(true)
        && !DRY_RUN_COMMANDS.contains(&name)
    {
        return err("invalid_params");
    }
    if params.contains_key("idempotency_key") && !MUTATING.contains(&name) {
        return err("invalid_params");
    }
    Ok(())
}

impl DeviceTools {
    /// Dry-run preview: same validation the real write would hit (paths,
    /// protected config, uniqueness, unit/pid checks) with zero mutation.
    pub(crate) fn dry_run_preview(&self, name: &str, p: &Map<String, Value>) -> TResult<Value> {
        let roots = self.roots_snapshot();
        let rel = |path: &std::path::Path| rel_display(&roots, path);
        let payload = match name {
            "code.write" => {
                let path = self.resolve_write(req_str(p, "path")?)?;
                json!({"path": rel(&path), "bytes": req_str(p, "content")?.len(),
                       "exists": path.exists()})
            }
            "code.edit" => {
                let path = self.resolve_write(req_str(p, "path")?)?;
                let old = req_str(p, "old_string")?;
                if old.is_empty() {
                    return err("invalid_params");
                }
                let text = String::from_utf8(self.read_bytes_cached(&path)?)
                    .map_err(|_| ToolError("not_utf8"))?;
                let count = text.matches(old).count();
                if count == 0 {
                    return err("not_found");
                }
                if count > 1 && !opt_bool(p, "replace_all") {
                    return err("not_unique");
                }
                json!({"path": rel(&path), "replacements": count})
            }
            "code.delete" => {
                let path = self.resolve_write(req_str(p, "path")?)?;
                if !path.is_file() {
                    return err("not_found");
                }
                json!({"path": rel(&path), "bytes": path.metadata().map(|m| m.len()).unwrap_or(0)})
            }
            "code.rename" | "code.copy" => {
                let src = self.resolve(req_str(p, "src")?)?;
                if !src.exists() {
                    return err("not_found");
                }
                let dst = self.resolve_write(req_str(p, "dst")?)?;
                json!({"src": rel(&src), "dst": rel(&dst), "dst_exists": dst.exists()})
            }
            "code.mkdir" => {
                let path = self.resolve(req_str(p, "path")?)?;
                if Self::protected_paths().contains(&path) {
                    return err("protected_config");
                }
                json!({"path": rel(&path), "exists": path.exists()})
            }
            "file.write_base64" => {
                let path = self.resolve_write(req_str(p, "path")?)?;
                let raw = req_str(p, "base64")?;
                json!({"path": rel(&path), "base64_chars": raw.len(),
                       "offset": opt_u64(p, "offset").unwrap_or(0)})
            }
            "system.run" => {
                let command = req_str(p, "command")?;
                if command.len() > 8192 {
                    return err("command_too_large");
                }
                json!({"command_chars": command.len(),
                       "safe_form": self.safe_command(command, p).is_some(),
                       "background": opt_bool(p, "background"),
                       "pty": opt_bool(p, "pty")})
            }
            "process.kill" => {
                let pid = p
                    .get("pid")
                    .and_then(|v| v.as_i64())
                    .ok_or(ToolError("invalid_params"))?;
                if pid <= 1 || pid == std::process::id() as i64 {
                    return err("refused");
                }
                json!({"pid": pid, "signal": opt_str(p, "signal").unwrap_or("TERM"),
                       "exists": std::path::Path::new(&format!("/proc/{pid}")).exists()})
            }
            "screen.capture" => {
                let path = self.resolve_write(opt_str(p, "path").unwrap_or("screenshot.png"))?;
                json!({"path": rel(&path)})
            }
            "clipboard.set" => {
                json!({"bytes": req_str(p, "text")?.len()})
            }
            "notify.send" => {
                let title = req_str(p, "title")?;
                json!({"title_chars": title.chars().count(),
                       "body_chars": opt_str(p, "body").unwrap_or("").chars().count(),
                       "urgency": opt_str(p, "urgency").unwrap_or("normal")})
            }
            "service.restart" => {
                let unit = super::host_cmds::valid_unit(req_str(p, "unit")?)?;
                if unit == "muse-cli-bridge.service" {
                    return err("self_restart_refused");
                }
                json!({"unit": unit})
            }
            "device.batch_write" => {
                let calls = p
                    .get("calls")
                    .and_then(|v| v.as_array())
                    .ok_or(ToolError("invalid_params"))?;
                if calls.len() > 20 {
                    return err("too_many_calls");
                }
                let mut previews = Vec::new();
                for call in calls {
                    let inner = call.get("command").and_then(|v| v.as_str()).unwrap_or("");
                    if !TRUSTED_FILE_TOOLS.contains(&inner) {
                        return err("refused_in_batch");
                    }
                    let params = match call.get("params") {
                        Some(Value::Object(m)) => m.clone(),
                        _ => Map::new(),
                    };
                    validate_params(inner, &params)?;
                    previews.push(json!({"command": inner,
                        "preview": self.dry_run_preview(inner, &params)?}));
                }
                json!({"calls": previews, "count": previews.len()})
            }
            _ => return err("invalid_params"),
        };
        Ok(json!({"dry_run": true, "command": name, "preview": payload}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(value: Value) -> Map<String, Value> {
        match value {
            Value::Object(m) => m,
            _ => Map::new(),
        }
    }

    #[test]
    fn validation_rejects_unknown_wrong_type_and_missing() {
        assert!(validate_params("code.read", &params(json!({"path": "a"}))).is_ok());
        assert!(validate_params("code.read", &params(json!({}))).is_err());
        assert!(validate_params("code.read", &params(json!({"path": 3}))).is_err());
        assert!(validate_params("code.read", &params(json!({"path": "a", "bogus": 1}))).is_err());
        assert!(validate_params("code.read", &params(json!({"path": "a", "limit": 1.5}))).is_err());
        assert!(validate_params("nope", &params(json!({}))).is_err());
        // Meta params only where meaningful.
        assert!(validate_params(
            "code.write",
            &params(json!({"path": "a", "content": "x", "dry_run": true, "idempotency_key": "k1"}))
        )
        .is_ok());
        assert!(
            validate_params("code.read", &params(json!({"path": "a", "dry_run": true}))).is_err()
        );
        assert!(validate_params(
            "code.read",
            &params(json!({"path": "a", "idempotency_key": "k"}))
        )
        .is_err());
        assert!(validate_params(
            "code.write",
            &params(json!({"path": "a", "content": "x", "idempotency_key": ""}))
        )
        .is_err());
    }
}

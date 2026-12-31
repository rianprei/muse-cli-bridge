//! File/code/git/search handlers with caps and atomic writes.

use std::fs;
use std::io::Write;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use super::*;

impl DeviceTools {
    pub(crate) fn read_bytes_cached(&self, path: &Path) -> TResult<Vec<u8>> {
        let md = fs::metadata(path).map_err(|_| ToolError("not_found"))?;
        if !md.is_file() {
            return err("not_a_file");
        }
        if md.len() > MAX_FILE_BYTES {
            return err("file_too_large");
        }
        let mtime = md.mtime();
        if let Some((m, s, data)) = self.cache.lock().unwrap().get(path) {
            if *m == mtime && *s == md.len() {
                self.cache_hits.fetch_add(1, Ordering::SeqCst);
                return Ok(data.clone());
            }
        }
        self.cache_misses.fetch_add(1, Ordering::SeqCst);
        let data = fs::read(path).map_err(|_| ToolError("file_unreadable"))?;
        self.cache
            .lock()
            .unwrap()
            .insert(path.to_path_buf(), (mtime, md.len(), data.clone()));
        Ok(data)
    }

    pub(crate) fn write_bytes_atomic(&self, path: &Path, data: &[u8]) -> TResult<()> {
        if data.len() > MAX_WRITE_BYTES {
            return err("file_too_large");
        }
        let parent = path.parent().ok_or(ToolError("invalid_path"))?;
        fs::create_dir_all(parent).map_err(|_| ToolError("file_unwritable"))?;
        let mut mode = 0o600;
        if let Ok(md) = fs::symlink_metadata(path) {
            if md.file_type().is_symlink() || !md.is_file() || md.nlink() > 1 {
                return err("unsafe_file");
            }
            mode = md.permissions().mode() & 0o777;
        }
        let tmp = parent.join(format!(".muse-{}.tmp", uuid::Uuid::new_v4().simple()));
        let write = (|| -> std::io::Result<()> {
            let mut f = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&tmp)?;
            f.write_all(data)?;
            f.sync_all()?;
            drop(f);
            if let Ok(md) = fs::symlink_metadata(path) {
                if md.file_type().is_symlink() || !md.is_file() || md.nlink() > 1 {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "unsafe",
                    ));
                }
            }
            fs::rename(&tmp, path)?;
            fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
            Ok(())
        })();
        if write.is_err() {
            let _ = fs::remove_file(&tmp);
            return err("file_unwritable");
        }
        self.cache.lock().unwrap().remove(path);
        Ok(())
    }

    pub(crate) fn code_read(&self, p: &Map<String, Value>) -> TResult<Value> {
        let raw = req_str(p, "path")?;
        let path = self.resolve(raw)?;
        let data = self.read_bytes_cached(&path)?;
        let text = String::from_utf8(data).map_err(|_| ToolError("not_utf8"))?;
        let lines: Vec<&str> = text.lines().collect();
        let offset = opt_u64(p, "offset").unwrap_or(1).max(1) as usize;
        let limit = (opt_u64(p, "limit").unwrap_or(MAX_CODE_READ_LINES as u64) as usize)
            .clamp(1, MAX_CODE_READ_LINES);
        let mut out = String::new();
        let mut returned = 0usize;
        for (i, line) in lines.iter().enumerate().skip(offset - 1).take(limit) {
            let entry = format!("{:>6}\t{}\n", i + 1, line);
            if out.len() + entry.len() > MAX_CODE_READ_BYTES {
                break;
            }
            out.push_str(&entry);
            returned += 1;
        }
        let next = offset + returned;
        Ok(
            json!({"path": rel_display(&self.roots_snapshot(), &path), "content": out,
            "total_lines": lines.len(), "offset": offset, "lines_returned": returned,
            "next_offset": if next <= lines.len() { json!(next) } else { Value::Null },
            "truncated": next <= lines.len()}),
        )
    }

    pub(crate) fn code_write(&self, p: &Map<String, Value>) -> TResult<Value> {
        let path = self.resolve_write(req_str(p, "path")?)?;
        let content = req_str(p, "content")?;
        self.write_bytes_atomic(&path, content.as_bytes())?;
        Ok(json!({"path": rel_display(&self.roots_snapshot(), &path), "bytes": content.len()}))
    }

    pub(crate) fn code_edit(&self, p: &Map<String, Value>) -> TResult<Value> {
        let path = self.resolve_write(req_str(p, "path")?)?;
        let old = req_str(p, "old_string")?;
        let new = req_str(p, "new_string")?;
        if old.is_empty() {
            return err("invalid_params");
        }
        let text =
            String::from_utf8(self.read_bytes_cached(&path)?).map_err(|_| ToolError("not_utf8"))?;
        let count = text.matches(old).count();
        if count == 0 {
            return err("not_found");
        }
        if count > 1 && !opt_bool(p, "replace_all") {
            return err("not_unique");
        }
        let updated = if opt_bool(p, "replace_all") {
            text.replace(old, new)
        } else {
            text.replacen(old, new, 1)
        };
        self.write_bytes_atomic(&path, updated.as_bytes())?;
        Ok(
            json!({"path": rel_display(&self.roots_snapshot(), &path), "replacements": if opt_bool(p, "replace_all") { count } else { 1 }}),
        )
    }

    pub(crate) fn code_delete(&self, p: &Map<String, Value>) -> TResult<Value> {
        let path = self.resolve_write(req_str(p, "path")?)?;
        fs::remove_file(&path).map_err(|_| ToolError("not_found"))?;
        self.cache.lock().unwrap().remove(&path);
        Ok(json!({"path": rel_display(&self.roots_snapshot(), &path), "deleted": true}))
    }

    pub(crate) fn code_rename(&self, p: &Map<String, Value>) -> TResult<Value> {
        let src = self.resolve_write(req_str(p, "src")?)?;
        let dst = self.resolve_write(req_str(p, "dst")?)?;
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent).map_err(|_| ToolError("file_unwritable"))?;
        }
        fs::rename(&src, &dst).map_err(|_| ToolError("file_unwritable"))?;
        Ok(
            json!({"src": rel_display(&self.roots_snapshot(), &src), "dst": rel_display(&self.roots_snapshot(), &dst)}),
        )
    }

    pub(crate) fn code_copy(&self, p: &Map<String, Value>) -> TResult<Value> {
        let src = self.resolve(req_str(p, "src")?)?;
        let dst = self.resolve_write(req_str(p, "dst")?)?;
        let data = self.read_bytes_cached(&src)?;
        self.write_bytes_atomic(&dst, &data)?;
        Ok(
            json!({"src": rel_display(&self.roots_snapshot(), &src), "dst": rel_display(&self.roots_snapshot(), &dst), "bytes": data.len()}),
        )
    }

    pub(crate) fn code_mkdir(&self, p: &Map<String, Value>) -> TResult<Value> {
        let path = self.resolve(req_str(p, "path")?)?;
        if Self::protected_paths().contains(&path) {
            return err("protected_config");
        }
        fs::create_dir_all(&path).map_err(|_| ToolError("file_unwritable"))?;
        Ok(json!({"path": rel_display(&self.roots_snapshot(), &path), "created": true}))
    }

    fn walk_files(&self, base: &Path, cap: usize) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for entry in walkdir::WalkDir::new(base)
            .follow_links(false)
            .max_depth(24)
        {
            if out.len() >= cap {
                break;
            }
            if let Ok(e) = entry {
                let name = e.file_name().to_string_lossy();
                if e.file_type().is_dir()
                    && [".git", "node_modules", ".venv", "__pycache__", "target"]
                        .contains(&name.as_ref())
                {
                    continue;
                }
                if e.file_type().is_file() {
                    out.push(e.path().to_path_buf());
                }
            }
        }
        out
    }

    pub(crate) fn code_list(&self, p: &Map<String, Value>) -> TResult<Value> {
        let base = match opt_str(p, "path") {
            Some(r) => self.resolve(r)?,
            None => self.primary_root(),
        };
        let limit = (opt_u64(p, "limit").unwrap_or(200) as usize).clamp(1, 2000);
        let pattern = opt_str(p, "pattern").map(|s| s.to_string());
        let grep = opt_str(p, "grep").map(|s| s.to_string());
        let icase = opt_bool(p, "ignore_case");
        let re = match &grep {
            Some(g) => Some(
                regex::RegexBuilder::new(g)
                    .case_insensitive(icase)
                    .size_limit(1 << 20)
                    .build()
                    .map_err(|_| ToolError("invalid_regex"))?,
            ),
            None => None,
        };
        let mut matches = Vec::new();
        for file in self.walk_files(&base, 5000) {
            if matches.len() >= limit {
                break;
            }
            let rel = rel_display(&self.roots_snapshot(), &file);
            if let Some(pat) = &pattern {
                let ok = glob::Pattern::new(pat)
                    .map(|g| g.matches(&rel))
                    .unwrap_or(false)
                    || glob::Pattern::new(&format!("**/{pat}"))
                        .map(|g| g.matches(&rel))
                        .unwrap_or(false);
                if !ok {
                    continue;
                }
            }
            if let Some(re) = &re {
                let Ok(text) = fs::read_to_string(&file) else {
                    continue;
                };
                if !text
                    .lines()
                    .any(|l| re.is_match(&l.chars().take(2000).collect::<String>()))
                {
                    continue;
                }
            }
            matches.push(rel);
        }
        Ok(json!({"count": matches.len(), "matches": matches, "truncated": matches.len() >= limit}))
    }

    pub(crate) fn code_search(&self, p: &Map<String, Value>, structured: bool) -> TResult<Value> {
        let query = req_str(p, "query")?;
        let base = match opt_str(p, "path") {
            Some(r) => self.resolve(r)?,
            None => self.primary_root(),
        };
        let cap = if structured { 500 } else { 200 };
        let limit = (opt_u64(p, "limit").unwrap_or(cap as u64) as usize).clamp(1, cap);
        let re = regex::RegexBuilder::new(query)
            .case_insensitive(opt_bool(p, "ignore_case"))
            .size_limit(1 << 20)
            .build()
            .map_err(|_| ToolError("invalid_regex"))?;
        let mut matches = Vec::new();
        'outer: for file in self.walk_files(&base, 5000) {
            let Ok(data) = fs::read(&file) else { continue };
            if data.len() > MAX_FILE_BYTES as usize {
                continue;
            }
            let Ok(text) = String::from_utf8(data) else {
                continue;
            };
            for (i, line) in text.lines().enumerate() {
                let clipped: String = line.chars().take(2000).collect();
                if re.is_match(&clipped) {
                    if structured {
                        matches.push(
                            json!({"path": rel_display(&self.roots_snapshot(), &file), "line": i + 1,
                            "text": clipped.chars().take(500).collect::<String>()}),
                        );
                    } else {
                        matches.push(json!(format!(
                            "{}:{}:{}",
                            rel_display(&self.roots_snapshot(), &file),
                            i + 1,
                            clipped.chars().take(500).collect::<String>()
                        )));
                    }
                    if matches.len() >= limit {
                        break 'outer;
                    }
                }
            }
        }
        Ok(json!({"count": matches.len(), "matches": matches, "truncated": matches.len() >= limit}))
    }

    pub(crate) fn file_info(&self, p: &Map<String, Value>) -> TResult<Value> {
        let path = self.resolve(req_str(p, "path")?)?;
        let md = fs::symlink_metadata(&path).map_err(|_| ToolError("not_found"))?;
        Ok(
            json!({"path": rel_display(&self.roots_snapshot(), &path), "exists": true,
            "is_file": md.is_file(), "is_dir": md.is_dir(),
            "is_symlink": md.file_type().is_symlink(), "size": md.len(),
            "mode": format!("{:o}", md.permissions().mode() & 0o7777), "mtime": md.mtime()}),
        )
    }

    pub(crate) fn file_read_base64(&self, p: &Map<String, Value>) -> TResult<Value> {
        let path = self.resolve(req_str(p, "path")?)?;
        let data = self.read_bytes_cached(&path)?;
        let offset = opt_u64(p, "offset").unwrap_or(0) as usize;
        let length = (opt_u64(p, "length").unwrap_or(262_144) as usize).clamp(1, 262_144);
        if offset > data.len() {
            return err("invalid_params");
        }
        let chunk = &data[offset..(offset + length).min(data.len())];
        Ok(
            json!({"path": rel_display(&self.roots_snapshot(), &path), "base64": B64.encode(chunk),
            "offset": offset, "bytes": chunk.len(), "total": data.len(),
            "sha256": format!("{:x}", Sha256::digest(chunk))}),
        )
    }

    pub(crate) fn file_write_base64(&self, p: &Map<String, Value>) -> TResult<Value> {
        let path = self.resolve_write(req_str(p, "path")?)?;
        let chunk = B64
            .decode(req_str(p, "base64")?)
            .map_err(|_| ToolError("invalid_base64"))?;
        let offset = opt_u64(p, "offset").unwrap_or(0) as usize;
        let mut data = if offset == 0 {
            Vec::new()
        } else {
            let cur = fs::read(&path).map_err(|_| ToolError("not_found"))?;
            if cur.len() != offset {
                return err("offset_mismatch");
            }
            cur
        };
        data.extend_from_slice(&chunk);
        self.write_bytes_atomic(&path, &data)?;
        Ok(
            json!({"path": rel_display(&self.roots_snapshot(), &path), "size": data.len(),
            "sha256": format!("{:x}", Sha256::digest(&chunk))}),
        )
    }

    pub(crate) fn file_sha256(&self, p: &Map<String, Value>) -> TResult<Value> {
        let path = self.resolve(req_str(p, "path")?)?;
        let data = self.read_bytes_cached(&path)?;
        Ok(
            json!({"path": rel_display(&self.roots_snapshot(), &path), "size": data.len(),
            "sha256": format!("{:x}", Sha256::digest(&data))}),
        )
    }

    pub(crate) async fn run_argv(
        &self,
        argv: &[&str],
        cwd: &Path,
        timeout: Duration,
    ) -> TResult<Value> {
        // Resolve bare program names through `which` (PATH + /system/bin on
        // Android) so system tools work when PATH is Termux-only.
        let program = if argv[0].contains('/') {
            argv[0].to_string()
        } else {
            super::system::which(argv[0]).unwrap_or_else(|| argv[0].to_string())
        };
        let out = tokio::time::timeout(
            timeout,
            tokio::process::Command::new(program)
                .args(&argv[1..])
                .current_dir(cwd)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output(),
        )
        .await
        .map_err(|_| ToolError("timeout"))?
        .map_err(|_| ToolError("spawn_failed"))?;
        Ok(
            json!({"exit_code": out.status.code(), "ok": out.status.success(),
            "stdout": compress_output(&out.stdout, "stdout").0,
            "stderr": compress_output(&out.stderr, "stderr").0,
            "truncated": out.stdout.len() > MAX_OUTPUT_BYTES || out.stderr.len() > MAX_OUTPUT_BYTES}),
        )
    }

    fn git_cwd(&self, p: &Map<String, Value>) -> TResult<PathBuf> {
        match opt_str(p, "path") {
            Some(r) => self.resolve(r),
            None => Ok(self.primary_root()),
        }
    }

    pub(crate) async fn git_cmd(&self, p: &Map<String, Value>, args: &[&str]) -> TResult<Value> {
        let cwd = self.git_cwd(p)?;
        let mut argv = vec!["git", "-c", "core.fsmonitor=false", "-c", "core.pager=cat"];
        argv.extend_from_slice(args);
        self.run_argv(&argv, &cwd, Duration::from_secs(30)).await
    }

    pub(crate) async fn git_log(&self, p: &Map<String, Value>) -> TResult<Value> {
        let limit = (opt_u64(p, "limit").unwrap_or(20))
            .clamp(1, 100)
            .to_string();
        self.git_cmd(p, &["log", "--oneline", "-n", &limit]).await
    }

    pub(crate) async fn git_branch(&self, p: &Map<String, Value>) -> TResult<Value> {
        let branch = self.git_cmd(p, &["branch", "--show-current"]).await?;
        let head = self.git_cmd(p, &["rev-parse", "--short", "HEAD"]).await?;
        Ok(
            json!({"branch": branch["stdout"].as_str().unwrap_or("").trim(),
                  "head": head["stdout"].as_str().unwrap_or("").trim()}),
        )
    }
}

pub(crate) fn compress_output(raw: &[u8], label: &str) -> (String, Value) {
    if raw.len() <= MAX_OUTPUT_BYTES {
        return (
            String::from_utf8_lossy(raw).into_owned(),
            json!({"truncated": false, "bytes": raw.len()}),
        );
    }
    let spill_dir = std::env::temp_dir().join("muse-bridge-output");
    let mut spill = String::new();
    if fs::create_dir_all(&spill_dir).is_ok() {
        let path = spill_dir.join(format!("{label}-{}.log", uuid::Uuid::new_v4().simple()));
        if let Ok(mut f) = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
        {
            if f.write_all(raw).is_ok() {
                spill = path.display().to_string();
            }
        }
    }
    let head = String::from_utf8_lossy(&raw[..OUTPUT_HEAD_BYTES]);
    let tail = String::from_utf8_lossy(&raw[raw.len() - OUTPUT_TAIL_BYTES..]);
    let marker = format!(
        "\n...[bridge: {} bytes total, middle omitted; full output: {}]...\n",
        raw.len(),
        if spill.is_empty() {
            "unavailable"
        } else {
            &spill
        }
    );
    (
        format!("{head}{marker}{tail}"),
        json!({"truncated": true, "bytes": raw.len(), "spill_path": spill}),
    )
}

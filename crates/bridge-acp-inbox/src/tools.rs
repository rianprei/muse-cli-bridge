//! Cwd-confined file tools for ACP sessions, gated by permission mode.
//!
//! Confinement rules: every path is resolved against the session cwd,
//! canonicalized (symlinks included), and must stay inside the canonical
//! cwd. `..`, absolute paths outside cwd, and symlink escapes are denied.
//! Writes to not-yet-existing files canonicalize the parent instead.

use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Component, Path, PathBuf};

pub const MAX_READ_BYTES: usize = 512 * 1024;
pub const MAX_WRITE_BYTES: usize = 512 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PermissionMode {
    /// Reads allowed, writes/exec denied.
    ReadOnly,
    /// Writes/exec need an explicit permission decision (ACP
    /// `session/request_permission` in the stdio server).
    Ask,
    /// Everything allowed inside cwd (still confined).
    Auto,
}

impl PermissionMode {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "read-only" | "readonly" | "plan" => Some(Self::ReadOnly),
            "ask" | "default" => Some(Self::Ask),
            "auto" | "allow-all" | "bypass" => Some(Self::Auto),
            _ => None,
        }
    }
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::ReadOnly => "read-only",
            Self::Ask => "ask",
            Self::Auto => "auto",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolKind {
    Read,
    Write,
    Execute,
}

pub fn kind_str(k: ToolKind) -> &'static str {
    match k {
        ToolKind::Read => "read",
        ToolKind::Write => "edit",
        ToolKind::Execute => "execute",
    }
}

/// Decision callback for `Ask` mode. The ACP server implements this by
/// sending `session/request_permission` to the editor; tests use closures.
pub trait PermissionGate {
    /// Return true to allow. `title` is human-readable, secret-free.
    fn ask(&mut self, kind: ToolKind, title: &str) -> bool;
}

impl<F: FnMut(ToolKind, &str) -> bool> PermissionGate for F {
    fn ask(&mut self, kind: ToolKind, title: &str) -> bool {
        self(kind, title)
    }
}

#[derive(Debug)]
pub enum ToolError {
    Denied(String),
    OutsideCwd(String),
    Io(std::io::Error),
    TooLarge(String),
}

impl std::fmt::Display for ToolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Denied(m) => write!(f, "permission denied: {m}"),
            Self::OutsideCwd(p) => write!(f, "path outside session cwd: {p}"),
            Self::Io(e) => write!(f, "io: {e}"),
            Self::TooLarge(m) => write!(f, "too large: {m}"),
        }
    }
}
impl std::error::Error for ToolError {}
impl From<std::io::Error> for ToolError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}
pub type Result<T> = std::result::Result<T, ToolError>;

pub struct ConfinedTools {
    cwd: PathBuf, // canonical
    pub mode: PermissionMode,
}

impl ConfinedTools {
    pub fn new(cwd: &Path, mode: PermissionMode) -> Result<Self> {
        let cwd = cwd.canonicalize()?;
        if !cwd.is_dir() {
            return Err(ToolError::Denied(format!(
                "cwd is not a directory: {}",
                cwd.display()
            )));
        }
        Ok(Self { cwd, mode })
    }

    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    /// Resolve `rel` inside cwd or fail. Handles non-existing leaf via
    /// canonical parent + lexical check on the remaining components.
    pub fn resolve(&self, rel: &str) -> Result<PathBuf> {
        let p = Path::new(rel);
        let joined = if p.is_absolute() {
            p.to_path_buf()
        } else {
            self.cwd.join(p)
        };
        // Lexical normalization first (rejects obvious .. escapes even for
        // paths that do not exist yet).
        let mut norm = PathBuf::new();
        for c in joined.components() {
            match c {
                Component::ParentDir => {
                    norm.pop();
                }
                Component::CurDir => {}
                other => norm.push(other.as_os_str()),
            }
        }
        if !norm.starts_with(&self.cwd) {
            return Err(ToolError::OutsideCwd(rel.to_string()));
        }
        // Symlink check: canonicalize the deepest existing ancestor and
        // require it inside cwd, then re-append the non-existing tail.
        let mut ancestor = norm.as_path();
        let mut tail: Vec<std::ffi::OsString> = Vec::new();
        loop {
            match ancestor.canonicalize() {
                Ok(canon) => {
                    if !canon.starts_with(&self.cwd) {
                        return Err(ToolError::OutsideCwd(rel.to_string()));
                    }
                    let mut out = canon;
                    for part in tail.iter().rev() {
                        out.push(part);
                    }
                    return Ok(out);
                }
                Err(_) => match ancestor.file_name() {
                    Some(name) => {
                        tail.push(name.to_os_string());
                        ancestor = ancestor.parent().unwrap_or(&self.cwd);
                    }
                    None => return Err(ToolError::OutsideCwd(rel.to_string())),
                },
            }
        }
    }

    fn gate(&self, kind: ToolKind, title: &str, gate: &mut dyn PermissionGate) -> Result<()> {
        match (self.mode, kind) {
            (_, ToolKind::Read) => Ok(()),
            (PermissionMode::Auto, _) => Ok(()),
            (PermissionMode::ReadOnly, _) => {
                Err(ToolError::Denied(format!("read-only mode: {title}")))
            }
            (PermissionMode::Ask, _) => {
                if gate.ask(kind, title) {
                    Ok(())
                } else {
                    Err(ToolError::Denied(format!("user rejected: {title}")))
                }
            }
        }
    }

    pub fn read_file(&self, rel: &str) -> Result<String> {
        let path = self.resolve(rel)?;
        let meta = fs::metadata(&path)?;
        if meta.len() as usize > MAX_READ_BYTES {
            return Err(ToolError::TooLarge(format!(
                "{rel}: {} bytes > {MAX_READ_BYTES}",
                meta.len()
            )));
        }
        Ok(fs::read_to_string(&path)?)
    }

    pub fn list_dir(&self, rel: &str) -> Result<Vec<String>> {
        let path = self.resolve(if rel.is_empty() { "." } else { rel })?;
        let mut out = Vec::new();
        for entry in fs::read_dir(&path)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let suffix = if entry.path().is_dir() { "/" } else { "" };
            out.push(format!("{name}{suffix}"));
        }
        out.sort();
        Ok(out)
    }

    pub fn write_file(
        &self,
        rel: &str,
        content: &str,
        gate: &mut dyn PermissionGate,
    ) -> Result<()> {
        if content.len() > MAX_WRITE_BYTES {
            return Err(ToolError::TooLarge(format!(
                "{rel}: {} bytes > {MAX_WRITE_BYTES}",
                content.len()
            )));
        }
        self.gate(ToolKind::Write, &format!("write {rel}"), gate)?;
        let path = self.resolve(rel)?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
            // Re-resolve after mkdir so a raced symlink cannot escape.
            let checked = self.resolve(rel)?;
            fs::write(&checked, content)?;
            return Ok(());
        }
        fs::write(&path, content)?;
        Ok(())
    }

    /// Gate check for execute-style tools the host bridge provides
    /// (shell etc.). This crate never spawns processes itself.
    pub fn check_execute(&self, title: &str, gate: &mut dyn PermissionGate) -> Result<()> {
        self.gate(ToolKind::Execute, title, gate)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("bridge-tools-test-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("sub/hello.txt"), "ola").unwrap();
        dir
    }

    #[test]
    fn confinement_blocks_escape_and_symlink() {
        let dir = fixture("confine");
        let tools = ConfinedTools::new(&dir, PermissionMode::Auto).unwrap();
        assert_eq!(tools.read_file("sub/hello.txt").unwrap(), "ola");
        assert!(matches!(
            tools.read_file("../etc/passwd"),
            Err(ToolError::OutsideCwd(_))
        ));
        assert!(matches!(
            tools.read_file("/etc/passwd"),
            Err(ToolError::OutsideCwd(_))
        ));
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("/etc", dir.join("escape")).unwrap();
            assert!(matches!(
                tools.read_file("escape/passwd"),
                Err(ToolError::OutsideCwd(_))
            ));
        }
    }

    #[test]
    fn permission_modes_gate_writes() {
        let dir = fixture("modes");
        let mut yes = |_: ToolKind, _: &str| true;
        let mut no = |_: ToolKind, _: &str| false;

        let ro = ConfinedTools::new(&dir, PermissionMode::ReadOnly).unwrap();
        assert!(ro.write_file("a.txt", "x", &mut yes).is_err());

        let ask = ConfinedTools::new(&dir, PermissionMode::Ask).unwrap();
        assert!(ask.write_file("a.txt", "x", &mut no).is_err());
        assert!(!dir.join("a.txt").exists());
        ask.write_file("a.txt", "x", &mut yes).unwrap();
        assert_eq!(fs::read_to_string(dir.join("a.txt")).unwrap(), "x");

        let auto = ConfinedTools::new(&dir, PermissionMode::Auto).unwrap();
        auto.write_file("deep/nested/b.txt", "y", &mut no).unwrap();
        assert_eq!(auto.list_dir("deep/nested").unwrap(), vec!["b.txt"]);
    }
}

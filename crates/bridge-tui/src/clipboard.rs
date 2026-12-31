//! Clipboard: OSC 52 first, then wl-copy/xclip/xsel (termux-clipboard-set
//! on Android/Termux), then a private 0600 fallback file
//! (`muse-tui/src/clipboard.ts`). The copied text is never logged;
//! failures collapse to a fixed `via` label.

use base64::Engine;
use std::io::Write;
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopyResult {
    pub ok: bool,
    pub via: String,
}

/// OSC 52 clipboard set: `c` = system clipboard, base64 = UTF-8 payload.
pub fn osc52_payload(text: &str) -> String {
    format!(
        "\x1b]52;c;{}\x07",
        base64::engine::general_purpose::STANDARD.encode(text.as_bytes())
    )
}

pub fn clipboard_dir(home: Option<&std::path::Path>) -> PathBuf {
    let home = home.map(|p| p.to_path_buf()).unwrap_or_else(|| {
        std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
    });
    home.join(".config").join("muse-cli")
}

pub fn clipboard_file_path(home: Option<&std::path::Path>) -> PathBuf {
    clipboard_dir(home).join("clipboard.txt")
}

/// Test seam: production uses the defaults; tests inject a fake TTY,
/// writer, command lookup, spawner and home so nothing escapes.
pub type SpawnFn = Box<dyn FnMut(&[&str], &str) -> bool + Send>;

pub struct CopyDeps {
    pub is_tty: bool,
    pub write: Box<dyn FnMut(&str) + Send>,
    pub which: Box<dyn Fn(&str) -> bool + Send>,
    pub spawn: SpawnFn,
    pub home: Option<PathBuf>,
}

impl Default for CopyDeps {
    fn default() -> Self {
        use std::io::IsTerminal;
        CopyDeps {
            is_tty: std::io::stdout().is_terminal(),
            write: Box::new(|chunk| {
                let mut out = std::io::stdout().lock();
                let _ = out.write_all(chunk.as_bytes());
                let _ = out.flush();
            }),
            which: Box::new(which),
            spawn: Box::new(run_tool),
            home: None,
        }
    }
}

fn which(cmd: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|dir| dir.join(cmd).is_file())
}

// List-form argv only: no shell, no interpolation, text travels on stdin.
fn run_tool(argv: &[&str], text: &str) -> bool {
    let Ok(mut child) = std::process::Command::new(argv[0])
        .args(&argv[1..])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    else {
        return false;
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(text.as_bytes());
    }
    child.wait().map(|s| s.success()).unwrap_or(false)
}

const TOOLS: [(&str, &[&str]); 4] = [
    // Android/Termux: Termux:API clipboard; no-arg form reads text on stdin.
    ("termux-clipboard-set", &["termux-clipboard-set"]),
    ("wl-copy", &["wl-copy"]),
    ("xclip", &["xclip", "-selection", "clipboard"]),
    ("xsel", &["xsel", "--clipboard", "--input"]),
];

/// Write the fallback file with 0600 (dir 0700), even if it already exists
/// with a wider mode.
pub fn write_clipboard_file(
    home: Option<&std::path::Path>,
    text: &str,
) -> std::io::Result<PathBuf> {
    let dir = clipboard_dir(home);
    std::fs::create_dir_all(&dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    let file = dir.join("clipboard.txt");
    std::fs::write(&file, text)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(file)
}

pub fn copy_text_with(text: &str, deps: &mut CopyDeps) -> CopyResult {
    // Always send the escape - some hosts misreport isTTY - but only claim
    // success when a terminal is really attached to receive it.
    (deps.write)(&osc52_payload(text));
    if deps.is_tty {
        return CopyResult {
            ok: true,
            via: "osc52".to_string(),
        };
    }
    for (name, argv) in TOOLS {
        if (deps.which)(name) && (deps.spawn)(argv, text) {
            return CopyResult {
                ok: true,
                via: name.to_string(),
            };
        }
    }
    match write_clipboard_file(deps.home.as_deref(), text) {
        Ok(_) => CopyResult {
            ok: true,
            via: "file".to_string(),
        },
        Err(_) => CopyResult {
            ok: false,
            via: "none".to_string(),
        },
    }
}

pub fn copy_text(text: &str) -> CopyResult {
    copy_text_with(text, &mut CopyDeps::default())
}

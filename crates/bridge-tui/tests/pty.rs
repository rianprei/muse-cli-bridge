//! Real-PTY proof: the demo binary in an actual pseudo-terminal
//! (portable-pty), driven with raw key/mouse bytes and asserted on the
//! rendered output stream. This is the layer TestBackend cannot prove:
//! raw mode, alternate screen, mouse capture, kitty keyboard flags
//! (Ctrl+Shift+G as a distinct chord) and clean terminal restore.

use portable_pty::{native_pty_system, CommandBuilder, PtySize};
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Minimal VT screen emulator: ratatui emits diffs (cursor moves +
/// changed cells only), so assertions need the composed grid, not the
/// raw stream. Handles CSI cursor/erase, CR/LF/BS and wide chars.
fn vt_screen(bytes: &[u8], cols: usize, rows: usize) -> String {
    let text = String::from_utf8_lossy(bytes);
    let mut grid = vec![vec![' '; cols]; rows];
    let (mut x, mut y) = (0usize, 0usize);
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\u{1b}' => match chars.peek() {
                Some('[') => {
                    chars.next();
                    let mut params = String::new();
                    let mut final_byte = ' ';
                    for c in chars.by_ref() {
                        if ('\u{40}'..='\u{7e}').contains(&c) {
                            final_byte = c;
                            break;
                        }
                        params.push(c);
                    }
                    let nums: Vec<usize> = params
                        .trim_start_matches(['?', '>', '<'])
                        .split(';')
                        .map(|s| s.parse().unwrap_or(0))
                        .collect();
                    let n = |i: usize, default: usize| {
                        nums.get(i).copied().filter(|v| *v > 0).unwrap_or(default)
                    };
                    match final_byte {
                        'H' | 'f' => {
                            y = n(0, 1).saturating_sub(1).min(rows - 1);
                            x = n(1, 1).saturating_sub(1).min(cols - 1);
                        }
                        'A' => y = y.saturating_sub(n(0, 1)),
                        'B' => y = (y + n(0, 1)).min(rows - 1),
                        'C' => x = (x + n(0, 1)).min(cols - 1),
                        'D' => x = x.saturating_sub(n(0, 1)),
                        'G' => x = n(0, 1).saturating_sub(1).min(cols - 1),
                        'd' => y = n(0, 1).saturating_sub(1).min(rows - 1),
                        'J' => {
                            if nums.first() == Some(&2) {
                                grid = vec![vec![' '; cols]; rows];
                            }
                        }
                        'K' => {
                            for cell in grid[y].iter_mut().skip(x) {
                                *cell = ' ';
                            }
                        }
                        _ => {}
                    }
                }
                Some(']') => {
                    chars.next();
                    for c in chars.by_ref() {
                        if c == '\u{7}' {
                            break;
                        }
                    }
                }
                _ => {
                    chars.next();
                }
            },
            '\r' => x = 0,
            '\n' => y = (y + 1).min(rows - 1),
            '\u{8}' => x = x.saturating_sub(1),
            c if c < ' ' => {}
            c => {
                let w = if ('\u{ff00}'..='\u{ff60}').contains(&c) {
                    2
                } else {
                    1
                };
                if x < cols && y < rows {
                    grid[y][x] = c;
                    if w == 2 && x + 1 < cols {
                        grid[y][x + 1] = ' ';
                    }
                }
                x = (x + w).min(cols - 1);
            }
        }
    }
    grid.iter()
        .map(|row| row.iter().collect::<String>().trim_end().to_string())
        .collect::<Vec<_>>()
        .join("\n")
}

struct PtyApp {
    raw: Arc<Mutex<Vec<u8>>>,
    writer: Box<dyn Write + Send>,
    child: Box<dyn portable_pty::Child + Send + Sync>,
}

impl PtyApp {
    fn spawn() -> Self {
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: 40,
                cols: 160,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("openpty");
        let mut cmd = CommandBuilder::new(env!("CARGO_BIN_EXE_bridge-tui-demo"));
        cmd.env("TERM", "xterm-256color");
        let child = pair.slave.spawn_command(cmd).expect("spawn demo");
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader().expect("pty reader");
        let writer = pair.master.take_writer().expect("pty writer");
        let raw = Arc::new(Mutex::new(Vec::<u8>::new()));
        let sink = raw.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 8192];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => sink.lock().unwrap().extend_from_slice(&buf[..n]),
                }
            }
        });
        PtyApp { raw, writer, child }
    }

    fn screen(&self) -> String {
        vt_screen(&self.raw.lock().unwrap(), 160, 40)
    }

    fn wait_for(&self, needle: &str) {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if self.screen().contains(needle) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {needle:?}; screen tail:\n{}",
                self.screen()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn send(&mut self, bytes: &[u8]) {
        self.writer.write_all(bytes).expect("pty write");
        self.writer.flush().expect("pty flush");
        std::thread::sleep(Duration::from_millis(150));
    }
}

#[test]
fn demo_tui_in_real_pty() {
    let mut app = PtyApp::spawn();
    // Boot: chat list, transcript, composer, approval panel, status.
    app.wait_for("Plano da semana");
    app.wait_for("Message your Muse");
    app.wait_for("Aprovações");
    app.wait_for("ls -la");
    app.wait_for("on-request");
    // Terminal modes really enabled: alternate screen, mouse capture
    // (1000/1002/1006), bracketed paste (2004), kitty flags (>1u).
    let raw = String::from_utf8_lossy(&app.raw.lock().unwrap()).into_owned();
    for seq in ["[?1049h", "[?1000h", "[?1006h", "[?2004h", "[>1u"] {
        assert!(raw.contains(seq), "missing terminal sequence {seq}");
    }
    // Ctrl+G approves the pending demo device request.
    app.send(&[0x07]);
    app.wait_for("Device request approved");
    // Ctrl+K palette over the 53 methods, filtered by typing.
    app.send(&[0x0b]);
    app.wait_for("connect");
    app.send(b"ping");
    app.wait_for("ping");
    app.send(&[0x1b]); // Esc clears filter
    app.send(&[0x1b]); // Esc closes palette
                       // Composer: type and send; demo bridge streams a markdown reply.
    app.send("oi pty".as_bytes());
    app.wait_for("oi pty");
    app.send(b"\r");
    app.wait_for("Recebi:");
    // Mouse: SGR wheel over the transcript + click into the composer.
    app.send(b"\x1b[<64;60;10M");
    app.send(b"\x1b[<0;60;37M\x1b[<0;60;37m");
    app.send(b"x");
    app.wait_for("│ x");
    app.send(&[0x03]); // Ctrl+C clears the composer
                       // Ctrl+Shift+G as a kitty CSI-u chord: deny-next with an empty
                       // queue reports the fixed copy (unreachable without the flags).
    app.send(b"\x1b[103;6u");
    app.wait_for("No pending device approval.");
    // Ctrl+Q quits and restores the terminal.
    app.send(&[0x11]);
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = app.child.try_wait().expect("try_wait") {
            break status;
        }
        assert!(Instant::now() < deadline, "demo TUI did not exit on Ctrl+Q");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(status.success(), "exit status {status:?}");
    std::thread::sleep(Duration::from_millis(200));
    let raw = String::from_utf8_lossy(&app.raw.lock().unwrap()).into_owned();
    for seq in ["[?1049l", "[?1006l", "[<1u"] {
        assert!(raw.contains(seq), "missing restore sequence {seq}");
    }
}

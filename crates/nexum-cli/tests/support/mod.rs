//! Shared PTY harness for the `tui.rs` and `e2e.rs` test binaries (extracted
//! from the old `tui.rs`, C23 fix): the `nexum` binary runs in a
//! pseudo-terminal created directly by portable-pty. The PTY pair is kept
//! alive by `Screen` — dropping it would close the master and destroy the
//! child's console under ConPTY (historical pitfall of the old testty
//! harness: empty frames then timeout).

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use portable_pty::{Child, CommandBuilder, NativePtySystem, PtyPair, PtySize, PtySystem};

/// Maximum delay for a text to appear on screen.
pub const SCREEN_TIMEOUT: Duration = Duration::from_secs(30);

/// Safety net (C23): a live PTY produces its first render well before this
/// delay. If a `wait_for` starts while no byte has been received and
/// nothing arrives within this delay, the console is considered dead and
/// the test fails immediately (with a dump of the raw buffer) instead of
/// burning the full delay — a "dead console" diagnostic must never pass
/// silently. Margin raised (C23 revisited) to absorb CI slowness without
/// weakening the diagnostic, which stays immediate.
const NO_OUTPUT_TIMEOUT: Duration = Duration::from_secs(10);

/// Name of the SQLite session file passed to the binary via `--store`.
pub const STORE_FILE: &str = "session.db";

/// Dedicated temporary directory for a test (`nexum-<suite>-...` prefix),
/// purged before use.
pub fn tmp(suite: &str, name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("nexum-{suite}-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// The TUI currently running in a pseudo-terminal.
pub struct Screen {
    output: Arc<Mutex<Vec<u8>>>,
    writer: Box<dyn Write + Send>,
    child: Box<dyn Child + Send + Sync>,
    /// Diagnostic label (session directory name).
    tag: String,
    /// The PTY pair must outlive the process: it carries the console.
    _pty: PtyPair,
}

/// Starts the TUI on a mock script, in a dedicated temporary directory;
/// `allow` auto-accepts permissions.
pub fn spawn(suite: &str, name: &str, script: &str, allow: bool) -> (Screen, PathBuf) {
    let dir = tmp(suite, name);
    std::fs::write(dir.join("script.json"), script).unwrap();
    let mut args = vec![
        String::from("--mock"),
        dir.join("script.json").display().to_string(),
    ];
    if allow {
        args.push(String::from("--allow"));
    }
    spawn_in(&dir, args)
}

/// Starts the TUI in `dir` with free arguments (real mode, no mock).
pub fn spawn_in(dir: &Path, args: Vec<String>) -> (Screen, PathBuf) {
    let pty = NativePtySystem::default()
        .openpty(PtySize {
            rows: 30,
            cols: 100,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
    let mut cmd = CommandBuilder::new(env!("CARGO_BIN_EXE_nexum"));
    for arg in &args {
        cmd.arg(arg);
    }
    cmd.arg("--cwd");
    cmd.arg(dir);
    cmd.arg("--store");
    cmd.arg(dir.join(STORE_FILE));
    cmd.cwd(dir);
    let child = pty.slave.spawn_command(cmd).unwrap();
    let writer = pty.master.take_writer().unwrap();
    let mut reader = pty.master.try_clone_reader().unwrap();
    let output = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&output);
    std::thread::spawn(move || {
        let mut chunk = [0u8; 4096];
        loop {
            match reader.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => sink.lock().unwrap().extend_from_slice(&chunk[..n]),
            }
        }
    });
    let tag = dir
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    (
        Screen {
            output,
            writer,
            child,
            tag,
            _pty: pty,
        },
        dir.to_path_buf(),
    )
}

/// Flattened view of the terminal output: VT sequences are stripped and
/// cursor movements to the right become spaces again (the Windows
/// pseudo-terminal compresses whitespace this way). A text is present in
/// it as soon as it has been displayed, even if erased afterwards.
fn plain(output: &[u8]) -> String {
    let mut out = String::new();
    let mut i = 0;
    while i < output.len() {
        if output[i] != 0x1b {
            let start = i;
            while i < output.len() && output[i] != 0x1b {
                i += 1;
            }
            out.push_str(&String::from_utf8_lossy(&output[start..i]));
        } else if output.get(i + 1) == Some(&b']') {
            // Window title: ignored until BEL or ESC \.
            i += 2;
            while i < output.len() && output[i] != 0x07 {
                if output[i] == 0x1b && output.get(i + 1) == Some(&b'\\') {
                    break;
                }
                i += 1;
            }
            i += if output.get(i) == Some(&0x07) { 1 } else { 2 };
        } else if output.get(i + 1) == Some(&b'[') {
            let mut j = i + 2;
            let mut params = String::new();
            while j < output.len() && (output[j].is_ascii_digit() || output[j] == b';') {
                params.push(output[j] as char);
                j += 1;
            }
            if j < output.len() && output[j] == b'C' {
                let steps = params
                    .split(';')
                    .next()
                    .and_then(|p| p.parse::<usize>().ok())
                    .filter(|n| *n > 0)
                    .unwrap_or(1);
                out.extend(std::iter::repeat(' ').take(steps));
            }
            i = (j + 1).min(output.len());
        } else {
            i += 1;
        }
    }
    out
}

impl Screen {
    /// Sends keys (`\r` = Enter).
    pub fn send(&mut self, keys: &str) {
        self.writer.write_all(keys.as_bytes()).unwrap();
        self.writer.flush().unwrap();
    }

    /// Sends Escape. A lone Escape must arrive alone: followed by a
    /// character, the terminal would read it as Alt + character.
    pub fn escape(&mut self) {
        self.send("\x1b");
        std::thread::sleep(Duration::from_millis(200));
    }

    /// Flattened text of everything the TUI has displayed since launch.
    pub fn text(&self) -> String {
        plain(&self.output.lock().unwrap())
    }

    /// Exit code if the TUI has already quit.
    fn exited(&mut self) -> Option<i32> {
        match self.child.try_wait() {
            Ok(Some(status)) => Some(status.exit_code() as i32),
            _ => None,
        }
    }

    /// Waits for a text to appear on screen; stops if the TUI quits.
    pub fn wait_for(&mut self, needle: &str) -> bool {
        self.wait_for_with(needle, SCREEN_TIMEOUT)
    }

    /// Same with an explicit maximum delay (real model calls). Safety net
    /// (C23): as long as the PTY has produced NO byte at all, a silence of
    /// [`NO_OUTPUT_TIMEOUT`] triggers an immediate failure with a raw dump
    /// (see [`Self::fail_no_output`]); once some text has arrived, the
    /// normal delay applies again.
    pub fn wait_for_with(&mut self, needle: &str, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut silence_limit = if self.output.lock().unwrap().is_empty() {
            Some(Instant::now() + NO_OUTPUT_TIMEOUT.min(timeout))
        } else {
            None
        };
        while Instant::now() < deadline {
            if self.text().contains(needle) {
                return true;
            }
            if self.output.lock().unwrap().is_empty() {
                if let Some(limit) = silence_limit {
                    if Instant::now() >= limit {
                        self.fail_no_output();
                    }
                }
            } else {
                silence_limit = None;
            }
            if self.exited().is_some() {
                return false;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        false
    }

    /// Waits for the process to end and returns its exit code.
    pub fn exit_code(&mut self) -> Option<i32> {
        let deadline = Instant::now() + SCREEN_TIMEOUT;
        while Instant::now() < deadline {
            if let Some(code) = self.exited() {
                return Some(code);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = self.child.kill();
        None
    }

    /// Immediate failure (C23): no byte received from the PTY within the
    /// guard delay. Writes the raw buffer to `%TEMP%` for diagnostics, then
    /// panics — never a silent PASS on a dead console.
    fn fail_no_output(&self) -> ! {
        let raw = self.output.lock().unwrap();
        let path = std::env::temp_dir().join(format!(
            "nexum-pty-silence-{}-{}.txt",
            std::process::id(),
            self.tag
        ));
        let _ = std::fs::write(&path, &*raw);
        panic!(
            "no PTY output after {:?} (dead console? see the historical ConPTY trap): \
             raw buffer in {}",
            NO_OUTPUT_TIMEOUT,
            path.display()
        );
    }

    /// Failure message: eventual exit code and tail of the flattened screen.
    pub fn report(&mut self) -> String {
        let text = self.text();
        let tail: String = text
            .chars()
            .rev()
            .take(400)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        format!("exit={:?} screen={tail}", self.exited())
    }
}

/// D3: a dying `Screen` (failing assert, panic) kills the child PTY —
/// otherwise the TUI would briefly outlive the test (especially under
/// POSIX) while holding `session.db`, and the final `remove_dir_all` or a
/// following test could stumble on the still-open database. Best-effort:
/// after a successful `/exit` the child has already quit and the kill
/// fails without consequence.
/// Runs BEFORE the fields are released (the PTY pair carries the console,
/// see the ConPTY pitfall of this module).
impl Drop for Screen {
    fn drop(&mut self) {
        let _ = self.child.kill();
    }
}

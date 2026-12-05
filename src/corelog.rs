//! Core diagnostic lines (`[core] ...`). Headless mode prints them to stderr
//! as before; TUI mode owns the screen, so they go to a log file instead —
//! stderr lines interleaved with ratatui's diff output would corrupt the
//! rendered frame (the sidecar's stderr is redirected the same way).
use std::fs::File;
use std::io::Write;
use std::sync::Mutex;

static SINK: Mutex<Option<File>> = Mutex::new(None);

/// The TUI-mode diagnostic log file name (agent dir): the sidecar's
/// stderr, the core's own diagnostics and the in-process core-ext init
/// lines (the seed's `logFile`, P2-8) all land here.
pub const TUI_LOG_FILE: &str = "tui-stderr.log";

/// Route subsequent lines to `path` (created/appended) instead of stderr.
/// Keeps stderr if the file cannot be opened.
pub fn set_log_file(path: impl AsRef<std::path::Path>) {
    if let Ok(f) = File::options().create(true).append(true).open(path) {
        *SINK.lock().unwrap() = Some(f)
    }
}

/// Restore stderr routing (test helper — only the in-crate tests assert on
/// captured diagnostic lines).
#[cfg_attr(not(test), allow(dead_code))]
pub fn reset() {
    *SINK.lock().unwrap() = None;
}

/// Serialize tests that swap the process-global sink (any test writing
/// corelog lines while another holds the file sink would lose them).
#[cfg(test)]
pub static SINK_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub fn line(msg: &str) {
    let mut g = SINK.lock().unwrap();
    match g.as_mut() {
        Some(f) => {
            let _ = writeln!(f, "{msg}");
        }
        None => eprintln!("{msg}"),
    }
}

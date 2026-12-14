//! E5S10 acceptance: the TUI's advanced terminal features under a real
//! PTY — the story's verification vehicle. One python harness, four
//! scenarios (selected via `PI_TEST_SCENARIO`):
//!
//! - `mouse`: scroll-wheel scrolling, selection + OSC 52 copy-on-select
//!   (the escape sequence decoded off the stream), OSC 8 hyperlinks for a
//!   URL (`PI_HYPERLINKS=1`), truecolor sequences present.
//! - `editor`: Tab file completion (fixture dir, tab-cycling) + the
//!   `$VISUAL`/`$EDITOR` round-trip (fake editor script, multi-line).
//! - `settings`: `/settings` edit + the settings.json write, `/reload`
//!   re-reading a changed config (re-bound keybinding + theme error).
//! - `image`: the kitty/iterm2 escape sequences for a fixture image
//!   (`PI_IMAGE_PROTOCOL`), and the non-supporting fallback (no crash,
//!   no image sequences).
//!
//! The harness decodes the escape stream into a character grid (the
//! existing `tests/tui.rs` pattern — ratatui positions text with cursor
//! jumps) AND keeps the raw bytes for the escape-sequence assertions.
//!
//! Linux-only: the story's acceptance criterion is a documented manual
//! smoke on Windows/macOS (the PTY scenarios hang on the macOS runners),
//! so the tests skip there — only the Linux run is the acceptance test.
use std::path::{Path, PathBuf};
use std::process::Command;

fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

const PYTHON: &str = r#"
#!/usr/bin/env python3
import os, pty, select, sys, time, fcntl, termios, struct, re, base64, json

BIN = os.path.join(sys.argv[1], "target", "debug", "pi-rust")
WORKDIR = sys.argv[2]
AGENT_DIR = sys.argv[3]
SCENARIO = os.environ.get("PI_TEST_SCENARIO", "mouse")
EXTRA_ARGS = sys.argv[4:]

pid, fd = pty.fork()
if pid == 0:
    os.environ["PI_RUST_SIDECAR"] = os.path.join(sys.argv[1], "sidecar", "index.mjs")
    # A clean terminal shape: the dev/CI shell runs under tmux, and the
    # tmux detection branch is the conservative one — the scenarios test
    # the normal-terminal path (plus the PI_* overrides they set).
    os.environ.pop("TMUX", None)
    os.environ["TERM"] = "xterm-256color"
    os.chdir(WORKDIR)
    os.execvp(BIN, [BIN, "--provider", "fake", "--agent-dir", AGENT_DIR] + EXTRA_ARGS)

fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 120, 0, 0))

ROWS, COLS = 24, 120
grid = [[" "] * COLS for _ in range(ROWS)]
cur = [0, 0]
raw = bytearray()  # the raw escape stream (the OSC/image assertions)

def feed(data: bytes):
    i, n = 0, len(data)
    while i < n:
        b = data[i:i+1]
        if b == b"\x1b":
            m = re.match(rb"\x1b\[(\d+);(\d+)H", data[i:])
            if m:
                cur[0] = min(int(m.group(1)) - 1, ROWS - 1)
                cur[1] = min(int(m.group(2)) - 1, COLS - 1)
                i += len(m.group(0))
                continue
            m = re.match(rb"\x1b\[[0-9;?]*[A-Za-z]", data[i:])
            if m:
                i += len(m.group(0))
                continue
            m = re.match(rb"\x1b\][^\x07\x1b]*(\x07|\x1b\\)?", data[i:])
            if m:
                i += len(m.group(0))
                continue
            m = re.match(rb"\x1b.", data[i:])
            if m:
                i += 2
                continue
            i += 1
            continue
        if b == b"\r":
            cur[1] = 0
            i += 1
            continue
        if b == b"\n":
            cur[0] = min(cur[0] + 1, ROWS - 1)
            i += 1
            continue
        if 32 <= data[i] < 127:
            if cur[0] < ROWS and cur[1] < COLS:
                grid[cur[0]][cur[1]] = chr(data[i])
            cur[1] = min(cur[1] + 1, COLS - 1)
        elif data[i] >= 0xC0:
            length = 2 if data[i] < 0xE0 else 3
            if cur[0] < ROWS and cur[1] < COLS:
                grid[cur[0]][cur[1]] = "."
            cur[1] = min(cur[1] + 1, COLS - 1)
            i += length
            continue
        i += 1

def screen_text():
    return "\n".join("".join(r).rstrip() for r in grid)

def wait_for(needle: bytes, timeout=15.0) -> bool:
    end = time.time() + timeout
    while time.time() < end:
        r, _, _ = select.select([fd], [], [], 0.2)
        if r:
            try:
                data = os.read(fd, 65536)
            except OSError:
                return needle in screen_text().encode("latin-1")
            if not data:
                return needle in screen_text().encode("latin-1")
            raw.extend(data)
            feed(data)
            if needle in screen_text().encode("latin-1"):
                return True
    return needle in screen_text().encode("latin-1")

def send(b: bytes):
    os.write(fd, b)

def settle(t=0.3):
    # Drain pending output into the grid/raw buffer.
    end = time.time() + t
    while time.time() < end:
        r, _, _ = select.select([fd], [], [], 0.05)
        if r:
            try:
                data = os.read(fd, 65536)
            except OSError:
                return
            if not data:
                return
            raw.extend(data)
            feed(data)

steps = []
ok = wait_for(b"fake/fake")  # TUI ready (status bar)

if SCENARIO == "mouse":
    # --- OSC 8 hyperlink + truecolor ---
    send(b"visit https://example.com/page now\r")
    ok = wait_for(b"echo: visit https://example.com/page") and ok
    rawb = bytes(raw)
    steps.append(b"\x1b]8;;https://example.com/page" in rawb)
    steps.append(b"38;2;" in rawb)  # the theme renders truecolor
    # --- a scrollable transcript: 20 more messages ---
    for i in range(20):
        send(("m%02d\r" % i).encode())
        ok = wait_for(("echo: m%02d" % i).encode()) and ok
    # --- selection + OSC 52 copy-on-select ---
    # The last assistant line ("echo: m19") sits on screen row 21 (the
    # 22-row transcript area); drag columns 1..9 over it. SGR mouse
    # coordinates are 1-based on the wire.
    send(b"\x1b[<0;2;22M")    # press (col 1, row 21)
    settle(0.2)
    send(b"\x1b[<32;10;22M")  # drag to (col 9, row 21)
    settle(0.2)
    send(b"\x1b[<0;10;22m")   # release
    settle(0.5)
    copied = None
    rawb = bytes(raw)
    i = rawb.find(b"\x1b]52;c;")
    if i >= 0:
        j = rawb.find(b"\x07", i)
        try:
            copied = base64.b64decode(rawb[i + 7:j]).decode()
        except Exception:
            pass
    steps.append(copied == "cho: m19")
    # --- scroll-wheel scrolling ---
    steps.append(wait_for(b"echo: m19", timeout=2.0))       # pinned at the bottom
    send(b"\x1b[<64;60;10M")                                 # wheel up
    settle(0.5)
    steps.append(not wait_for(b"echo: m19", timeout=2.0))   # scrolled off
    send(b"\x1b[<65;60;10M")                                 # wheel down
    settle(0.5)
    steps.append(wait_for(b"echo: m19", timeout=2.0))       # back

elif SCENARIO == "editor":
    # --- Tab file completion (the workdir is the fixture dir) ---
    send(b"ap")
    settle(0.2)
    send(b"\t")
    settle(0.3)
    steps.append(wait_for(b"apple.txt", timeout=3.0))
    send(b"\t")
    settle(0.3)
    steps.append(wait_for(b"apricot.txt", timeout=3.0))
    send(b"\t")
    settle(0.3)
    steps.append(wait_for(b"apple.txt", timeout=3.0))
    # --- the empty-editor notice, then the external round-trip ---
    send(b"\x03")  # ctrl+c clears the non-empty input
    settle(0.3)
    send(b"\x07")  # ctrl+g on the empty editor
    steps.append(wait_for(b"Nothing to edit here", timeout=3.0))
    send(b"hello")
    settle(0.2)
    send(b"\x07")  # ctrl+g: $EDITOR rewrites the temp file (2 lines)
    steps.append(wait_for(b"edited line two", timeout=8.0))
    # --- the editor round-trip releases + re-grabs mouse capture ---
    # (bug round 1 #5: without them the terminal keeps sending mouse
    # reports to the editor's stdin as escape-sequence garbage, and the
    # buffered events drain into the TUI afterwards as a stray selection).
    # The disable must precede the re-enable, and the re-entered frame
    # (which ratatui writes word-by-word with MoveTo jumps) must land
    # after it — pinned on the last word of the edited content.
    rawb = bytes(raw)
    i_dis = rawb.find(b"\x1b[?1006l")
    i_en = rawb.find(b"\x1b[?1006h", i_dis + 1) if i_dis >= 0 else -1
    i_txt = rawb.find(b"two", i_en) if i_en > i_dis else -1
    steps.append(i_dis >= 0 and i_en > i_dis and i_txt >= 0)
    send(b"\x03")
    settle(0.3)

elif SCENARIO == "settings":
    # --- /settings opens the menu (Enter confirms the slash menu, then submits) ---
    send(b"/settings")
    settle(0.2)
    send(b"\r")
    settle(0.2)
    send(b"\r")
    steps.append(wait_for(b"Settings (enter edit/toggle", timeout=5.0))
    # hideThinkingBlock is field 10: Down x10 + Enter toggles + saves.
    for _ in range(10):
        send(b"\x1b[B")
        time.sleep(0.05)
    send(b"\r")
    settle(0.5)
    send(b"\x1b")  # esc closes the menu (the save line shows in the transcript)
    steps.append(wait_for(b"Saved hideThinkingBlock = true", timeout=5.0))
    # --- change the config under the running TUI ---
    settings_path = os.path.join(AGENT_DIR, "settings.json")
    with open(settings_path) as f:
        doc = json.load(f)
    doc["theme"] = "no-such-theme"
    with open(settings_path, "w") as f:
        json.dump(doc, f)
    with open(os.path.join(AGENT_DIR, "keybindings.json"), "w") as f:
        json.dump({"app.exit": ["ctrl+q"]}, f)
    # --- /reload re-reads them ---
    send(b"/reload")
    settle(0.2)
    send(b"\r")
    settle(0.2)
    send(b"\r")
    steps.append(wait_for(b"Reloaded keybindings", timeout=5.0))
    steps.append(wait_for(b"not found", timeout=3.0))  # the theme error (status bar)
    # The re-bound app.exit (ctrl+q) quits — ctrl+d no longer does.
    send(b"\x11")
    settle(0.8)

elif SCENARIO == "image":
    steps.append(wait_for(b"Attached image [image/png]", timeout=8.0))
    rawb = bytes(raw)
    proto = os.environ.get("PI_IMAGE_PROTOCOL", "")
    if proto == "kitty":
        steps.append(b"\x1b_Ga=T,f=100,q=2" in rawb)
    elif proto == "iterm2":
        steps.append(b"\x1b]1337;File=inline=1;size=" in rawb)
    else:
        steps.append(b"\x1b_Ga=T" not in rawb and b"\x1b]1337;File" not in rawb)

# ctrl+d backup exit (the settings scenario quit via ctrl+q — the child
# may already be gone there). On macOS a write to a dead PTY raises
# OSError (EIO) and waitpid on an already-reaped child fails, so reap
# first and only send while the child lives; the exit-in-between race is
# tolerated too. The scenario's own exit is validated by the exit-code
# check below, so tolerating a dead child does not weaken the test.
reaped, status = os.waitpid(pid, os.WNOHANG)
if reaped == 0:
    try:
        send(b"\x04")
    except OSError:
        pass
    # Bounded reap — a child that never exits (the macOS PTY runs hung
    # here) must fail this test, not hang the CI job to its timeout.
    deadline = time.time() + 10.0
    while time.time() < deadline:
        reaped, status = os.waitpid(pid, os.WNOHANG)
        if reaped:
            break
        time.sleep(0.1)
    if not reaped:
        try:
            os.kill(pid, 9)
        except OSError:
            pass
        _, status = os.waitpid(pid, 0)
try:
    os.close(fd)
except OSError:
    pass
code = os.waitstatus_to_exitcode(status)
sys.stderr.write(screen_text())
sys.stderr.write("\n===EXIT %d OK=%d STEPS %s\n" % (code, int(ok), "".join(map(str, steps))))
sys.exit(0 if (code == 0 and ok and all(steps)) else 11)
"#;

fn run_scenario(
    tag: &str,
    scenario: &str,
    workdir: &Path,
    agent: &Path,
    extra_args: &[&str],
    envs: &[(&str, &str)],
) -> (i32, String) {
    let tmp = std::env::temp_dir();
    // Per-test name: the test binary runs the scenarios in parallel (one
    // pid for all of them).
    let py = tmp.join(format!(
        "pi-rust-e5s10-{tag}-{scenario}-{pid}-harness.py",
        pid = std::process::id()
    ));
    std::fs::write(&py, PYTHON).unwrap();
    let mut cmd = Command::new("python3");
    cmd.arg(&py)
        .arg(repo())
        .arg(workdir)
        .arg(agent)
        .args(extra_args)
        .env("PI_TEST_SCENARIO", scenario);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let out = cmd.output().expect("running the e5s10 pty harness");
    let _ = std::fs::remove_file(&py);
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stderr).to_string(),
    )
}

fn fresh(tag: &str) -> (PathBuf, PathBuf) {
    let base = std::env::temp_dir().join(format!("pi-rust-e5s10-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let workdir = base.join("work");
    let agent = base.join("agent");
    std::fs::create_dir_all(&workdir).unwrap();
    std::fs::create_dir_all(&agent).unwrap();
    (workdir, agent)
}

/// A PNG-magic fixture (the read/`--image` detection is magic-bytes only;
/// nothing in the fake-driver path decodes the payload).
fn write_png(path: &Path) {
    let mut bytes = vec![0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'];
    bytes.extend([0u8; 64]);
    std::fs::write(path, bytes).unwrap();
}

/// Scroll-wheel scrolling, selection + OSC 52 copy, OSC 8, truecolor.
#[test]
fn tui_advanced_mouse_osc52_osc8_truecolor() {
    // E5S10 AC4: PTY acceptance is Linux-only — Windows/macOS keep the
    // documented manual smoke per the story.
    if !cfg!(target_os = "linux") {
        eprintln!("skipping: PTY acceptance is Linux-only (E5S10) — Windows/macOS run the documented manual smoke");
        return;
    }
    let (workdir, agent) = fresh("mouse");
    let (code, screen) = run_scenario(
        "mouse",
        "mouse",
        &workdir,
        &agent,
        &[],
        &[("PI_HYPERLINKS", "1")],
    );
    let _ = std::fs::remove_dir_all(workdir.parent().unwrap());
    assert_eq!(code, 0, "mouse scenario failed. Screen:\n{screen}");
}

/// Tab file completion + the external-editor round-trip.
#[test]
fn tui_advanced_editor_and_completion() {
    // E5S10 AC4: PTY acceptance is Linux-only — Windows/macOS keep the
    // documented manual smoke per the story.
    if !cfg!(target_os = "linux") {
        eprintln!("skipping: PTY acceptance is Linux-only (E5S10) — Windows/macOS run the documented manual smoke");
        return;
    }
    let (workdir, agent) = fresh("editor");
    // The completion fixture dir (the TUI cwd).
    std::fs::write(workdir.join("apple.txt"), "").unwrap();
    std::fs::write(workdir.join("apricot.txt"), "").unwrap();
    std::fs::write(workdir.join("beta.txt"), "").unwrap();
    // The fake $EDITOR: rewrites the temp file with two lines.
    let editor = workdir.join("fake-editor.sh");
    std::fs::write(
        &editor,
        "#!/bin/sh\nprintf 'edited line one\\nedited line two\\n' > \"$1\"\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&editor, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let (code, screen) = run_scenario(
        "editor",
        "editor",
        &workdir,
        &agent,
        &[],
        &[("EDITOR", editor.to_str().unwrap())],
    );
    let _ = std::fs::remove_dir_all(workdir.parent().unwrap());
    assert_eq!(code, 0, "editor scenario failed. Screen:\n{screen}");
}

/// /settings edit + the settings.json write; /reload re-reads a changed
/// config (the re-bound app.exit proves it took effect).
#[test]
fn tui_advanced_settings_reload() {
    // E5S10 AC4: PTY acceptance is Linux-only — Windows/macOS keep the
    // documented manual smoke per the story.
    if !cfg!(target_os = "linux") {
        eprintln!("skipping: PTY acceptance is Linux-only (E5S10) — Windows/macOS run the documented manual smoke");
        return;
    }
    let (workdir, agent) = fresh("settings");
    let (code, screen) = run_scenario("settings", "settings", &workdir, &agent, &[], &[]);
    // The TUI wrote the merge into settings.json.
    let written = std::fs::read_to_string(agent.join("settings.json")).unwrap_or_default();
    let _ = std::fs::remove_dir_all(workdir.parent().unwrap());
    assert_eq!(code, 0, "settings scenario failed. Screen:\n{screen}");
    assert!(
        written.contains("hideThinkingBlock") && written.contains("true"),
        "settings.json carries the toggle: {written}"
    );
}

/// The kitty image protocol: the transmission sequences on the stream.
#[test]
fn tui_advanced_image_kitty() {
    // E5S10 AC4: PTY acceptance is Linux-only — Windows/macOS keep the
    // documented manual smoke per the story.
    if !cfg!(target_os = "linux") {
        eprintln!("skipping: PTY acceptance is Linux-only (E5S10) — Windows/macOS run the documented manual smoke");
        return;
    }
    let (workdir, agent) = fresh("imgkitty");
    let png = workdir.join("fixture.png");
    write_png(&png);
    let (code, screen) = run_scenario(
        "image",
        "image",
        &workdir,
        &agent,
        &["--image", png.to_str().unwrap(), "hi"],
        &[("PI_IMAGE_PROTOCOL", "kitty")],
    );
    let _ = std::fs::remove_dir_all(workdir.parent().unwrap());
    assert_eq!(code, 0, "kitty image scenario failed. Screen:\n{screen}");
}

/// The iterm2 image protocol: the inline-file sequence on the stream.
#[test]
fn tui_advanced_image_iterm2() {
    // E5S10 AC4: PTY acceptance is Linux-only — Windows/macOS keep the
    // documented manual smoke per the story.
    if !cfg!(target_os = "linux") {
        eprintln!("skipping: PTY acceptance is Linux-only (E5S10) — Windows/macOS run the documented manual smoke");
        return;
    }
    let (workdir, agent) = fresh("imgiterm");
    let png = workdir.join("fixture.png");
    write_png(&png);
    let (code, screen) = run_scenario(
        "image",
        "image",
        &workdir,
        &agent,
        &["--image", png.to_str().unwrap(), "hi"],
        &[("PI_IMAGE_PROTOCOL", "iterm2")],
    );
    let _ = std::fs::remove_dir_all(workdir.parent().unwrap());
    assert_eq!(code, 0, "iterm2 image scenario failed. Screen:\n{screen}");
}

/// A non-supporting terminal: the note-line fallback, no image sequences,
/// no crash.
#[test]
fn tui_advanced_image_fallback() {
    // E5S10 AC4: PTY acceptance is Linux-only — Windows/macOS keep the
    // documented manual smoke per the story.
    if !cfg!(target_os = "linux") {
        eprintln!("skipping: PTY acceptance is Linux-only (E5S10) — Windows/macOS run the documented manual smoke");
        return;
    }
    let (workdir, agent) = fresh("imgnone");
    let png = workdir.join("fixture.png");
    write_png(&png);
    let (code, screen) = run_scenario(
        "image",
        "image",
        &workdir,
        &agent,
        &["--image", png.to_str().unwrap(), "hi"],
        &[("PI_IMAGE_PROTOCOL", "none")],
    );
    let _ = std::fs::remove_dir_all(workdir.parent().unwrap());
    assert_eq!(code, 0, "image fallback scenario failed. Screen:\n{screen}");
}

/// Bug round 1 #6: `image` events are TUI-only (emit_tui) — the headless
/// NDJSON stdout contract must not carry the multi-MB base64 payload.
/// The TUI side is pinned by the `image` scenarios above (they receive the
/// event via the sub channel and render the note/protocol sequences).
#[test]
fn headless_image_events_stay_off_ndjson_stdout() {
    let tmp = std::env::temp_dir().join(format!(
        "pi-rust-e5s10-headless-image-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&tmp);
    let agent = tmp.join("agent");
    let home = tmp.join("home");
    std::fs::create_dir_all(&agent).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let png = tmp.join("fixture.png");
    write_png(&png);
    let out = Command::new(repo().join("target").join("debug").join("pi-rust"))
        .args([
            "--provider",
            "fake",
            "--agent-dir",
            agent.to_str().unwrap(),
            "--image",
            png.to_str().unwrap(),
            "--prompt",
            "hi",
        ])
        .current_dir(&tmp)
        .env("HOME", &home)
        .env_remove("PI_CODING_AGENT_DIR")
        .env_remove("PI_CODING_AGENT_SESSION_DIR")
        .env_remove("OPENAI_API_KEY")
        .env_remove("ANTHROPIC_API_KEY")
        .output()
        .expect("spawning pi-rust (headless image run)");
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let _ = std::fs::remove_dir_all(&tmp);
    assert!(
        out.status.success(),
        "headless image run failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    // Sanity: the run really happened (the user_input line is on the
    // contract channel).
    assert!(
        stdout.contains("\"kind\":\"user_input\""),
        "the run produced NDJSON: {stdout}"
    );
    assert!(
        !stdout.contains("\"kind\":\"image\""),
        "the headless NDJSON must not carry image events (base64 payload)"
    );
}

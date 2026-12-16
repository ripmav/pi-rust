//! WP-601 acceptance: integration smoke through the real binary under a PTY —
//! enter the TUI, send a message, the scripted fake model reply is rendered,
//! ctrl+d (upstream app.exit) quits with exit 0.
//!
//! The python harness decodes the escape stream into a character grid
//! (ratatui's diff output positions text with cursor jumps, so raw byte
//! searches do not work on the stream).
use std::process::Command;

fn repo() -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

const PYTHON: &str = r#"
import os, pty, select, sys, time, fcntl, termios, struct, re

BIN = os.path.join(sys.argv[1], "target", "debug", "pi-rust")
WORKDIR = sys.argv[2]
AGENT_DIR = sys.argv[3]

pid, fd = pty.fork()
if pid == 0:
    os.environ["PI_RUST_SIDECAR"] = os.path.join(sys.argv[1], "sidecar", "index.mjs")
    os.chdir(WORKDIR)
    os.execvp(BIN, [BIN, "--provider", "fake", "--agent-dir", AGENT_DIR])

# pty.fork() defaults to a 0x0 window; give the TUI an 80x24 screen.
fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 120, 0, 0))

ROWS, COLS = 24, 120
grid = [[" "] * COLS for _ in range(ROWS)]
cur = [0, 0]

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
            # UTF-8 multi-byte char (e.g. the … truncation glyph): one cell,
            # rendered as '.' — dropping the bytes without consuming a cell
            # shifted every later character (macOS status bar found it).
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
            feed(data)
            if needle in screen_text().encode("latin-1"):
                return True
    return needle in screen_text().encode("latin-1")

ok = wait_for(b"fake/fake")                      # TUI ready (status bar)
os.write(fd, b"hello\r")                          # raw-mode Enter is 0x0D
ok = wait_for(b"echo: hello") and ok             # fake model reply rendered
os.write(fd, b"\x04")                             # ctrl+d: app.exit (empty editor)

time.sleep(0.5)
try:
    os.close(fd)
except OSError:
    pass
_, status = os.waitpid(pid, 0)
code = os.waitstatus_to_exitcode(status)
sys.stderr.write(screen_text())
sys.stderr.write("\n===EXIT %d OK=%d\n" % (code, int(ok)))
sys.exit(0 if (code == 0 and ok) else 11)
"#;

const PYTHON_DIALOG: &str = r#"
#!/usr/bin/env python3
# WP-604 acceptance: extension dialogs rendered in the TUI, answered by
# the user, answers received by the extension over the unchanged bridge
# protocol. The fixture command fails (extension_error) unless the answers
# are exactly confirm=yes, select=beta, input=amy.
import os, pty, select, sys, time, fcntl, termios, struct, re

BIN = os.path.join(sys.argv[1], "target", "debug", "pi-rust")
WORKDIR = sys.argv[2]
AGENT_DIR = sys.argv[3]
EXT_DIR = sys.argv[4]

pid, fd = pty.fork()
if pid == 0:
    os.environ["PI_RUST_SIDECAR"] = os.path.join(sys.argv[1], "sidecar", "index.mjs")
    os.chdir(WORKDIR)
    os.execvp(BIN, [BIN, "--provider", "fake", "--agent-dir", AGENT_DIR,
                    "--extension-dir", EXT_DIR, "--command", "dialog-check"])

fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 120, 0, 0))

ROWS, COLS = 24, 120
grid = [[" "] * COLS for _ in range(ROWS)]
cur = [0, 0]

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
            # UTF-8 multi-byte char (e.g. the … truncation glyph): one cell,
            # rendered as '.' — dropping the bytes without consuming a cell
            # shifted every later character (macOS status bar found it).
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
            feed(data)
            if needle in screen_text().encode("latin-1"):
                return True
    return needle in screen_text().encode("latin-1")

steps = []
steps.append(wait_for(b"fake/fake"))                    # TUI ready
steps.append(wait_for(b"Proceed?"))                      # confirm dialog rendered
os.write(fd, b"y")                                       # yes
steps.append(wait_for(b"beta"))                          # select dialog rendered
os.write(fd, b"\x1b[B\r")                                # down (beta) + enter
steps.append(wait_for(b"type here"))                     # input dialog rendered
os.write(fd, b"amy\r")                                   # input + submit
steps.append(wait_for(b"dialog done"))                     # notify only fires after all answers matched
steps.append(not wait_for(b"dialog answers wrong", timeout=2.0))  # no extension_error
steps.append(wait_for(b"status-ok"))                      # WP-706: extension status in the status bar
steps.append(wait_for(b"dialog-ok"))                       # WP-706: extension title in the status bar
os.write(fd, b"\x04")                                    # ctrl+d exit

time.sleep(0.5)
try:
    os.close(fd)
except OSError:
    pass
_, status = os.waitpid(pid, 0)
code = os.waitstatus_to_exitcode(status)
sys.stderr.write(screen_text())
sys.stderr.write("\n===EXIT %d STEPS %s\n" % (code, "".join(map(str, steps))))
sys.exit(0 if (code == 0 and all(steps)) else 11)
"#;

/// WP-608 acceptance: the slash menu shows the registered extension
/// command; invoking it runs the M1 bridge `command` path and the result
/// renders in the transcript.
const PYTHON_CMD: &str = r#"
#!/usr/bin/env python3
import os, pty, select, sys, time, fcntl, termios, struct, re

BIN = os.path.join(sys.argv[1], "target", "debug", "pi-rust")
WORKDIR = sys.argv[2]
AGENT_DIR = sys.argv[3]
EXT_DIR = sys.argv[4]

pid, fd = pty.fork()
if pid == 0:
    os.environ["PI_RUST_SIDECAR"] = os.path.join(sys.argv[1], "sidecar", "index.mjs")
    os.chdir(WORKDIR)
    os.execvp(BIN, [BIN, "--provider", "fake", "--agent-dir", AGENT_DIR,
                    "--extension-dir", EXT_DIR])

fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 120, 0, 0))

ROWS, COLS = 24, 120
grid = [[" "] * COLS for _ in range(ROWS)]
cur = [0, 0]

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
            # UTF-8 multi-byte char (e.g. the … truncation glyph): one cell,
            # rendered as '.' — dropping the bytes without consuming a cell
            # shifted every later character (macOS status bar found it).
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
            feed(data)
            if needle in screen_text().encode("latin-1"):
                return True
    return needle in screen_text().encode("latin-1")

steps = []
steps.append(wait_for(b"fake/fake"))          # TUI ready
os.write(fd, b"/")
os.write(fd, b"echo")
steps.append(wait_for(b"/echo-cmd"))          # filtered menu shows the extension command
os.write(fd, b"-cmd hello")
os.write(fd, b"\r")                          # space already closed the menu: submit
steps.append(wait_for(b"echo: hello"))        # result rendered in the transcript
os.write(fd, b"\x04")                        # ctrl+d exit

time.sleep(0.5)
try:
    os.close(fd)
except OSError:
    pass
_, status = os.waitpid(pid, 0)
code = os.waitstatus_to_exitcode(status)
sys.stderr.write(screen_text())
sys.stderr.write("\n===EXIT %d STEPS %s\n" % (code, "".join(map(str, steps))))
sys.exit(0 if (code == 0 and all(steps)) else 11)
"#;

/// WP-263 (#263): the slash menu's visible window follows the selection
/// under a real PTY — `/` opens the menu, 9×Down scrolls the selection
/// into view + highlights it (the per-cell SGR foreground is decoded off
/// the stream so the accent role is assertable), Up from entry 1 wraps
/// to the LAST entry visibly. Linux-only acceptance (see the test).
const PYTHON_SLASH_SCROLL: &str = r#"
#!/usr/bin/env python3
import os, pty, select, sys, time, fcntl, termios, struct, re

BIN = os.path.join(sys.argv[1], "target", "debug", "pi-rust")
WORKDIR = sys.argv[2]
AGENT_DIR = sys.argv[3]

pid, fd = pty.fork()
if pid == 0:
    os.environ["PI_RUST_SIDECAR"] = os.path.join(sys.argv[1], "sidecar", "index.mjs")
    os.chdir(WORKDIR)
    os.execvp(BIN, [BIN, "--provider", "fake", "--agent-dir", AGENT_DIR])

fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 120, 0, 0))

ROWS, COLS = 24, 120
grid = [[" "] * COLS for _ in range(ROWS)]
# The per-cell SGR foreground (None = default/reset) — the highlight
# (the accent role) is only visible in the colors, not the characters.
fg_grid = [[None] * COLS for _ in range(ROWS)]
cur = [0, 0]
fg = [None]
DOWN, UP = b"\x1b[B", b"\x1b[A"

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
            m = re.match(rb"\x1b\[([0-9;]*)m", data[i:])
            if m:
                params = m.group(1).split(b";") if m.group(1) else [b"0"]
                if b"0" in params:
                    fg[0] = None
                else:
                    # Truecolor fg (38;2;r;g;b) wherever it sits in the
                    # parameter list (bold may precede it).
                    j = 0
                    while j < len(params):
                        if (params[j] == b"38" and j + 1 < len(params)
                                and params[j + 1] == b"2" and j + 4 < len(params)):
                            fg[0] = ",".join(p.decode() for p in params[j + 2:j + 5])
                            j += 5
                        else:
                            j += 1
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
                fg_grid[cur[0]][cur[1]] = fg[0]
            cur[1] = min(cur[1] + 1, COLS - 1)
        elif data[i] >= 0xC0:
            # UTF-8 multi-byte char: one cell, rendered as '.'.
            length = 2 if data[i] < 0xE0 else 3
            if cur[0] < ROWS and cur[1] < COLS:
                grid[cur[0]][cur[1]] = "."
                fg_grid[cur[0]][cur[1]] = fg[0]
            cur[1] = min(cur[1] + 1, COLS - 1)
            i += length
            continue
        i += 1

def screen_text():
    return "\n".join("".join(r).rstrip() for r in grid)

def wait_for(needle, timeout=15.0):
    # Read until `needle` is on the screen (the startup wait — the TUI's
    # first frame lands ~1s in; writing keys before raw mode is up would
    # let the tty echo them as text).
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
            feed(data)
            if needle in screen_text().encode("latin-1"):
                return True
    return False

def drain(quiet=0.5, timeout=10.0):
    # Read until the stream goes quiet (the redraws after a key burst are
    # done — the LAST frame is the assertion target, not an intermediate
    # one mid-burst).
    end = time.time() + timeout
    last = time.time()
    while time.time() < end:
        r, _, _ = select.select([fd], [], [], 0.1)
        if r:
            try:
                data = os.read(fd, 65536)
            except OSError:
                return
            if not data:
                return
            feed(data)
            last = time.time()
        elif time.time() - last > quiet:
            return

fails = []

def check(cond, msg):
    if not cond:
        fails.append(msg)

def row_of(needle):
    for r in range(ROWS):
        idx = "".join(grid[r]).find(needle)
        if idx >= 0:
            return r, idx
    return None, -1

def row_fgs(needle):
    # The fg set of the non-blank cells of the row carrying `needle`
    # (menu rows are single-styled spans — one fg for the whole row).
    r, idx = row_of(needle)
    if r is None:
        return None
    return {fg_grid[r][c] for c in range(idx, COLS) if grid[r][c] != " "}

ACCENT = "167,152,215"  # the dark theme's accent (theme.rs golden)

check(wait_for(b"fake/fake"), "TUI ready (status bar)")
os.write(fd, b"/")
check(wait_for(b"/settings"), "menu open on / (entry 0 rendered)")
drain()

# 9xDown -> sel 9 ("copy"): the entry at the new selection is visible +
# highlighted (accent); the window scrolled (entry 0 gone) and the
# neighbour entry 8 ("bug") stays muted — the old fixed window rendered
# neither the scroll nor the highlight.
for _ in range(9):
    os.write(fd, DOWN)
drain()
check(row_of("/copy ")[0] is not None, "entry at the new selection visible after 9xDown")
check(row_fgs("/copy ") == {ACCENT}, "selection highlighted (accent fg): %r" % (row_fgs("/copy "),))
check(row_of("/settings")[0] is None, "entry 0 scrolled out of the window")
check(row_of("/bug ")[0] is not None, "neighbour entry visible")
check(ACCENT not in (row_fgs("/bug ") or set()), "neighbour entry NOT highlighted: %r" % (row_fgs("/bug "),))

# Back to entry 1 (settings), then Up -> the wrap to the LAST entry is
# visible (the old fixed window dropped the highlight instead).
for _ in range(9):
    os.write(fd, UP)
drain()
check(row_of("/settings")[0] is not None, "back at entry 1")
os.write(fd, UP)
drain()
check(row_of("/mcp ")[0] is not None, "the LAST entry visible after the Up wrap")
check(ACCENT in (row_fgs("/mcp ") or set()), "the wrapped selection highlighted: %r" % (row_fgs("/mcp "),))
check(row_of("/settings")[0] is None, "window pinned at the list end")

# Close the menu, clear the input, ctrl+d exits.
os.write(fd, b"\x1b")
os.write(fd, b"\x7f")
os.write(fd, b"\x04")

time.sleep(0.5)
try:
    os.close(fd)
except OSError:
    pass
_, status = os.waitpid(pid, 0)
code = os.waitstatus_to_exitcode(status)
sys.stderr.write(screen_text())
for f in fails:
    sys.stderr.write("FAIL: %s\n" % f)
sys.stderr.write("\n===EXIT %d FAILS %d\n" % (code, len(fails)))
sys.exit(0 if (code == 0 and not fails) else 11)
"#;

/// WP-1006 acceptance: the two WP-707 production shapes round-trip through
/// the pane host: the mcp-manager menu (list + cursor + confirm key) and
/// the progress pane (live update + cancel key). The fixture commands fail
/// (extension_error) unless the pane answers are menu=beta,
/// progress=cancelled.
const PYTHON_PANE: &str = r#"
#!/usr/bin/env python3
# WP-1006 acceptance: ctx.ui.custom descriptor panes rendered in the TUI,
# driven by the user (cursor + confirm on the menu, esc on the progress
# pane), live pane_update for the progress step.
import os, pty, select, sys, time, fcntl, termios, struct, re

BIN = os.path.join(sys.argv[1], "target", "debug", "pi-rust")
WORKDIR = sys.argv[2]
AGENT_DIR = sys.argv[3]
EXT_DIR = sys.argv[4]

pid, fd = pty.fork()
if pid == 0:
    os.environ["PI_RUST_SIDECAR"] = os.path.join(sys.argv[1], "sidecar", "index.mjs")
    os.chdir(WORKDIR)
    os.execvp(BIN, [BIN, "--provider", "fake", "--agent-dir", AGENT_DIR,
                    "--extension-dir", EXT_DIR,
                    "--command", "menu-check", "--command", "progress-check"])

fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 120, 0, 0))

ROWS, COLS = 24, 120
grid = [[" "] * COLS for _ in range(ROWS)]
cur = [0, 0]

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

def screen_text() -> str:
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
            feed(data)
            if needle in screen_text().encode("latin-1"):
                return True
    return needle in screen_text().encode("latin-1")

steps = []
steps.append(wait_for(b"fake/fake"))                     # TUI ready
# --- shape 1: the mcp-manager menu (list + cursor + confirm key) ---
steps.append(wait_for(b"Menu check"))                     # pane title rendered
steps.append(wait_for(b"alpha"))                          # list items rendered
os.write(fd, b"\x1b[B")                                  # down: alpha -> beta
time.sleep(0.3)
os.write(fd, b"\r")                                      # confirm
# --- shape 2: the progress pane (live update + cancel key) ---
# One needle proves both shapes' wiring: the progress pane is open (shape 2
# rendered), it reached step 2/3 without any key input (the live
# pane_update relay), and the line carries menu=beta — the answer of the
# first command, read back through shared sidecar state. The 2/3 frame
# persists until esc, so there is no short-window race; the menu's own
# notify is hidden while the progress pane covers the transcript.
ok = wait_for(b"progress: step 2/3 (menu=beta)", timeout=8.0)
# The loaded-runner flake (2026-12-02, macos): the confirm Enter can be
# lost while the TUI is mid-frame, and the menu stays open. Retransmit
# Enter only while the menu is still visible (the selection is unchanged
# — still beta; an Enter after the menu closed is a no-op on the empty
# editor — tui::tests::backspace_and_empty_submit_noop).
tries = 0
while not ok and b"Menu check" in screen_text().encode("latin-1") and tries < 3:
    os.write(fd, b"\r")
    tries += 1
    ok = wait_for(b"progress: step 2/3 (menu=beta)", timeout=8.0)
steps.append(ok)
os.write(fd, b"\x1b")                                    # esc: cancel
steps.append(wait_for(b"progress done"))                  # notify: answer was "cancelled"
steps.append(not wait_for(b"menu answer wrong", timeout=2.0))
steps.append(not wait_for(b"progress answer wrong", timeout=2.0))
os.write(fd, b"\x04")                                    # ctrl+d exit

time.sleep(0.5)
try:
    os.close(fd)
except OSError:
    pass
_, status = os.waitpid(pid, 0)
code = os.waitstatus_to_exitcode(status)
sys.stderr.write(screen_text())
sys.stderr.write("\n===EXIT %d STEPS %s\n" % (code, "".join(map(str, steps))))
sys.exit(0 if (code == 0 and all(steps)) else 11)
"#;

#[test]
fn tui_custom_pane_roundtrip() {
    // WP-1008: the PTY harness needs the POSIX pty module; Windows runs the
    // headless suite only (manual TUI smoke checklist instead).
    if cfg!(windows) {
        eprintln!("skipping: PTY harness unavailable on Windows (WP-1008)");
        return;
    }
    let tmp = std::env::temp_dir().join(format!("pi-rust-tui-pane-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    let py = tmp.join("pane_harness.py");
    std::fs::write(&py, PYTHON_PANE).unwrap();

    let out = Command::new("python3")
        .args([
            py.display().to_string().as_str(),
            repo().display().to_string().as_str(),
            tmp.display().to_string().as_str(),
            tmp.join("agent-dir").display().to_string().as_str(),
            repo()
                .join("tests/fixtures/custom-panes")
                .display()
                .to_string()
                .as_str(),
        ])
        .output()
        .expect("running pane pty harness");
    let screen = String::from_utf8_lossy(&out.stderr).to_string();
    let code = out.status.code().unwrap_or(-1);
    assert_eq!(
        code, 0,
        "pty pane harness failed (menu/progress pane not driven). Screen:\n{screen}"
    );
}

#[test]
fn tui_extension_dialog_roundtrip() {
    // WP-1008: the PTY harness needs the POSIX pty module; Windows runs the
    // headless suite only (manual TUI smoke checklist instead).
    if cfg!(windows) {
        eprintln!("skipping: PTY harness unavailable on Windows (WP-1008)");
        return;
    }
    let tmp = std::env::temp_dir().join(format!("pi-rust-tui-dlg-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    let py = tmp.join("dialog_harness.py");
    std::fs::write(&py, PYTHON_DIALOG).unwrap();

    let out = Command::new("python3")
        .args([
            py.display().to_string().as_str(),
            repo().display().to_string().as_str(),
            tmp.display().to_string().as_str(),
            tmp.join("agent-dir").display().to_string().as_str(),
            repo()
                .join("tests/fixtures/dialogs")
                .display()
                .to_string()
                .as_str(),
        ])
        .output()
        .expect("running pty harness");
    let screen = String::from_utf8_lossy(&out.stderr).to_string();
    let code = out.status.code().unwrap_or(-1);
    assert_eq!(
        code, 0,
        "pty dialog harness failed (child exit/dialog not answered). Screen:\n{screen}"
    );
}

#[test]
fn tui_interactive_smoke() {
    // WP-1008: the PTY harness needs the POSIX pty module; Windows runs the
    // headless suite only (manual TUI smoke checklist instead).
    if cfg!(windows) {
        eprintln!("skipping: PTY harness unavailable on Windows (WP-1008)");
        return;
    }
    let tmp = std::env::temp_dir().join(format!("pi-rust-tui-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    let py = tmp.join("tui_harness.py");
    std::fs::write(&py, PYTHON).unwrap();

    let out = Command::new("python3")
        .args([
            py.display().to_string().as_str(),
            repo().display().to_string().as_str(),
            tmp.display().to_string().as_str(),
            tmp.join("agent-dir").display().to_string().as_str(),
        ])
        .output()
        .expect("running pty harness");
    let screen = String::from_utf8_lossy(&out.stderr).to_string();
    let code = out.status.code().unwrap_or(-1);
    assert_eq!(
        code, 0,
        "pty harness failed (child exit/missing content). Screen:\n{screen}"
    );
    assert!(
        screen.contains("OK=1"),
        "harness did not confirm TUI interaction:\n{screen}"
    );
}

/// WP-1102 acceptance: the startup trust prompt (D6) — a project with
/// trust-requiring resources, no stored decision and the default "ask"
/// resolves to the interactive prompt BEFORE the TUI; selecting "Trust"
/// persists the decision and the TUI starts trusted (no warning line).
const PYTHON_TRUST_PROMPT: &str = r#"
#!/usr/bin/env python3
import os, pty, select, sys, time, fcntl, termios, struct, re

BIN = os.path.join(sys.argv[1], "target", "debug", "pi-rust")
WORKDIR = sys.argv[2]
AGENT_DIR = sys.argv[3]

pid, fd = pty.fork()
if pid == 0:
    os.environ["PI_RUST_SIDECAR"] = os.path.join(sys.argv[1], "sidecar", "index.mjs")
    os.chdir(WORKDIR)
    os.execvp(BIN, [BIN, "--provider", "fake", "--agent-dir", AGENT_DIR])

fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 120, 0, 0))

ROWS, COLS = 24, 120
grid = [[" "] * COLS for _ in range(ROWS)]
cur = [0, 0]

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
            feed(data)
            if needle in screen_text().encode("latin-1"):
                return True
    return needle in screen_text().encode("latin-1")

steps = []
steps.append(wait_for(b"Trust project folder?"))        # startup prompt (before the TUI)
steps.append(wait_for(b"Do not trust"))                 # the 5 options render
os.write(fd, b"\r")                                     # select "Trust" (first option)
steps.append(wait_for(b"fake/fake"))                    # TUI ready (trusted)
steps.append(not wait_for(b"Project is not trusted", timeout=2.0))  # no warning when trusted
os.write(fd, b"\x04")                                   # ctrl+d exit

time.sleep(0.5)
try:
    os.close(fd)
except OSError:
    pass
_, status = os.waitpid(pid, 0)
code = os.waitstatus_to_exitcode(status)
sys.stderr.write(screen_text())
sys.stderr.write("\n===EXIT %d STEPS %s\n" % (code, "".join(map(str, steps))))
sys.exit(0 if (code == 0 and all(steps)) else 11)
"#;

/// WP-1102 acceptance: the untrusted warning line (D6) + `/trust` — a
/// stored `false` decision starts untrusted (the warning renders),
/// `/trust` re-opens the selector, and the selection persists with the
/// "Saved trust decision" status line (no live re-resolve).
const PYTHON_TRUST_CMD: &str = r#"
#!/usr/bin/env python3
import os, pty, select, sys, time, fcntl, termios, struct, re

BIN = os.path.join(sys.argv[1], "target", "debug", "pi-rust")
WORKDIR = sys.argv[2]
AGENT_DIR = sys.argv[3]

pid, fd = pty.fork()
if pid == 0:
    os.environ["PI_RUST_SIDECAR"] = os.path.join(sys.argv[1], "sidecar", "index.mjs")
    os.chdir(WORKDIR)
    os.execvp(BIN, [BIN, "--provider", "fake", "--agent-dir", AGENT_DIR])

fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 120, 0, 0))

ROWS, COLS = 24, 120
grid = [[" "] * COLS for _ in range(ROWS)]
cur = [0, 0]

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
            feed(data)
            if needle in screen_text().encode("latin-1"):
                return True
    return needle in screen_text().encode("latin-1")

steps = []
steps.append(wait_for(b"fake/fake"))                    # TUI ready (stored untrusted: no prompt)
steps.append(wait_for(b"Project is not trusted:"))      # the untrusted warning line
os.write(fd, b"/trust")
os.write(fd, b"\r")                                     # complete / submit the command
os.write(fd, b"\r")
steps.append(wait_for(b"Trust parent folder"))          # the /trust selector opened
os.write(fd, b"\r")                                     # select "Trust" (first option)
steps.append(wait_for(b"Saved trust decision: trusted. Restart pi for this to take effect."))
os.write(fd, b"\x04")                                   # ctrl+d exit

time.sleep(0.5)
try:
    os.close(fd)
except OSError:
    pass
_, status = os.waitpid(pid, 0)
code = os.waitstatus_to_exitcode(status)
sys.stderr.write(screen_text())
sys.stderr.write("\n===EXIT %d STEPS %s\n" % (code, "".join(map(str, steps))))
sys.exit(0 if (code == 0 and all(steps)) else 11)
"#;

#[test]
fn tui_trust_startup_prompt() {
    // WP-1108: the PTY harness needs the POSIX pty module; Windows runs the
    // headless suite only (manual TUI smoke checklist instead).
    if cfg!(windows) {
        eprintln!("skipping: PTY harness unavailable on Windows (WP-1102)");
        return;
    }
    let tmp = std::env::temp_dir().join(format!("pi-rust-tui-trustp-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    // A trust-requiring resource so resolution reaches the interactive ask.
    std::fs::create_dir_all(tmp.join(".pi/skills/proj")).unwrap();
    std::fs::write(
        tmp.join(".pi/skills/proj/SKILL.md"),
        "---\nname: proj\ndescription: p\n---\nb",
    )
    .unwrap();

    let py = tmp.join("trust_prompt_harness.py");
    std::fs::write(&py, PYTHON_TRUST_PROMPT).unwrap();

    let out = Command::new("python3")
        .args([
            py.display().to_string().as_str(),
            repo().display().to_string().as_str(),
            tmp.display().to_string().as_str(),
            tmp.join("agent-dir").display().to_string().as_str(),
        ])
        .output()
        .expect("running trust-prompt pty harness");
    let screen = String::from_utf8_lossy(&out.stderr).to_string();
    let code = out.status.code().unwrap_or(-1);
    assert_eq!(
        code, 0,
        "pty trust-prompt harness failed (prompt not shown/answered). Screen:\n{screen}"
    );
    // "Trust" (the first option) persisted the decision for the cwd.
    let trust = std::fs::read_to_string(tmp.join("agent-dir/trust.json")).unwrap_or_default();
    let key = std::fs::canonicalize(&tmp).unwrap();
    assert!(trust.contains(&format!("\"{}\"", key.display())), "{trust}");
    assert!(trust.contains("true"), "{trust}");
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn tui_trust_command_and_warning() {
    // WP-1108: the PTY harness needs the POSIX pty module; Windows runs the
    // headless suite only (manual TUI smoke checklist instead).
    if cfg!(windows) {
        eprintln!("skipping: PTY harness unavailable on Windows (WP-1102)");
        return;
    }
    let tmp = std::env::temp_dir().join(format!("pi-rust-tui-trustc-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    // A trust-requiring resource + a stored "false" decision: the run starts
    // untrusted (no prompt) with the warning line.
    std::fs::create_dir_all(tmp.join(".pi/skills/proj")).unwrap();
    std::fs::write(
        tmp.join(".pi/skills/proj/SKILL.md"),
        "---\nname: proj\ndescription: p\n---\nb",
    )
    .unwrap();
    let agent = tmp.join("agent-dir");
    std::fs::create_dir_all(&agent).unwrap();
    let key = std::fs::canonicalize(&tmp).unwrap();
    std::fs::write(
        agent.join("trust.json"),
        format!("{{\"{}\": false}}", key.display()),
    )
    .unwrap();

    let py = tmp.join("trust_cmd_harness.py");
    std::fs::write(&py, PYTHON_TRUST_CMD).unwrap();

    let out = Command::new("python3")
        .args([
            py.display().to_string().as_str(),
            repo().display().to_string().as_str(),
            tmp.display().to_string().as_str(),
            agent.display().to_string().as_str(),
        ])
        .output()
        .expect("running trust-cmd pty harness");
    let screen = String::from_utf8_lossy(&out.stderr).to_string();
    let code = out.status.code().unwrap_or(-1);
    assert_eq!(
        code, 0,
        "pty /trust harness failed (warning/selector/status line missing). Screen:\n{screen}"
    );
    // The /trust selection persisted the decision (true replaces false).
    let trust = std::fs::read_to_string(agent.join("trust.json")).unwrap_or_default();
    assert!(trust.contains(&format!("\"{}\"", key.display())), "{trust}");
    assert!(trust.contains("true"), "{trust}");
    assert!(!trust.contains("false"), "{trust}");
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn tui_slash_command_roundtrip() {
    // WP-1008: the PTY harness needs the POSIX pty module; Windows runs the
    // headless suite only (manual TUI smoke checklist instead).
    if cfg!(windows) {
        eprintln!("skipping: PTY harness unavailable on Windows (WP-1008)");
        return;
    }
    let tmp = std::env::temp_dir().join(format!("pi-rust-tui-cmd-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    let py = tmp.join("cmd_harness.py");
    std::fs::write(&py, PYTHON_CMD).unwrap();

    let out = Command::new("python3")
        .args([
            py.display().to_string().as_str(),
            repo().display().to_string().as_str(),
            tmp.display().to_string().as_str(),
            tmp.join("agent-dir").display().to_string().as_str(),
            repo()
                .join("tests/fixtures/cmd")
                .display()
                .to_string()
                .as_str(),
        ])
        .output()
        .expect("running pty harness");
    let screen = String::from_utf8_lossy(&out.stderr).to_string();
    let code = out.status.code().unwrap_or(-1);
    assert_eq!(
        code, 0,
        "pty slash-command harness failed (menu/result missing). Screen:\n{screen}"
    );
}

/// WP-263 (#263): the slash menu's window follows the selection under a
/// real PTY: `/` → 9×Down → the entry at the new selection is visible +
/// highlighted (the accent fg decoded off the stream) → back to entry 1,
/// Up → the LAST entry (`mcp`) is visible (the wrap is no longer
/// invisible). Linux-only per the repo rule (the PTY scenarios hang on
/// the macOS runners; the headless suite covers the other platforms).
#[test]
fn tui_slash_menu_scroll() {
    if !cfg!(target_os = "linux") {
        eprintln!("skipping: PTY acceptance is Linux-only (WP-263)");
        return;
    }
    let tmp = std::env::temp_dir().join(format!("pi-rust-tui-slashscroll-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    let py = tmp.join("slash_scroll_harness.py");
    std::fs::write(&py, PYTHON_SLASH_SCROLL).unwrap();

    let out = Command::new("python3")
        .args([
            py.display().to_string().as_str(),
            repo().display().to_string().as_str(),
            tmp.display().to_string().as_str(),
            tmp.join("agent-dir").display().to_string().as_str(),
        ])
        .output()
        .expect("running slash-scroll pty harness");
    let screen = String::from_utf8_lossy(&out.stderr).to_string();
    let code = out.status.code().unwrap_or(-1);
    assert_eq!(
        code, 0,
        "pty slash-scroll harness failed (scroll/wrap/highlight missing). Screen:\n{screen}"
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

/// E5S9 acceptance 3 (smoke): `/mcp` in the TUI prints the server status
/// report (the v0 slice of the upstream manager — state, transport,
/// exposure per configured server). The agent dir pre-configures one
/// DISABLED server (no connection needed — the report is live from the
/// host's config + state).
const PYTHON_MCP: &str = r#"
#!/usr/bin/env python3
import os, pty, select, sys, time, fcntl, termios, struct, re

BIN = os.path.join(sys.argv[1], "target", "debug", "pi-rust")
WORKDIR = sys.argv[2]
AGENT_DIR = sys.argv[3]
EXT_DIR = sys.argv[4]

pid, fd = pty.fork()
if pid == 0:
    os.environ["PI_RUST_SIDECAR"] = os.path.join(sys.argv[1], "sidecar", "index.mjs")
    os.chdir(WORKDIR)
    os.execvp(BIN, [BIN, "--provider", "fake", "--agent-dir", AGENT_DIR,
                    "--extension-dir", EXT_DIR])

fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 120, 0, 0))

ROWS, COLS = 24, 120
grid = [[" "] * COLS for _ in range(ROWS)]
cur = [0, 0]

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
            # UTF-8 multi-byte char (e.g. the … truncation glyph): one cell,
            # rendered as '.' — dropping the bytes without consuming a cell
            # shifted every later character (macOS status bar found it).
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
            feed(data)
            if needle in screen_text().encode("latin-1"):
                return True
    return needle in screen_text().encode("latin-1")

steps = []
steps.append(wait_for(b"fake/fake"))          # TUI ready
os.write(fd, b"/mcp ")                        # the space closes the menu
time.sleep(0.3)
os.write(fd, b"\r")                           # submit
steps.append(wait_for(b"off: disabled (codemode)"))  # the status report
os.write(fd, b"\x04")                         # ctrl+d exit

time.sleep(0.5)
try:
    os.close(fd)
except OSError:
    pass
_, status = os.waitpid(pid, 0)
code = os.waitstatus_to_exitcode(status)
sys.stderr.write(screen_text())
sys.stderr.write("\n===EXIT %d STEPS %s\n" % (code, "".join(map(str, steps))))
sys.exit(0 if (code == 0 and all(steps)) else 11)
"#;

#[test]
fn tui_mcp_command_smoke() {
    // WP-1008: the PTY harness needs the POSIX pty module; Windows runs the
    // headless suite only (manual TUI smoke checklist instead).
    if cfg!(windows) {
        eprintln!("skipping: PTY harness unavailable on Windows (WP-1008)");
        return;
    }
    let tmp = std::env::temp_dir().join(format!("pi-rust-tui-mcp-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    // One DISABLED server: the /mcp report lists it without connecting.
    let agent = tmp.join("agent-dir");
    std::fs::create_dir_all(&agent).unwrap();
    std::fs::write(
        agent.join("mcp.json"),
        r#"{"mcpServers":{"off":{"command":"node","args":["x.mjs"],"enabled":false}}}"#,
    )
    .unwrap();

    let py = tmp.join("mcp_harness.py");
    std::fs::write(&py, PYTHON_MCP).unwrap();

    let out = Command::new("python3")
        .args([
            py.display().to_string().as_str(),
            repo().display().to_string().as_str(),
            tmp.display().to_string().as_str(),
            agent.display().to_string().as_str(),
            repo()
                .join("tests/fixtures/cmd")
                .display()
                .to_string()
                .as_str(),
        ])
        .output()
        .expect("running pty harness");
    let screen = String::from_utf8_lossy(&out.stderr).to_string();
    let code = out.status.code().unwrap_or(-1);
    assert_eq!(
        code, 0,
        "pty /mcp harness failed (status report missing). Screen:\n{screen}"
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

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

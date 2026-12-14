//! E5S10: terminal capability detection + the terminal-escape emitters.
//!
//! Port of the upstream `packages/tui/src/terminal-image.ts` capability
//! detection (`detectCapabilitiesFromEnvironment` — the same env signals,
//! including the `PI_HYPERLINKS` / `PI_IMAGE_PROTOCOL` overrides) plus the
//! OSC 52 / OSC 8 / OSC 7501 / kitty / iterm2 encoders from
//! `terminal-image.ts` + `program-status.ts` + `tui-alt-screen.ts`.
//!
//! Everything here is emit-only: the sequences are written to the terminal
//! and a non-supporting terminal ignores them (the documented v0 degrade
//! path — no pixel-perfect upstream selection/image model).
use std::io::{self, Write};

/// Upstream `ImageProtocol` (`terminal-image.ts`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageProtocol {
    Kitty,
    Iterm2,
}

/// Upstream `TerminalCapabilities`: which image protocol the terminal
/// speaks, whether it renders truecolor, and whether OSC 8 hyperlinks are
/// forwarded (upstream is conservative: unknown terminals get no OSC 8 —
/// it renders invisibly and the URL would disappear).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Caps {
    pub images: Option<ImageProtocol>,
    pub true_color: bool,
    pub hyperlinks: bool,
}

fn env(name: &str) -> String {
    std::env::var(name).unwrap_or_default().to_lowercase()
}

/// Upstream `detectCapabilities` (the env half; the tmux probe needs a
/// live terminal query and stays off — tmux runs get the conservative
/// default). The `PI_HYPERLINKS` / `PI_IMAGE_PROTOCOL` overrides are the
/// upstream escape hatches (and the PTY-test hooks).
pub fn detect() -> Caps {
    let mut caps = detect_from_env();
    // Upstream overrides (also the PTY-test hooks) — applied on every
    // detection path (upstream `detectCapabilities` applies them last,
    // after the tmux/screen branches).
    apply_overrides(&mut caps);
    caps
}

/// The environment detection (upstream `detectCapabilitiesFromEnvironment`).
fn detect_from_env() -> Caps {
    let term_program = env("TERM_PROGRAM");
    let term = env("TERM");
    let color_term = env("COLORTERM");
    let has_truecolor_hint =
        color_term == "truecolor" || color_term == "24bit" || term.ends_with("-direct");

    // tmux: image protocols unreliable, hyperlinks only when the client
    // forwards them (the upstream probe is a terminal query — v0 keeps the
    // conservative no-hyperlink default).
    if std::env::var("TMUX").is_ok() || term.starts_with("tmux") {
        return Caps {
            images: None,
            true_color: has_truecolor_hint,
            hyperlinks: false,
        };
    }
    // screen does not forward OSC 8.
    if term.starts_with("screen") {
        return Caps {
            images: None,
            true_color: has_truecolor_hint,
            hyperlinks: false,
        };
    }

    let kitty = std::env::var("KITTY_WINDOW_ID").is_ok()
        || term_program == "kitty"
        || term_program == "ghostty"
        || term.contains("ghostty")
        || std::env::var("GHOSTTY_RESOURCES_DIR").is_ok()
        || std::env::var("WEZTERM_PANE").is_ok()
        || term_program == "wezterm"
        || term_program == "warpterminal"
        || std::env::var("WARP_SESSION_ID").is_ok()
        || std::env::var("WARP_TERMINAL_SESSION_UUID").is_ok()
        // Herdr/Orca forward kitty graphics (upstream checks them before
        // the generic signals; v0 folds them in — same outcome).
        || term_program == "herdr"
        || (term_program == "orca" && env("ORCA_IMAGE_PROTOCOL") == "kitty");
    let iterm = std::env::var("ITERM_SESSION_ID").is_ok() || term_program == "iterm.app";
    let images = if kitty {
        Some(ImageProtocol::Kitty)
    } else if iterm {
        Some(ImageProtocol::Iterm2)
    } else {
        None
    };

    // Positively-detected hyperlink-capable terminals (upstream list);
    // everything else stays conservative (no OSC 8).
    let windows_console = cfg!(windows);
    let hyperlinks = kitty
        || iterm
        || std::env::var("WT_SESSION").is_ok()
        || term_program == "alacritty"
        || term.starts_with("alacritty")
        || std::env::var("ALACRITTY_WINDOW_ID").is_ok()
        || term_program == "vscode"
        || term_program == "zed"
        || (windows_console);
    let true_color = hyperlinks || has_truecolor_hint;

    Caps {
        images,
        true_color,
        hyperlinks,
    }
}

/// The upstream capability overrides (`PI_HYPERLINKS` /
/// `PI_IMAGE_PROTOCOL`), applied on every detection path.
fn apply_overrides(caps: &mut Caps) {
    if let Ok(v) = std::env::var("PI_HYPERLINKS") {
        match v.as_str() {
            "1" => caps.hyperlinks = true,
            "0" => caps.hyperlinks = false,
            _ => {}
        }
    }
    if let Ok(v) = std::env::var("PI_IMAGE_PROTOCOL") {
        caps.images = match v.to_lowercase().as_str() {
            "kitty" => Some(ImageProtocol::Kitty),
            "iterm2" => Some(ImageProtocol::Iterm2),
            "none" | "0" => None,
            _ => caps.images,
        };
    }
}

/// base64 (standard alphabet, `=` padding) — the repo hand-rolls this
/// everywhere (no base64 dependency); same table as `tools::b64`.
pub fn b64_encode(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let b0 = chunk[0];
        let b1 = *chunk.get(1).unwrap_or(&0);
        let b2 = *chunk.get(2).unwrap_or(&0);
        out.push(T[(b0 >> 2) as usize] as char);
        out.push(T[(((b0 & 3) << 4) | (b1 >> 4)) as usize] as char);
        out.push(if chunk.len() > 1 {
            T[(((b1 & 0xF) << 2) | (b2 >> 6)) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            T[(b2 & 0x3F) as usize] as char
        } else {
            '='
        });
    }
    out
}

/// Decoded size of a base64 string (the iterm2 `size=` parameter).
pub fn b64_decoded_len(b64: &str) -> usize {
    let pad = b64.chars().rev().take_while(|&c| c == '=').count();
    (b64.len() / 4) * 3 - pad
}

/// Upstream `tui-alt-screen.ts` clipboard write: OSC 52 to the clipboard
/// selection (`\x1b]52;c;<base64>\x07`). Terminals without clipboard
/// passthrough ignore it (the documented v0 degrade path).
pub fn osc52_copy(text: &str) -> String {
    format!("\x1b]52;c;{}\x07", b64_encode(text.as_bytes()))
}

/// Upstream `program-status.ts` (`formatProgramStatus`): the OSC 7501
/// program status (idle/working/blocked/done/error). `msg` is omitted in
/// v0 (the status bar carries the text).
pub fn program_status(state: &str) -> String {
    format!("\x1b]7501;state={state}:app=pi-rust\x1b\\")
}

/// Upstream `encodeKitty` (chunked transmission, `a=T,f=100,q=2`).
pub fn encode_kitty(base64_data: &str) -> String {
    const CHUNK_SIZE: usize = 4096;
    let params = "a=T,f=100,q=2";
    if base64_data.len() <= CHUNK_SIZE {
        return format!("\x1b_G{params};{base64_data}\x1b\\");
    }
    let mut out = String::new();
    let chunks: Vec<&str> = base64_data
        .as_bytes()
        .chunks(CHUNK_SIZE)
        .map(|c| std::str::from_utf8(c).unwrap_or_default())
        .collect();
    let last = chunks.len() - 1;
    for (i, chunk) in chunks.iter().enumerate() {
        if i == 0 {
            out.push_str(&format!("\x1b_G{params},m=1;{chunk}\x1b\\"));
        } else if i == last {
            out.push_str(&format!("\x1b_Gm=0;{chunk}\x1b\\"));
        } else {
            out.push_str(&format!("\x1b_Gm=1;{chunk}\x1b\\"));
        }
    }
    out
}

/// Upstream `encodeITerm2` (`inline=1` + the decoded byte size).
pub fn encode_iterm2(base64_data: &str) -> String {
    let size = b64_decoded_len(base64_data);
    format!("\x1b]1337;File=inline=1;size={size}:{}\x07", base64_data)
}

/// Upstream `wrapWithHyperlink` (`terminal-image.ts`): OSC 8 around the
/// text. Terminals without OSC 8 show just the text (ignored sequences).
pub fn osc8_link(text: &str, url: &str) -> String {
    format!("\x1b]8;;{url}\x1b\\{text}\x1b]8;;\x1b\\")
}

// ---------------------------------------------------------------------------
// LinkWriter: OSC 8 wrapping of the ratatui frame stream
// ---------------------------------------------------------------------------

/// Is `b` a URI/path token character (RFC 3986 unreserved+reserved, minus
/// the characters that terminate a token in rendered text)?
fn token_char(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'-' | b'.'
                | b'_'
                | b'~'
                | b':'
                | b'/'
                | b'?'
                | b'#'
                | b'['
                | b']'
                | b'@'
                | b'!'
                | b'$'
                | b'&'
                | b'\''
                | b'('
                | b')'
                | b'*'
                | b'+'
                | b','
                | b';'
                | b'='
                | b'%'
        )
}

/// Can a path token start here? (The byte before a `/` must be a token
/// boundary — otherwise `/model`-style prose slashes would link.)
fn boundary_before(b: Option<u8>) -> bool {
    match b {
        None => true,
        Some(b) => {
            matches!(
                b,
                b' ' | b'\t'
                    | b'\r'
                    | b'\n'
                    | b'"'
                    | b'\''
                    | b'('
                    | b'['
                    | b'{'
                    | b'<'
                    | b'='
                    | b','
                    | b';'
                    | b'|'
            ) || !token_char(b)
        }
    }
}

/// Mark the bytes that are part of an escape sequence (CSI / OSC / APC /
/// DCS / other ESC sequences). Escape sequences are zero-width to token
/// scanning (they write no cells) and break token runs: ratatui writes the
/// frame cell-by-cell with `MoveTo`/style escapes interleaved, and a token
/// never spans an escape boundary (the v0 limitation: a URL split across
/// frames by the frame-tail resets is not linked — within-frame runs are).
fn escape_mask(buf: &[u8]) -> Vec<bool> {
    let mut mask = vec![false; buf.len()];
    let mut i = 0;
    while i < buf.len() {
        if buf[i] == 0x1b && i + 1 < buf.len() {
            let mut j = i + 1;
            match buf[i + 1] {
                // CSI: until a final byte (0x40..=0x7E). The scan starts
                // at i+2 — from i+1 it would self-match the '[' itself
                // (0x5B is in the final-byte range) and mask only ESC+'[',
                // leaking the parameter bytes ("2;13H") as token material
                // (bug round 1 #4a).
                b'[' => {
                    j += 1;
                    while j < buf.len() && !(0x40..=0x7E).contains(&buf[j]) {
                        j += 1;
                    }
                    if j < buf.len() {
                        j += 1;
                    }
                }
                // OSC / DCS / APC / PM: until BEL or ST (ESC \\).
                b']' | b'P' | b'X' | b'^' | b'_' => {
                    while j < buf.len() {
                        if buf[j] == 0x07 {
                            j += 1;
                            break;
                        }
                        if buf[j] == 0x1b && j + 1 < buf.len() && buf[j + 1] == b'\\' {
                            j += 2;
                            break;
                        }
                        j += 1;
                    }
                }
                // ESC + one byte.
                _ => j += 1,
            }
            mask[i..j.min(buf.len())].fill(true);
            i = j;
        } else {
            i += 1;
        }
    }
    mask
}

/// The longest suffix of `pending` that could still grow into a URL/path
/// token (held back until the next write decides). A trailing INCOMPLETE
/// escape sequence is held back from its ESC first (bug round 2 #1 —
/// see [`trailing_escape_incomplete`]); otherwise trailing escape bytes
/// are skipped and the run never crosses an escape boundary. Any
/// trailing run of token characters that starts with `h` (a possible
/// `http(s)://` scheme) or with `/` at a token boundary (a possible
/// absolute path) is held — it ends when a non-token byte arrives or at
/// `flush`.
fn holdback(pending: &[u8], mask: &[bool], last_before: Option<u8>) -> usize {
    let n = pending.len();
    if n == 0 {
        return 0;
    }
    // Skip the trailing escape bytes.
    let mut i = n;
    while i > 0 && mask[i - 1] {
        i -= 1;
    }
    // Bug round 2 #1: a trailing INCOMPLETE escape must not be released.
    // crossterm's write_command_ansi forwards every fmt::Write fragment
    // as a separate io write (its Adapter, command.rs), and `write!`
    // with args emits one write_str per literal/arg fragment —
    // MoveTo(22,1) arrives as 5 writes ("\x1b[", "22", ";", "1", "H"),
    // every SGR ends with a bare "m". Releasing the fragments
    // individually left last_byte the escape's last plain fragment
    // ('H'/'m' — token chars), so a following '/'-token failed
    // boundary_before and was neither held nor linked (the
    // mask[cut-1]→None rule only fires when a WHOLE escape lands in
    // one write — never via ratatui-crossterm). Held from its ESC, the
    // sequence accumulates whole and the release lands on the masked
    // tail → last_byte None as designed. The token run BEFORE the
    // incomplete escape rides along: the escape terminates the run, and
    // wrap() links a run only when its terminator is inside the
    // released buffer.
    if i < n && trailing_escape_incomplete(pending, i) {
        let mut start = i;
        while start > 0 && token_char(pending[start - 1]) && !mask[start - 1] {
            start -= 1;
        }
        return n - start;
    }
    // Walk back over token characters (never crossing an escape byte).
    let mut start = i;
    while start > 0 && token_char(pending[start - 1]) && !mask[start - 1] {
        start -= 1;
    }
    if start == i {
        return 0; // the trailing run is not token material — nothing to hold
    }
    // The boundary context for a `/` run: the byte before it — an escape
    // immediately before resets the context (a MoveTo/SGR jumps the
    // cursor — the run starts fresh), not the pre-escape byte; with the
    // run at the buffer start, the context is the last released byte.
    let before = if start == 0 {
        last_before
    } else if mask[start - 1] {
        None
    } else {
        Some(pending[start - 1])
    };
    let first = pending[start];
    if first == b'h' || (first == b'/' && boundary_before(before)) {
        return n - start;
    }
    0
}

/// Does `pending` end inside an INCOMPLETE escape sequence? `s` is the
/// start of the trailing masked region (the caller skipped the trailing
/// masked bytes, so `pending[s..]` is that region). escape_mask masks an
/// unterminated sequence to the buffer end, so the region is incomplete
/// exactly when its LAST sequence never reached a terminator. Adjacent
/// escapes form one region; the last sequence starts at the last ESC in
/// it that is not an ST terminator (ESC `\` inside OSC/DCS/APC/PM).
fn trailing_escape_incomplete(pending: &[u8], s: usize) -> bool {
    let n = pending.len();
    let mut last = s;
    for p in s..n {
        if pending[p] == 0x1b && pending.get(p + 1) != Some(&b'\\') {
            last = p;
        }
    }
    // The termination rules mirror escape_mask.
    match pending.get(last + 1) {
        // CSI: terminated by a final byte (0x40..=0x7E); the scan
        // starts at last+2 — from last+1 the '[' itself would match.
        Some(b'[') => {
            let mut j = last + 2;
            while j < n && !(0x40..=0x7E).contains(&pending[j]) {
                j += 1;
            }
            j >= n
        }
        // OSC/DCS/APC/PM: terminated by BEL or ST (ESC `\`).
        Some(b']') | Some(b'P') | Some(b'X') | Some(b'^') | Some(b'_') => {
            let mut j = last + 2;
            while j < n {
                if pending[j] == 0x07 || (pending[j] == 0x1b && pending.get(j + 1) == Some(&b'\\'))
                {
                    return false;
                }
                j += 1;
            }
            true
        }
        // ESC + one byte — always complete. (A lone trailing ESC is
        // never masked, so `None` cannot be reached here.)
        Some(_) => false,
        None => false,
    }
}

/// Wraps `http(s)://` URLs and absolute paths in the ratatui frame stream
/// with OSC 8 hyperlinks (upstream parity: transcript URLs/paths become
/// clickable). Inactive when the terminal has no hyperlink support (the
/// writer then passes every write straight through).
///
/// ratatui-crossterm writes the frame cell-by-cell, so a token can span
/// several `write` calls: the writer buffers, wraps complete tokens
/// (terminated by a non-token byte) and holds back a trailing partial
/// token; [`Write::flush`] (called by `Terminal::draw` every frame)
/// releases everything, treating the frame end as a token terminator.
pub struct LinkWriter<W: Write> {
    inner: W,
    enabled: bool,
    pending: Vec<u8>,
    /// The last byte written to the stream before `pending` (the token
    /// boundary context for a `/` at the start of `pending`).
    last_byte: Option<u8>,
}

impl<W: Write> LinkWriter<W> {
    pub fn new(inner: W, enabled: bool) -> Self {
        Self {
            inner,
            enabled,
            pending: Vec::new(),
            last_byte: None,
        }
    }

    /// Wrap complete tokens in `buf` (escape-marked bytes are copied
    /// through and break token runs; `eof` treats the end of `buf` as a
    /// token terminator). `init_prev` is the stream byte before `buf`
    /// (the boundary context for a token starting at 0). Returns the
    /// bytes to release.
    fn wrap(&self, buf: &[u8], mask: &[bool], init_prev: Option<u8>, eof: bool) -> Vec<u8> {
        let mut out = Vec::with_capacity(buf.len());
        let mut i = 0;
        let mut prev: Option<u8> = init_prev;
        while i < buf.len() {
            if mask[i] {
                // An escape sequence: copied through; it starts a fresh
                // boundary context (a MoveTo means a new screen position).
                out.push(buf[i]);
                prev = None;
                i += 1;
                continue;
            }
            let starts_url = buf[i..].starts_with(b"http://") || buf[i..].starts_with(b"https://");
            let mut end = i;
            while end < buf.len() && token_char(buf[end]) && !mask[end] {
                end += 1;
            }
            let starts_path = buf[i] == b'/'
                && boundary_before(prev)
                && buf[i + 1..end]
                    .iter()
                    .enumerate()
                    .any(|(k, &b)| b == b'/' && !mask[i + 1 + k]);
            if (starts_url || starts_path) && end > i {
                let complete = end < buf.len() || eof;
                if complete {
                    let text = &buf[i..end];
                    let url = if starts_url {
                        String::from_utf8_lossy(text).to_string()
                    } else {
                        format!("file://{}", String::from_utf8_lossy(text))
                    };
                    out.extend_from_slice(
                        &osc8_link(&String::from_utf8_lossy(text), &url).into_bytes(),
                    );
                    prev = buf.get(end).copied();
                    i = end;
                    continue;
                }
                // Incomplete at the buffer end: holdback cuts these before
                // `wrap` runs; the plain push is the belt-and-braces path.
            }
            out.push(buf[i]);
            prev = Some(buf[i]);
            i += 1;
        }
        out
    }
}

impl<W: Write> Write for LinkWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if !self.enabled {
            return self.inner.write(buf);
        }
        self.pending.extend_from_slice(buf);
        let mask = escape_mask(&self.pending);
        let cut = self.pending.len() - holdback(&self.pending, &mask, self.last_byte);
        let (ready, rest) = self.pending.split_at(cut);
        let wrapped = self.wrap(ready, &mask[..cut], self.last_byte, false);
        self.inner.write_all(&wrapped)?;
        // The boundary context for the next write comes from the RELEASED
        // bytes (bug round 1 #4b): a released escape tail leaves no context
        // (a MoveTo/SGR jumps the cursor — the next byte starts a fresh
        // run, so a leading '/' counts as a boundary); while bytes stay
        // held back, last_byte keeps the context they established. (The old
        // context came from the raw write buffer — after every MoveTo it
        // was 'H', a token char, so '/'-tokens were neither held nor
        // linked.) Bug round 2 #1: this only works when the escape lands in
        // ONE write — crossterm delivers it fragment-by-fragment, so a
        // trailing INCOMPLETE escape is held back from its ESC (see
        // `holdback`) and the fragments never reach the release path.
        if cut > 0 {
            self.last_byte = if mask[cut - 1] {
                None
            } else {
                Some(ready[cut - 1])
            };
        }
        self.pending = rest.to_vec();
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if !self.enabled {
            return self.inner.flush();
        }
        if !self.pending.is_empty() {
            let mask = escape_mask(&self.pending);
            let wrapped = self.wrap(&self.pending, &mask, self.last_byte, true);
            self.inner.write_all(&wrapped)?;
            self.pending.clear();
        }
        self.inner.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detect_reads_the_upstream_env_signals() {
        // The PTY tests drive these overrides; the plain detect() must not
        // crash and must agree with the env it sees.
        let caps = detect();
        if std::env::var("KITTY_WINDOW_ID").is_ok() {
            assert_eq!(caps.images, Some(ImageProtocol::Kitty));
        }
    }

    #[test]
    fn overrides_apply_on_every_detection_path() {
        // The tmux/screen branches return early — the upstream overrides
        // still apply (upstream `detectCapabilities` applies them last).
        // (The dev/CI shell runs under tmux: this is the real shape.)
        let mut caps = Caps {
            images: None,
            true_color: false,
            hyperlinks: false,
        };
        // Simulate the override block directly (the env vars belong to the
        // test process — the PTY harness sets its own).
        std::env::set_var("PI_HYPERLINKS", "1");
        std::env::set_var("PI_IMAGE_PROTOCOL", "kitty");
        apply_overrides(&mut caps);
        assert!(caps.hyperlinks);
        assert_eq!(caps.images, Some(ImageProtocol::Kitty));
        std::env::remove_var("PI_HYPERLINKS");
        std::env::remove_var("PI_IMAGE_PROTOCOL");
    }

    #[test]
    fn b64_roundtrip_and_size() {
        assert_eq!(b64_encode(b""), "");
        assert_eq!(b64_encode(b"f"), "Zg==");
        assert_eq!(b64_encode(b"fo"), "Zm8=");
        assert_eq!(b64_encode(b"foo"), "Zm9v");
        assert_eq!(b64_encode(b"foob"), "Zm9vYg==");
        assert_eq!(b64_decoded_len("Zg=="), 1);
        assert_eq!(b64_decoded_len("Zm9v"), 3);
        assert_eq!(b64_decoded_len("Zg=="), 1);
    }

    #[test]
    fn osc_encoders_match_upstream_shapes() {
        assert_eq!(osc52_copy("hi"), "\x1b]52;c;aGk=\x07");
        assert_eq!(
            program_status("working"),
            "\x1b]7501;state=working:app=pi-rust\x1b\\"
        );
        assert_eq!(encode_kitty("QUJD"), "\x1b_Ga=T,f=100,q=2;QUJD\x1b\\");
        assert_eq!(
            encode_iterm2("QUJD"),
            "\x1b]1337;File=inline=1;size=3:QUJD\x07"
        );
        assert_eq!(
            osc8_link("x", "http://a"),
            "\x1b]8;;http://a\x1b\\x\x1b]8;;\x1b\\"
        );
        // Chunked kitty transmission (upstream m=1/m=0 framing): 10000
        // chars → 3 chunks (first + middle m=1, last m=0).
        let big = "Q".repeat(10000);
        let enc = encode_kitty(&big);
        assert!(enc.starts_with("\x1b_Ga=T,f=100,q=2,m=1;"));
        assert!(enc.contains("\x1b_Gm=1;"));
        assert!(enc.contains("\x1b_Gm=0;"));
        // The chunks reassemble to the original payload.
        let payload: String = enc
            .match_indices("\x1b_G")
            .map(|(i, _)| {
                let rest = &enc[i + 2..];
                let semi = rest.find(';').unwrap();
                let st = rest[semi + 1..].find("\x1b\\").unwrap();
                &rest[semi + 1..semi + 1 + st]
            })
            .collect();
        assert_eq!(payload, big);
    }

    #[test]
    fn link_writer_wraps_urls_and_paths() {
        let mut w = LinkWriter::new(Vec::new(), true);
        w.write_all(b"see https://example.com/x now").unwrap();
        w.flush().unwrap();
        let out = String::from_utf8(w.inner).unwrap();
        assert!(
            out.contains(
                "\x1b]8;;https://example.com/x\x1b\\https://example.com/x\x1b]8;;\x1b\\ now"
            ),
            "{out:?}"
        );

        // Absolute paths link as file:// URIs; prose slashes do not.
        let mut w = LinkWriter::new(Vec::new(), true);
        w.write_all(b"path /home/u/f.rs and /model stay").unwrap();
        w.flush().unwrap();
        let out = String::from_utf8(w.inner).unwrap();
        assert!(out.contains("file:///home/u/f.rs\x1b\\"));
        assert!(!out.contains("file:///model"));

        // A token split across writes (ratatui writes cell-by-cell) still
        // wraps once complete.
        let mut w = LinkWriter::new(Vec::new(), true);
        w.write_all(b"https://exa").unwrap();
        w.write_all(b"mple.com now").unwrap();
        w.flush().unwrap();
        let out = String::from_utf8(w.inner).unwrap();
        assert!(
            out.contains("\x1b]8;;https://example.com\x1b\\https://example.com\x1b]8;;\x1b\\ now"),
            "{out:?}"
        );
    }

    #[test]
    fn link_writer_disabled_is_transparent() {
        let mut w = LinkWriter::new(Vec::new(), false);
        w.write_all(b"https://example.com/x").unwrap();
        w.flush().unwrap();
        assert_eq!(String::from_utf8(w.inner).unwrap(), "https://example.com/x");
    }

    #[test]
    fn link_writer_survives_interleaved_escape_sequences() {
        // The ratatui frame shape: MoveTo escapes around the runs, and a
        // token never spans an escape boundary (the v0 limitation).
        let mut w = LinkWriter::new(Vec::new(), true);
        w.write_all(b"\x1b[2;13H").unwrap();
        w.write_all(b"https://example.com/page").unwrap();
        w.write_all(b"\x1b[2;38H").unwrap();
        w.write_all(b"now").unwrap();
        w.flush().unwrap();
        let out = String::from_utf8(w.inner).unwrap();
        assert!(
            out.contains(
                "\x1b]8;;https://example.com/page\x1b\\https://example.com/page\x1b]8;;\x1b\\"
            ),
            "{out:?}"
        );
        // The escapes pass through untouched.
        assert!(out.contains("\x1b[2;13H") && out.contains("\x1b[2;38H"));

        // A kitty APC transmission passes through without its base64 being
        // scanned.
        let mut w = LinkWriter::new(Vec::new(), true);
        let kitty = encode_kitty("aHR0cDovL2V2aWw="); // base64 of "http://evil"
        w.write_all(kitty.as_bytes()).unwrap();
        w.flush().unwrap();
        let out = String::from_utf8(w.inner).unwrap();
        assert_eq!(out, kitty);
    }

    #[test]
    fn escape_mask_covers_whole_csi_sequences() {
        // Bug round 1 #4a: the final-byte scan started at the '[' itself
        // (0x5B is in 0x40..=0x7E) → self-match → only ESC+'[' got masked
        // and the parameter bytes leaked as token material.
        assert!(escape_mask(b"\x1b[2;13H").iter().all(|&m| m));
        let mask = escape_mask(b"ab\x1b[?25lcd");
        assert_eq!(&mask[..2], &[false, false]);
        assert!(mask[2..8].iter().all(|&m| m)); // ESC [ ? 2 5 l
        assert_eq!(&mask[8..], &[false, false]);
        // An unterminated CSI at the buffer end masks to the end.
        let mask = escape_mask(b"x\x1b[1");
        assert!(!mask[0]);
        assert!(mask[1..].iter().all(|&m| m));
    }

    #[test]
    fn link_writer_links_paths_in_the_frame_shape() {
        // Bug round 1 #4b: last_byte came from the raw write buffer —
        // after every MoveTo it was 'H' (a token char) → boundary_before
        // failed → '/'-tokens were neither held nor linked. Bug round 2
        // #1: the round-1 fix (last_byte from the RELEASED bytes) only
        // works when a WHOLE escape lands in one write — crossterm's
        // write_command_ansi forwards every fmt fragment as a separate
        // io write, so MoveTo arrives as "\x1b[", "22", ";", "1", "H"
        // and every SGR ends with a bare "m": the fragments were released
        // individually, last_byte became 'H'/'m', and transcript paths
        // stayed unlinked. This test replays the REAL crossterm
        // serialization through LinkWriter at exactly that granularity
        // (every write_str fragment = one write — the Adapter in
        // crossterm's command.rs), so it cannot pass on a granularity
        // the app never produces.
        struct Feeder<'a>(&'a mut LinkWriter<Vec<u8>>);
        impl std::fmt::Write for Feeder<'_> {
            fn write_str(&mut self, s: &str) -> std::fmt::Result {
                self.0.write_all(s.as_bytes()).map_err(|_| std::fmt::Error)
            }
        }
        use crossterm::cursor::MoveTo;
        use crossterm::style::{Color, Print, SetForegroundColor};
        use crossterm::Command as _;

        let mut w = LinkWriter::new(Vec::new(), true);
        {
            let mut f = Feeder(&mut w);
            // The ratatui-crossterm frame shape: one MoveTo + one Print
            // per cell, SGR escapes around the runs.
            MoveTo(0, 21).write_ansi(&mut f).unwrap(); // "\x1b[22;1H" — 5 writes
            SetForegroundColor(Color::Reset).write_ansi(&mut f).unwrap(); // ends with a bare "m" write
            for c in "/etc/hosts".chars() {
                Print(c).write_ansi(&mut f).unwrap(); // cell-by-cell
            }
            MoveTo(0, 22).write_ansi(&mut f).unwrap();
            for c in "x /model stay".chars() {
                Print(c).write_ansi(&mut f).unwrap();
            }
        }
        w.flush().unwrap();
        let out = String::from_utf8(w.inner).unwrap();
        assert!(
            out.contains("\x1b]8;;file:///etc/hosts\x1b\\"),
            "transcript path unlinked at the real crossterm granularity: {out:?}"
        );
        // The escapes pass through untouched.
        assert!(
            out.contains("\x1b[22;1H") && out.contains("\x1b[23;1H"),
            "{out:?}"
        );
        // Prose slashes still don't link: a single-segment "/model" has
        // no second '/' — the path shape requires one.
        assert!(!out.contains("file:///model"), "{out:?}");
    }
}

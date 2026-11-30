//! The dangerous-command patterns — a hand-rolled port of the original
//! `permission-gate.ts`'s three regexes (case-insensitive JS):
//!
//! - `/\brm\s+(-rf?|--recursive)/i`
//! - `/\bsudo\b/i`
//! - `/\b(chmod|chown)\b.*777/i`
//!
//! The pattern set is FIXED, so a small per-character matcher is the
//! whole port (no `regex` dependency — the house rule, and the
//! semantics below are the JS ones exactly):
//!
//! - `\b` = a position between a word char (`[A-Za-z0-9_]` — JS `\w`)
//!   and a non-word char (the string edges count as non-word);
//! - `\s` = the ECMAScript whitespace set (25 code points);
//! - `.` (in `.*`) matches any char EXCEPT the line terminators
//!   (LF, CR, LS, PS) — so the `777` must sit on the same line;
//! - the `i` flag = ASCII case-insensitive literal matching (the
//!   literals are ASCII; JS Unicode simple case-folding differs only
//!   for non-ASCII look-alikes, which a bash command string does not
//!   exercise here).

/// The ECMAScript `\s` set.
fn is_ws(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{0B}' | '\u{0C}' | '\r' | ' ' | '\u{00A0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200A}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{3000}'
                | '\u{FEFF}'
    )
}

/// The JS line terminators (what `.` does NOT match).
fn is_line_term(c: char) -> bool {
    matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}')
}

fn is_word(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

fn boundary_before(chars: &[char], i: usize) -> bool {
    i == 0 || !is_word(chars[i - 1])
}

fn boundary_after(chars: &[char], i: usize) -> bool {
    i >= chars.len() || !is_word(chars[i])
}

/// ASCII case-insensitive prefix match of `lit` at `chars[i..]`.
fn starts_ci(chars: &[char], i: usize, lit: &str) -> bool {
    i + lit.len() <= chars.len()
        && chars[i..]
            .iter()
            .zip(lit.chars())
            .all(|(a, b)| a.to_ascii_lowercase() == b)
}

/// `/\brm\s+(-rf?|--recursive)/i` — `rm` as a whole word, one or more
/// whitespace, then the `-r`/`-rf` flag (`-rf?`: the `f` is optional,
/// so `rm -ri x` matches too) or `--recursive`.
fn rm_rf(chars: &[char]) -> bool {
    for i in 0..chars.len() {
        if !boundary_before(chars, i) || !starts_ci(chars, i, "rm") {
            continue;
        }
        let mut j = i + 2;
        while j < chars.len() && is_ws(chars[j]) {
            j += 1;
        }
        // `\s+`: at least one whitespace between `rm` and the flag.
        if j == i + 2 {
            continue;
        }
        if starts_ci(chars, j, "-r") || starts_ci(chars, j, "--recursive") {
            return true;
        }
    }
    false
}

/// `/\bsudo\b/i` — `sudo` as a whole word.
fn sudo(chars: &[char]) -> bool {
    for i in 0..chars.len() {
        if !boundary_before(chars, i) || !starts_ci(chars, i, "sudo") {
            continue;
        }
        if boundary_after(chars, i + 4) {
            return true;
        }
    }
    false
}

/// `/\b(chmod|chown)\b.*777/i` — a whole-word `chmod`/`chown` with
/// `777` anywhere LATER ON THE SAME LINE (JS `.` does not match the
/// line terminators, so `chmod 666\n777` does not match).
fn chmod_777(chars: &[char]) -> bool {
    for i in 0..chars.len() {
        if !boundary_before(chars, i) {
            continue;
        }
        if !starts_ci(chars, i, "chmod") && !starts_ci(chars, i, "chown") {
            continue;
        }
        let k = i + 5;
        if !boundary_after(chars, k) {
            continue;
        }
        let mut m = k;
        while m < chars.len() {
            if is_line_term(chars[m]) {
                break;
            }
            if starts_ci(chars, m, "777") {
                return true;
            }
            m += 1;
        }
    }
    false
}

/// The original's `isDangerous`: any of the three patterns matches the
/// command string.
pub(super) fn is_dangerous(command: &str) -> bool {
    let chars: Vec<char> = command.chars().collect();
    rm_rf(&chars) || sudo(&chars) || chmod_777(&chars)
}

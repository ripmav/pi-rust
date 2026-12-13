//! E5S10: file-path completion in the editor (the `tui.input.tab`
//! binding, upstream `autocomplete.ts` semantics: complete the path token
//! under the cursor from its directory, repeated Tab cycles the candidates).
//!
//! v0 slice: no suggestion popup (the candidates land in the editor text;
//! the cycle state keeps the list), no `@file` attachment completion and
//! no quoted-token handling — the bare path token only.

/// The path-token characters (upstream `extractPathPrefix` alphabet,
/// minus the `@` attachment prefix).
fn is_path_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '/' | '-' | '~')
}

/// The path token ending at the cursor on the current input line, as
/// (byte offset of the token start in `input`, the token text). The
/// cursor is (line, col) with col in chars — the existing editor cursor
/// convention.
pub fn token_at(input: &str, cursor: (usize, usize)) -> Option<(usize, String)> {
    let (line_idx, col) = cursor;
    let mut line_start = 0usize;
    let mut line = "";
    for (i, l) in input.split('\n').enumerate() {
        if i == line_idx {
            line = l;
            break;
        }
        line_start += l.len() + 1;
    }
    if line.is_empty() {
        return None;
    }
    // The chars before the cursor on the line.
    let before: String = line.chars().take(col).collect();
    let tail: Vec<char> = before
        .chars()
        .rev()
        .take_while(|&c| is_path_char(c))
        .collect();
    if tail.is_empty() {
        return None;
    }
    let token: String = tail.into_iter().rev().collect();
    // The token sits at the END of `before` and path chars are ASCII-only,
    // so the token start is a BYTE offset: before.len() - token.len().
    // Char counts would undershoot by the multibyte bytes before the token
    // (the old offset made apply()'s replace_range panic mid-character or
    // splice the input).
    Some((line_start + (before.len() - token.len()), token))
}

/// Resolve a `~`/`~/`-prefixed token against $HOME (the E5S21
/// `expand_tilde` semantics).
fn expand_home(token: &str) -> String {
    if token == "~" {
        return std::env::var("HOME").unwrap_or_else(|_| "~".into());
    }
    if let Some(rest) = token.strip_prefix("~/") {
        if let Ok(h) = std::env::var("HOME") {
            return format!("{h}/{rest}");
        }
    }
    token.to_string()
}

/// The completion candidates for a token: the directory entries of the
/// token's parent directory (cwd-relative for bare tokens) whose basename
/// starts with the token's last segment, sorted, directories carrying a
/// trailing `/`. Dotfiles only match a dot-prefixed prefix. Every candidate
/// carries the typed directory prefix ("src/tui/m" → "src/tui/mod.rs",
/// "~/Do" → "~/Documents/"), so applying one completes the full path —
/// except a token whose directory part is empty ("/" or "/x" lists the
/// cwd): it carries no prefix, so it completes cwd-relative, not
/// root-absolute.
pub fn candidates(token: &str, cwd: &str) -> Vec<String> {
    let expanded = expand_home(token);
    let (dir_part, base) = match expanded.rfind('/') {
        Some(i) => (&expanded[..i], &expanded[i + 1..]),
        None => (cwd, expanded.as_str()),
    };
    // A token with no separator completes inside the cwd; a relative
    // token's directory resolves against the cwd (absolute stays).
    let dir = {
        let p = std::path::PathBuf::from(dir_part);
        if p.is_absolute() {
            p
        } else if token.contains('/') || token.starts_with('~') {
            std::path::Path::new(cwd).join(p)
        } else {
            std::path::PathBuf::from(cwd)
        }
    };
    let read = match std::fs::read_dir(&dir) {
        Ok(r) => r,
        Err(_) => return Vec::new(),
    };
    let mut out: Vec<(String, bool)> = Vec::new();
    for entry in read.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.starts_with(base) {
            continue;
        }
        if name.starts_with('.') && !base.starts_with('.') {
            continue;
        }
        let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
        out.push((name, is_dir));
    }
    out.sort();
    // The typed directory prefix rides along with every candidate —
    // apply() replaces the WHOLE token, so a basename-only candidate
    // would drop the prefix ("cat src/tui/m" → "cat mod.rs"). But a
    // token whose dir_part is empty ("/" or "/x") lists the CWD via the
    // fallback above — carrying the "/" prefix there completed
    // root-absolute paths ("cat /" + Tab → "cat /apple.txt", bug round
    // 2 #2), so the prefix rides only when a typed directory resolved.
    let prefix = if dir_part.is_empty() {
        ""
    } else {
        match token.rfind('/') {
            Some(i) => &token[..=i],
            None => "",
        }
    };
    out.into_iter()
        .map(|(name, is_dir)| {
            let name = if is_dir { format!("{name}/") } else { name };
            format!("{prefix}{name}")
        })
        .collect()
}

/// Replace the token at `token_start` (byte offset, len = the old token's
/// byte len) with the candidate; the cursor lands after it.
pub fn apply(
    input: &mut String,
    cursor: &mut (usize, usize),
    token_start: usize,
    old_token: &str,
    candidate: &str,
) {
    let end = token_start + old_token.len();
    input.replace_range(token_start..end, candidate);
    cursor.1 = cursor.1.saturating_sub(old_token.chars().count()) + candidate.chars().count();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_at_extracts_the_path_token_under_the_cursor() {
        let input = "see src/tui/mod.rs end";
        // Cursor after "src/tui/mod.rs" (col 18).
        assert_eq!(token_at(input, (0, 18)), Some((4, "src/tui/mod.rs".into())));
        // Mid-token: only the part before the cursor ("src/tui" ends at col 11).
        assert_eq!(token_at(input, (0, 11)), Some((4, "src/tui".into())));
        // After the space (col 4): no token.
        assert_eq!(token_at(input, (0, 4)), None);
        // Empty input line.
        assert_eq!(token_at("", (0, 0)), None);
        // Second line ("two/three" starts at byte 4 of the input).
        let input = "one\ntwo/three";
        assert_eq!(token_at(input, (1, 9)), Some((4, "two/three".into())));
    }

    #[test]
    fn candidates_list_the_directory_with_cycling_order() {
        let dir = std::env::temp_dir().join(format!("pi-rust-completion-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("apple.txt"), "").unwrap();
        std::fs::write(dir.join("apricot.txt"), "").unwrap();
        std::fs::write(dir.join("beta.txt"), "").unwrap();
        let cwd = dir.to_string_lossy();
        assert_eq!(candidates("ap", &cwd), vec!["apple.txt", "apricot.txt"]);
        assert_eq!(
            candidates("", &cwd),
            vec!["apple.txt", "apricot.txt", "beta.txt", "sub/"]
        );
        assert_eq!(candidates("zz", &cwd), Vec::<String>::new());
        // A subdirectory completes inside it — with the typed prefix.
        std::fs::write(dir.join("sub/x.md"), "").unwrap();
        assert_eq!(candidates("sub/", &cwd), vec!["sub/x.md"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn token_at_offsets_are_bytes_after_multibyte_text() {
        // Bug round 1 #1: the token start was computed in CHARS and used
        // as a BYTE offset — with multibyte text before the token the
        // offset undershot and apply()'s replace_range panicked (terminal
        // left in raw mode) or silently corrupted the input.
        let input = "日本語 ap";
        assert_eq!(token_at(input, (0, 6)), Some((10, "ap".into())));
        let mut s = input.to_string();
        let mut cursor = (0usize, 6usize);
        apply(&mut s, &mut cursor, 10, "ap", "apple.txt");
        assert_eq!(s, "日本語 apple.txt");
        assert_eq!(cursor, (0, 13));
        // The corruption probe: "café ap" + Tab must not splice into
        // "caféapple.txtp".
        let mut s = "café ap".to_string();
        let mut cursor = (0usize, 7usize);
        let (start, token) = token_at(&s, (0, 7)).unwrap();
        assert_eq!((start, token.as_str()), (6, "ap"));
        apply(&mut s, &mut cursor, start, &token, "apple.txt");
        assert_eq!(s, "café apple.txt");
        assert_eq!(cursor, (0, 14));
    }

    #[test]
    fn candidates_carry_the_typed_directory_prefix() {
        // Bug round 1 #3: basenames-only candidates dropped the typed
        // directory prefix — "cat src/tui/m" + Tab completed to
        // "cat mod.rs" (and "~/Do" lost the tilde/home context).
        let dir =
            std::env::temp_dir().join(format!("pi-rust-completion-nested-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src").join("tui")).unwrap();
        std::fs::write(dir.join("src").join("tui").join("mod.rs"), "").unwrap();
        std::fs::write(dir.join("src").join("tui").join("main.rs"), "").unwrap();
        let cwd = dir.to_string_lossy();
        assert_eq!(candidates("src/tui/mo", &cwd), vec!["src/tui/mod.rs"]);
        assert_eq!(
            candidates("src/tui/", &cwd),
            vec!["src/tui/main.rs", "src/tui/mod.rs"]
        );
        // A bare token has no prefix to carry.
        std::fs::write(dir.join("beta.txt"), "").unwrap();
        assert_eq!(candidates("be", &cwd), vec!["beta.txt"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn candidates_bare_slash_completes_cwd_relative() {
        // Bug round 2 #2: the prefix fix attached the token's "/" to
        // every candidate — token "/" lists the cwd (empty dir_part
        // fallback) but completed "/apple.txt" (absolute-from-root)
        // instead of the cwd-relative "apple.txt".
        let dir =
            std::env::temp_dir().join(format!("pi-rust-completion-slash-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("apple.txt"), "").unwrap();
        std::fs::write(dir.join("beta.txt"), "").unwrap();
        let cwd = dir.to_string_lossy();
        assert_eq!(candidates("/", &cwd), vec!["apple.txt", "beta.txt", "sub/"]);
        // A leading-slash token without a second separator shares the
        // empty dir_part — same cwd-relative completion.
        assert_eq!(candidates("/b", &cwd), vec!["beta.txt"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn apply_replaces_the_token_and_moves_the_cursor() {
        let mut input = "cat ap".to_string();
        let mut cursor = (0usize, 6usize);
        apply(&mut input, &mut cursor, 4, "ap", "apple.txt");
        assert_eq!(input, "cat apple.txt");
        assert_eq!(cursor, (0, 13));
        // Cycling replaces the previous candidate.
        apply(&mut input, &mut cursor, 4, "apple.txt", "apricot.txt");
        assert_eq!(input, "cat apricot.txt");
        assert_eq!(cursor, (0, 15));
    }
}

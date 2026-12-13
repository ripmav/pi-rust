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
    // Path chars are ASCII, so the col offset == the byte offset on the line.
    Some((
        line_start + (before.chars().count() - token.chars().count()),
        token,
    ))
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
/// trailing `/`. Dotfiles only match a dot-prefixed prefix.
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
    out.into_iter()
        .map(
            |(name, is_dir)| {
                if is_dir {
                    format!("{name}/")
                } else {
                    name
                }
            },
        )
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
        // A subdirectory completes inside it.
        std::fs::write(dir.join("sub/x.md"), "").unwrap();
        assert_eq!(candidates("sub/", &cwd), vec!["x.md"]);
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

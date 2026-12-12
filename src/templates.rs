//! Prompt templates (WP-307), ported semantics from upstream
//! `core/prompt-templates.ts` with recorded v0 deviations:
//! - discovery: `<agentDir>/prompts/*.md` + `<cwd>/.pi/prompts/*.md`
//!   (project wins on name collisions; project dir only when the project
//!   is trusted — WP-1102 D2)
//! - name = file stem (frontmatter is NOT parsed in v0 — content is the
//!   raw file)
//! - expansion: `$1`..`$9`, `$@`/`$ARGUMENTS`, `${N:-default}`,
//!   `${ARGUMENTS:-default}` / `${@:-default}`; one pass, no recursion,
//!   no `${@:N:M}` slicing (upstream has it; not needed by v0 templates)
use anyhow::Result;
use std::path::{Path, PathBuf};

pub struct Template {
    pub name: String,
    pub content: String,
    pub path: PathBuf,
}

/// Discovers prompt templates; project-dir templates shadow agent-dir ones.
/// The project dir is only scanned when `project_trusted` (WP-1102 D2).
/// (Test-only since E5S12 slice B — the CLI uses [`discover_with`].)
#[cfg_attr(not(test), allow(dead_code))]
pub fn discover(agent_dir: &Path, cwd: &Path, project_trusted: bool) -> Vec<Template> {
    discover_with(agent_dir, cwd, project_trusted, false, &[])
}

/// E5S12 slice B: the effective template list — the discovery (skipped
/// when `no_discovery`, the `-np/--no-prompt-templates` flag) plus the
/// explicit `--prompt-template` paths (a file → the stem is the name; a
/// directory → its `*.md` files; explicit paths always load, upstream).
/// Later entries shadow earlier ones by name (the explicit paths win,
/// matching the upstream CLI-over-discovery precedence).
pub fn discover_with(
    agent_dir: &Path,
    cwd: &Path,
    project_trusted: bool,
    no_discovery: bool,
    explicit: &[std::path::PathBuf],
) -> Vec<Template> {
    let mut map: std::collections::BTreeMap<String, Template> = std::collections::BTreeMap::new();
    if !no_discovery {
        for dir in [agent_dir.join("prompts"), cwd.join(".pi").join("prompts")] {
            if dir == cwd.join(".pi").join("prompts") && !project_trusted {
                continue;
            }
            for t in scan_dir(&dir) {
                map.insert(t.name.clone(), t);
            }
        }
    }
    for p in explicit {
        let entries: Vec<std::path::PathBuf> = if p.is_dir() {
            scan_dir(p).into_iter().map(|t| t.path).collect()
        } else if p.is_file() {
            vec![p.clone()]
        } else {
            continue;
        };
        for e in entries {
            if e.extension().is_some_and(|x| x != "md") {
                continue;
            }
            let Ok(content) = std::fs::read_to_string(&e) else {
                continue;
            };
            let name = e
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default();
            if name.is_empty() {
                continue;
            }
            map.insert(
                name.clone(),
                Template {
                    name,
                    content,
                    path: e,
                },
            );
        }
    }
    map.into_values().collect()
}

/// The `*.md` templates of one directory (name = file stem).
fn scan_dir(dir: &std::path::Path) -> Vec<Template> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for e in rd.flatten() {
        let p = e.path();
        if !p.is_file() || p.extension().is_some_and(|x| x != "md") {
            continue;
        }
        let Ok(content) = std::fs::read_to_string(&p) else {
            continue;
        };
        let name = p
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        if name.is_empty() {
            continue;
        }
        out.push(Template {
            name,
            content,
            path: p,
        });
    }
    out
}

/// Bash-style argument parse (upstream `parseCommandArgs` subset): quotes
/// only open at the start of an argument; backslash escapes the quote char.
pub fn parse_args(s: &str) -> Vec<String> {
    let mut args: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut has_token = false;
    let mut in_quote: Option<char> = None;
    let chars = s.chars().peekable();
    let bytes: Vec<char> = s.chars().collect();
    let mut i = 0usize;
    while i < bytes.len() {
        let c = bytes[i];
        match in_quote {
            Some(q) => {
                if c == '\\' && i + 1 < bytes.len() && bytes[i + 1] == q {
                    current.push(q);
                    i += 1;
                } else if c == q {
                    in_quote = None;
                } else {
                    current.push(c);
                }
            }
            None => match c {
                '"' | '\'' if !has_token => {
                    in_quote = Some(c);
                    has_token = true;
                }
                c if c.is_whitespace() => {
                    if has_token {
                        args.push(std::mem::take(&mut current));
                        has_token = false;
                    }
                }
                _ => {
                    current.push(c);
                    has_token = true;
                }
            },
        }
        i += 1;
    }
    if has_token {
        args.push(current);
    }
    let _ = chars;
    args
}

/// One-pass placeholder substitution (no recursion into substituted text).
pub fn expand(content: &str, args: &[String]) -> String {
    let all = args.join(" ");
    let mut out = String::new();
    let chars: Vec<char> = content.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        let c = chars[i];
        if c == '$' && i + 1 < chars.len() {
            let n = chars[i + 1];
            if n.is_ascii_digit() {
                let idx = (n as u8 - b'0') as usize;
                if args.len() >= idx {
                    out.push_str(&args[idx - 1]);
                    i += 2;
                    continue;
                }
            } else if n == '@' {
                out.push_str(&all);
                i += 2;
                continue;
            } else if n == 'A' && content[i + 1..].starts_with("ARGUMENTS") {
                out.push_str(&all);
                i += 10;
                continue;
            } else if n == '{' {
                if let Some(close) = content[i..].find('}') {
                    let inner = &content[i + 2..i + close];
                    let (target, default) = match inner.split_once(":-") {
                        Some((t, d)) => (t, Some(d.to_string())),
                        None => (inner, None),
                    };
                    let value = match target {
                        "ARGUMENTS" | "@" => {
                            if all.is_empty() {
                                None
                            } else {
                                Some(all.as_str())
                            }
                        }
                        d if d.chars().all(|c| c.is_ascii_digit()) && !d.is_empty() => args
                            .get(d.parse::<usize>().unwrap() - 1)
                            .map(String::as_str),
                        _ => None,
                    };
                    match (value, default) {
                        (Some(v), _) => out.push_str(v),
                        (None, Some(d)) => out.push_str(&d),
                        (None, None) => out.push_str(&content[i..i + close + 1]),
                    }
                    i += close + 1;
                    continue;
                }
            }
        }
        out.push(c);
        i += 1;
    }
    out
}

/// Resolves a template by name and expands it with the given argument string.
/// (Test-only since E5S12 slice B — the CLI uses [`apply_list`].)
#[cfg_attr(not(test), allow(dead_code))]
pub fn apply(
    agent_dir: &Path,
    cwd: &Path,
    project_trusted: bool,
    name: &str,
    arg_string: &str,
) -> Result<String> {
    apply_list(&discover(agent_dir, cwd, project_trusted), name, arg_string)
}

/// E5S12 slice B: [`apply`] over an already-resolved template list (the
/// discovery + explicit `--prompt-template` paths).
pub fn apply_list(templates: &[Template], name: &str, arg_string: &str) -> Result<String> {
    let t = templates
        .iter()
        .find(|t| t.name == name)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "unknown prompt template {name} (looked in <agentDir>/prompts, .pi/prompts and the --prompt-template paths)"
            )
        })?;
    Ok(expand(&t.content, &parse_args(arg_string)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir() -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "pi-rust-tpl-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn discovers_agent_and_project_with_project_winning() {
        let d = dir();
        let agent = d.join("agent");
        std::fs::create_dir_all(agent.join("prompts")).unwrap();
        std::fs::write(agent.join("prompts/greet.md"), "agent-greet $1").unwrap();
        std::fs::write(agent.join("prompts/only-agent.md"), "A").unwrap();
        let cwd = d.join("cwd");
        std::fs::create_dir_all(cwd.join(".pi/prompts")).unwrap();
        std::fs::write(cwd.join(".pi/prompts/greet.md"), "proj-greet $1").unwrap();
        std::fs::write(cwd.join(".pi/prompts/notes.txt"), "not a template").unwrap();
        let t = discover(&agent, &cwd, true);
        let names: Vec<&str> = t.iter().map(|x| x.name.as_str()).collect();
        assert_eq!(names, vec!["greet", "only-agent"], "{names:?}");
        let greet = t.iter().find(|x| x.name == "greet").unwrap();
        assert_eq!(greet.content, "proj-greet $1", "project shadows agent");
    }

    #[test]
    fn project_prompts_gated_on_trust() {
        let d = dir();
        let agent = d.join("agent");
        std::fs::create_dir_all(agent.join("prompts")).unwrap();
        std::fs::write(agent.join("prompts/only-agent.md"), "A").unwrap();
        let cwd = d.join("cwd");
        std::fs::create_dir_all(cwd.join(".pi/prompts")).unwrap();
        std::fs::write(cwd.join(".pi/prompts/proj.md"), "P").unwrap();

        let untrusted = discover(&agent, &cwd, false);
        assert_eq!(
            untrusted
                .iter()
                .map(|x| x.name.as_str())
                .collect::<Vec<_>>(),
            vec!["only-agent"],
            "project prompts hidden when untrusted"
        );
        let err = apply(&agent, &cwd, false, "proj", "")
            .unwrap_err()
            .to_string();
        assert!(err.contains("proj"), "{err}");

        let trusted = discover(&agent, &cwd, true);
        assert_eq!(
            trusted.iter().map(|x| x.name.as_str()).collect::<Vec<_>>(),
            vec!["only-agent", "proj"],
            "agent-dir prompts unaffected by trust"
        );
        assert_eq!(apply(&agent, &cwd, true, "proj", "x").unwrap(), "P");
    }

    #[test]
    fn expands_positional_all_and_defaults() {
        let a = vec!["x".into(), "y".into()];
        assert_eq!(expand("hi $1 $2", &a), "hi x y");
        assert_eq!(expand("all: $@", &a), "all: x y");
        assert_eq!(expand("all: $ARGUMENTS", &a), "all: x y");
        assert_eq!(expand("n: ${2:-none}", &a), "n: y");
        assert_eq!(expand("n: ${9:-none}", &a), "n: none");
        assert_eq!(expand("a: ${ARGUMENTS:-none}", &Vec::new()), "a: none");
        assert_eq!(expand("a: ${ARGUMENTS:-none}", &a), "a: x y");
        // One pass: substituted text is not re-scanned.
        assert_eq!(expand("$1", &["$1".into()]), "$1");
        // $A alone is literal (upstream only knows $@ / $ARGUMENTS).
        assert_eq!(expand("$A", &a), "$A");
    }

    #[test]
    fn parse_args_respects_quotes() {
        assert_eq!(parse_args("a b"), vec!["a", "b"]);
        assert_eq!(parse_args("\"two words\" c"), vec!["two words", "c"]);
        assert_eq!(parse_args("'q' d"), vec!["q", "d"]);
        assert_eq!(parse_args("say \"hi\\\"there\""), vec!["say", "hi\"there"]);
        assert_eq!(parse_args("  spaced  out  "), vec!["spaced", "out"]);
    }

    #[test]
    fn apply_unknown_template_is_typed_error() {
        let d = dir();
        let err = apply(&d, &d, true, "nope", "").unwrap_err().to_string();
        assert!(err.contains("nope"), "{err}");
    }

    #[test]
    fn discover_with_no_discovery_and_explicit_paths() {
        let d = dir();
        let agent = d.join("agent");
        std::fs::create_dir_all(agent.join("prompts")).unwrap();
        std::fs::write(agent.join("prompts").join("disc.md"), "D").unwrap();
        // The discovery runs by default...
        let all = discover_with(&agent, &d, true, false, &[]);
        assert_eq!(
            all.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(),
            vec!["disc"]
        );
        // ...is skipped under -np...
        let none = discover_with(&agent, &d, true, true, &[]);
        assert!(none.is_empty(), "expected no templates under -np");
        // ...and the explicit paths add (a file by its stem, a directory
        // by its *.md files; the explicit entries win name collisions).
        let extra_file = d.join("extra.md");
        std::fs::write(&extra_file, "EX").unwrap();
        let extra_dir = d.join("extra-dir");
        std::fs::create_dir_all(&extra_dir).unwrap();
        std::fs::write(extra_dir.join("dirTpl.md"), "DIR").unwrap();
        std::fs::write(extra_dir.join("skip.txt"), "no").unwrap();
        std::fs::write(agent.join("prompts").join("disc.md"), "D2").unwrap();
        let both = discover_with(
            &agent,
            &d,
            true,
            true,
            &[extra_file.clone(), extra_dir.clone()],
        );
        let names: Vec<&str> = both.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, vec!["dirTpl", "extra"], "{names:?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn apply_list_expands_the_resolved_entry() {
        let d = dir();
        let f = d.join("greet.md");
        std::fs::write(&f, "hi $1").unwrap();
        let t = discover_with(&d, &d, true, true, &[f]);
        assert_eq!(apply_list(&t, "greet", "bob").unwrap(), "hi bob");
        let err = apply_list(&t, "nope", "").unwrap_err().to_string();
        assert!(err.contains("--prompt-template"), "{err}");
        let _ = std::fs::remove_dir_all(&d);
    }
}

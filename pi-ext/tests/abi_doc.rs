//! The doc/code drift guard for the core-extension C ABI
//! (docs/core-extension-abi.md, WP-1206 completeness review).
//!
//! The `#[repr(C)]` structs in `pi-ext/src/core.rs` are the source of
//! truth — this test parses the field names (in order) of `PiCoreApi`
//! and `PiCoreExtCallbacks` out of the source *and* out of the C
//! listings in the doc, and asserts they match exactly. A layout change
//! in core.rs (add / remove / reorder a field) breaks this test until
//! the doc's listings are regenerated. The dlopen test host
//! (`examples/pi-ext-core-example/tests/host.rs`) is the live layout
//! check on top (it builds both structs by value against the real
//! cdylib).

const CORE_RS: &str = include_str!("../src/core.rs");
const DOC_PATH: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../docs/core-extension-abi.md");

/// The field names (in declaration order) of one `pub struct` in
/// core.rs.
fn code_fields(struct_name: &str) -> Vec<String> {
    let start = CORE_RS
        .find(&format!("pub struct {struct_name} {{"))
        .unwrap_or_else(|| panic!("`pub struct {struct_name}` not found in core.rs"));
    let body = &CORE_RS[start..];
    // Scan to the matching closing brace.
    let mut depth = 0usize;
    let mut end = None;
    for (i, ch) in body.char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    end = Some(i);
                    break;
                }
            }
            _ => {}
        }
    }
    let body = &body[..end.expect("unbalanced `pub struct` in core.rs")];
    body.lines()
        .filter_map(|line| {
            let rest = line.trim().strip_prefix("pub ")?;
            let name = rest.split_whitespace().next()?.trim_end_matches(':');
            rest.contains(':').then(|| name.to_string())
        })
        .collect()
}

/// The field names (in declaration order) of one `struct` block in the
/// doc's C listing.
fn doc_fields(doc: &str, struct_name: &str) -> Vec<String> {
    let start = doc
        .find(&format!("struct {struct_name} {{"))
        .unwrap_or_else(|| panic!("`struct {struct_name}` not found in the doc"));
    // Skip the header line; scan to the closing `};` line.
    let body = &doc[start..];
    let nl = body.find('\n').expect("struct block must span lines");
    let body = &body[nl..];
    let mut fields = Vec::new();
    for line in body.lines() {
        let t = line.trim();
        if t.starts_with("};") {
            break;
        }
        if t.is_empty() || t.starts_with("//") {
            continue;
        }
        let decl = t.split(';').next().unwrap_or(t).trim();
        if let Some(inner) = decl.find("(*") {
            // Function pointer: `(*name)(…)`.
            let name = decl[inner + 2..].split(')').next().unwrap_or("").trim();
            fields.push(name.to_string());
        } else {
            // Data member: the last identifier before `;`.
            let name = decl.split_whitespace().last().unwrap_or("");
            fields.push(name.to_string());
        }
    }
    fields
}

#[test]
fn abi_doc_structs_match_the_repr_c_definitions() {
    let doc = std::fs::read_to_string(DOC_PATH)
        .expect("docs/core-extension-abi.md (run from a full checkout)");
    for name in ["PiCoreApi", "PiCoreExtCallbacks"] {
        let code = code_fields(name);
        assert!(
            code.len() >= 2,
            "parser found no fields of `{name}` in core.rs (guard regression?)"
        );
        let doc = doc_fields(&doc, name);
        assert!(
            doc.len() >= 2,
            "parser found no fields of `{name}` in the doc (guard regression?)"
        );
        assert_eq!(
            doc, code,
            "docs/core-extension-abi.md: the `{name}` listing has drifted from the \
             #[repr(C)] definition in pi-ext/src/core.rs — regenerate it verbatim \
             (field names, types, order)"
        );
    }
}

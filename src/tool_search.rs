//! E5S15: the core-native `tool_search` built-in — the port of upstream
//! `packages/coding-agent/src/extensions/tool-search` (pin 64a15f4): the
//! BM25 ranker over tool metadata, the tool documents (name, description,
//! params, namespace), the `tool_search` tool itself (name and parameters
//! IDENTICAL to upstream — models rely on the name) and the default limit.
//!
//! Activation (upstream: the tool registers inactive; the MCP extension
//! activates it when servers carry deferred tools, mcp/index.ts). Core
//! form: the MCP host declares the tool while searchable tools exist —
//! connected, non-hidden `codemode`/`deferred`-exposure tools (the upstream
//! `isSearchable` set; the core has no codemode until E5S17, so both
//! exposures ride here) — and a call declares the matches for the next
//! model call (upstream `setActiveTools`; the host's loaded set +
//! `rebuild_tools` are the core's activation record).

use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

/// Upstream `TOOL_SEARCH_TOOL_NAME` — models rely on the name.
pub const TOOL_SEARCH_TOOL_NAME: &str = "tool_search";
/// Upstream `DEFAULT_TOOL_SEARCH_LIMIT`.
pub const DEFAULT_TOOL_SEARCH_LIMIT: i64 = 8;

/// Upstream `TOOL_SEARCH_DESCRIPTION` (byte-identical; it does not list the
/// searchable tools, so it stays the same while servers connect).
pub const TOOL_SEARCH_DESCRIPTION: &str = "# Tool discovery\n\nSearches over deferred tool metadata with BM25 and exposes matching tools for the next model call.\n\nSome of the tools, such as tools of MCP servers, may not have been provided to you upfront, and you should use this tool (`tool_search`) to search for the required tools. For MCP tool discovery, always use `tool_search`.";

/// The upstream `toolSearchSchema` (TypeBox → JSON Schema): `query`
/// (string, required) + `limit` (number, optional, default 8).
pub fn definition() -> Value {
    json!({
        "name": TOOL_SEARCH_TOOL_NAME,
        "label": TOOL_SEARCH_TOOL_NAME,
        "description": TOOL_SEARCH_DESCRIPTION,
        "parameters": {
            "type": "object",
            "properties": {
                "query": { "type": "string", "description": "Search query for deferred tools." },
                "limit": { "type": "number", "description": format!("Maximum number of tools to return. Defaults to {DEFAULT_TOOL_SEARCH_LIMIT}.") },
            },
            "required": ["query"],
        },
        "exposure": "model-only",
    })
}

// ---------------------------------------------------------------------------
// tool documents
// ---------------------------------------------------------------------------

/// A tool as the ranker sees it: its name and the texts built by
/// [`create_document`].
#[derive(Debug, Clone)]
pub struct ToolSearchDocument {
    pub name: String,
    /// Description, schema descriptions, and property names.
    pub text: String,
    /// Name, description, and instructions of the tool's namespace.
    pub namespace_text: String,
}

/// Upstream `createToolSearchDocument`: the description and the schema
/// descriptions and property names, and separately the namespace text. The
/// ranker reads the name from `name`.
pub fn create_document(
    name: &str,
    description: &str,
    parameters: &Value,
    namespace_text: &str,
) -> ToolSearchDocument {
    let mut parts = vec![description.to_string()];
    let mut seen = HashSet::new();
    // Upstream seeds `seen` with the root schema itself.
    seen.insert(ROOT_POINTER.to_string());
    schema_text(parameters, parameters, &mut parts, &mut seen, ROOT_POINTER);
    let text = parts
        .iter()
        .filter(|part| !part.trim().is_empty())
        .cloned()
        .collect::<Vec<_>>()
        .join(" ");
    ToolSearchDocument {
        name: name.to_string(),
        text,
        namespace_text: namespace_text.to_string(),
    }
}

const ROOT_POINTER: &str = "#";

/// Upstream `schemaText`: schema descriptions and property names,
/// recursively, following local `$ref`s into `root`. `seen` holds the
/// subschemas already reached through a reference (by JSON pointer — the
/// core's `Value`s have no object identity), so recursive and shared
/// definitions are read once, and definitions no property references are
/// not read.
fn schema_text(
    schema: &Value,
    root: &Value,
    parts: &mut Vec<String>,
    seen: &mut HashSet<String>,
    pointer: &str,
) {
    let Some(obj) = schema.as_object() else {
        return;
    };
    if let Some(Value::String(r)) = obj.get("$ref") {
        // Local refs only (`#` or `#/...`), upstream `resolveSchemaRef`.
        // shortcut: ref segments are not percent-decoded (raw segment as
        // the key) — upgrade if a server ships a %-escaped JSON pointer.
        if r == "#" || r.starts_with("#/") {
            if let Some((target, target_pointer)) = resolve_ref(r, root) {
                if seen.insert(target_pointer.clone()) {
                    schema_text(target, root, parts, seen, &target_pointer);
                }
            }
        }
    }
    if let Some(Value::String(d)) = obj.get("description") {
        parts.push(d.clone());
    }
    if let Some(Value::Object(props)) = obj.get("properties") {
        for (name, property) in props {
            parts.push(name.clone());
            let child = format!("{pointer}/{}", name.replace('~', "~0").replace('/', "~1"));
            schema_text(property, root, parts, seen, &child);
        }
    }
    if let Some(items) = obj.get("items") {
        schema_text(items, root, parts, seen, &format!("{pointer}/items"));
    }
    for key in ["anyOf", "oneOf", "allOf"] {
        if let Some(Value::Array(variants)) = obj.get(key) {
            for (i, variant) in variants.iter().enumerate() {
                schema_text(variant, root, parts, seen, &format!("{pointer}/{key}/{i}"));
            }
        }
    }
}

/// Upstream `resolveSchemaRef`: `#` or `#/seg/...` into `root`; `~1`/`~0`
/// JSON-pointer unescaping; a missing key (or a non-object/array node)
/// names nothing instead of failing the caller. Returns the target value
/// and its pointer (the identity the `seen` set uses).
fn resolve_ref<'a>(r: &str, root: &'a Value) -> Option<(&'a Value, String)> {
    let mut current = root;
    let mut pointer = String::from(ROOT_POINTER);
    if r == "#" {
        return Some((root, pointer));
    }
    for segment in r[2..].split('/') {
        let key = segment.replace("~1", "/").replace("~0", "~");
        current = match current {
            Value::Object(o) => o.get(&key)?,
            Value::Array(a) => a.get(key.parse::<usize>().ok()?)?,
            _ => return None,
        };
        pointer = format!("{pointer}/{segment}");
    }
    Some((current, pointer))
}

// ---------------------------------------------------------------------------
// tokenizer
// ---------------------------------------------------------------------------

/// Upstream `STOP_WORDS`.
const STOP_WORDS: [&str; 21] = [
    "a", "an", "and", "are", "as", "at", "be", "by", "for", "from", "in", "is", "it", "of", "on",
    "or", "that", "the", "this", "to", "with",
];

/// Upstream `stem`: naive singular form, so `issues` matches `issue` and
/// `searches` matches `search`. (Applied to ASCII-alphanumeric words only,
/// as upstream.)
fn stem(term: &str) -> String {
    if term.len() > 4 && term.ends_with("ies") {
        return format!("{}y", &term[..term.len() - 3]);
    }
    if term.len() > 4
        && ["ches", "shes", "sses", "xes", "zes"]
            .iter()
            .any(|s| term.ends_with(s))
    {
        return term[..term.len() - 2].to_string();
    }
    if term.len() > 3 && term.ends_with('s') && !term.ends_with("ss") {
        return term[..term.len() - 1].to_string();
    }
    term.to_string()
}

/// Upstream `tokenize`: camelCase boundary splits, lowercase, every
/// non-letter/number run becomes a space, stop words dropped, ASCII words
/// naively singularized.
///
/// shortcut: no NFC normalization and no Unicode word segmentation — the
/// ASCII fast path (the realistic tool-metadata case) is exact; non-ASCII
/// text tokenizes as whole separator-delimited runs (accents keep their
/// combining marks as separators, CJK phrases stay one token). Upgrade if
/// CJK/accented tool search matters (needs a normalization/segmentation
/// dependency).
pub fn tokenize(text: &str) -> Vec<String> {
    // Pass 1 — `([a-z0-9])([A-Z])` → `$1 $2` (on the original text).
    let chars: Vec<char> = text.chars().collect();
    let mut pass1 = String::with_capacity(text.len() + 8);
    for (i, &c) in chars.iter().enumerate() {
        if c.is_ascii_uppercase() && i > 0 {
            let prev = chars[i - 1];
            if prev.is_ascii_lowercase() || prev.is_ascii_digit() {
                pass1.push(' ');
            }
        }
        pass1.push(c);
    }
    // Pass 2 — `([A-Z]+)([A-Z][a-z])` → `$1 $2`: a ≥2-letter uppercase run
    // followed by a lowercase letter splits before its last letter.
    let v: Vec<char> = pass1.chars().collect();
    let mut pass2 = String::with_capacity(pass1.len() + 8);
    let mut i = 0;
    while i < v.len() {
        if v[i].is_ascii_uppercase() {
            let start = i;
            while i < v.len() && v[i].is_ascii_uppercase() {
                i += 1;
            }
            let run = &v[start..i];
            if run.len() >= 2 && i < v.len() && v[i].is_ascii_lowercase() {
                pass2.extend(run[..run.len() - 1].iter().copied());
                pass2.push(' ');
                pass2.push(run[run.len() - 1]);
            } else {
                pass2.extend(run.iter().copied());
            }
        } else {
            pass2.push(v[i]);
            i += 1;
        }
    }
    // Lowercase, then every non-letter/number run becomes a space.
    let lowered = pass2.to_lowercase();
    let normalized: String = lowered
        .chars()
        .map(|c| {
            if c.is_alphabetic() || c.is_numeric() {
                c
            } else {
                ' '
            }
        })
        .collect();
    // Upstream runs non-ASCII text through `Intl.Segmenter` (word-like
    // segments); this port splits every separator-delimited run — the
    // ASCII fast path (the realistic tool-metadata case) is exact, the rest
    // is the whole-run approximation above.
    let words: Vec<String> = normalized
        .split(' ')
        .filter(|w| !w.is_empty())
        .map(str::to_string)
        .collect();
    words
        .into_iter()
        .filter(|word| !word.is_empty() && !STOP_WORDS.contains(&word.as_str()))
        .map(|word| {
            if word.chars().all(|c| c.is_ascii_alphanumeric()) {
                stem(&word)
            } else {
                word
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------
// the ranker
// ---------------------------------------------------------------------------

/// Upstream `NAME_WEIGHT`: a query term in the name counts this many times
/// its IDF — a name match beats any number of mentions in the description.
const NAME_WEIGHT: f64 = 3.0;
/// Upstream `NAMESPACE_WEIGHT`: the namespace is shared by every tool of
/// the server, so it helps find the server but not the tool in it.
const NAMESPACE_WEIGHT: f64 = 0.5;
/// Okapi BM25 parameters (upstream `Bm25Ranker` defaults).
const K1: f64 = 1.2;
const B: f64 = 0.75;

/// Upstream `ToolSearchMatch`.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolSearchMatch {
    pub name: String,
    pub score: f64,
}

/// Lowercase with characters invalid in script identifiers as `_`, so
/// `dev-radius` matches `dev_radius` (upstream `normalizeName`).
fn normalize_name(name: &str) -> String {
    name.trim()
        .to_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '$' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Upstream `isExactNameQuery`: the whole query is the tool's name — its
/// full name or a suffix after a `__` separator, so `thread_read` and
/// `app__thread_read` both name `mcp__app__thread_read`.
fn is_exact_name_query(query: &str, name: &str) -> bool {
    let normalized = normalize_name(name);
    normalized == query || normalized.ends_with(&format!("__{query}"))
}

/// A document split into the fields the ranker weighs differently
/// (upstream `indexDocument`).
struct IndexedDocument {
    name: String,
    /// Terms of the name, for example `mcp`, `app`, `thread`, `read` for
    /// `mcp__app__thread_read`.
    name_terms: HashSet<String>,
    /// Terms of the last `__` segment of the name, the part models say:
    /// `thread`, `read`.
    local_name_terms: Vec<String>,
    text_counts: HashMap<String, usize>,
    text_length: usize,
    namespace_terms: HashSet<String>,
}

fn index_document(document: &ToolSearchDocument) -> IndexedDocument {
    let mut text_counts: HashMap<String, usize> = HashMap::new();
    for term in tokenize(&document.text) {
        *text_counts.entry(term).or_insert(0) += 1;
    }
    let text_length = text_counts.values().sum();
    let segments: Vec<&str> = document.name.split("__").collect();
    let last = segments.last().copied().unwrap_or("");
    let mut local_name_terms: Vec<String> = Vec::new();
    for term in tokenize(last) {
        if !local_name_terms.contains(&term) {
            local_name_terms.push(term);
        }
    }
    IndexedDocument {
        name: document.name.clone(),
        name_terms: tokenize(&document.name).into_iter().collect(),
        local_name_terms,
        text_counts,
        text_length,
        namespace_terms: tokenize(&document.namespace_text).into_iter().collect(),
    }
}

/// Okapi BM25 over the description, with the name and the namespace as
/// separate fields (upstream `Bm25Ranker.rank`):
/// - a tool that matches more of the query's terms, in any field, ranks
///   above one that matches fewer, whatever their scores;
/// - a query term in the name scores more than any number of mentions in
///   the description;
/// - a tool whose whole local name is in the query gets a bonus worth one
///   more match of every query term;
/// - a query that is exactly a tool's name ranks that tool first, before
///   coverage.
///
/// The description alone is length-normalized. Ties keep document order
/// (both sorts are stable).
pub fn rank(query: &str, documents: &[ToolSearchDocument], limit: usize) -> Vec<ToolSearchMatch> {
    // Query terms: unique, first-appearance order (the upstream `Set`
    // iteration order — the score accumulation must not depend on hash
    // order).
    let mut query_terms: Vec<String> = Vec::new();
    let mut seen_terms: HashSet<String> = HashSet::new();
    for term in tokenize(query) {
        if seen_terms.insert(term.clone()) {
            query_terms.push(term);
        }
    }
    if query_terms.is_empty() || documents.is_empty() || limit == 0 {
        return Vec::new();
    }
    let indexed: Vec<IndexedDocument> = documents.iter().map(index_document).collect();
    let total_length: usize = indexed.iter().map(|d| d.text_length).sum();
    // Upstream `... / indexed.length || 1` (0 → 1).
    let average_length = if total_length == 0 {
        1.0
    } else {
        total_length as f64 / indexed.len() as f64
    };
    let query_term_set: HashSet<&str> = query_terms.iter().map(String::as_str).collect();
    let mut idf: HashMap<&str, f64> = HashMap::new();
    for term in &query_terms {
        let frequency = indexed
            .iter()
            .filter(|d| {
                d.name_terms.contains(term)
                    || d.text_counts.contains_key(term)
                    || d.namespace_terms.contains(term)
            })
            .count();
        idf.insert(
            term.as_str(),
            (1.0 + (indexed.len() as f64 - frequency as f64 + 0.5) / (frequency as f64 + 0.5)).ln(),
        );
    }
    let full_name_bonus: f64 = idf.values().sum();
    let exact_query = normalize_name(query);
    struct Candidate {
        name: String,
        score: f64,
        covered: usize,
        exact: bool,
    }
    let mut matches: Vec<Candidate> = Vec::new();
    for document in &indexed {
        let norm = K1 * (1.0 - B + (B * document.text_length as f64) / average_length);
        let mut score = 0.0;
        let mut covered = 0;
        for term in &query_terms {
            let count = document.text_counts.get(term).copied().unwrap_or(0);
            let weight = (if document.name_terms.contains(term) {
                NAME_WEIGHT
            } else {
                0.0
            }) + (if document.namespace_terms.contains(term) {
                NAMESPACE_WEIGHT
            } else {
                0.0
            }) + (count as f64) * (K1 + 1.0) / ((count as f64) + norm);
            if weight > 0.0 {
                covered += 1;
            }
            score += idf.get(term.as_str()).copied().unwrap_or(0.0) * weight;
        }
        if score == 0.0 {
            continue;
        }
        // The local-name bonus: every term of the last `__` segment is in
        // the query.
        if !document.local_name_terms.is_empty()
            && document
                .local_name_terms
                .iter()
                .all(|t| query_term_set.contains(t.as_str()))
        {
            score += full_name_bonus;
        }
        matches.push(Candidate {
            name: document.name.clone(),
            score,
            covered,
            exact: is_exact_name_query(&exact_query, &document.name),
        });
    }
    // Upstream order: exact name first, then coverage, then score; ties
    // keep document order (stable sort).
    matches.sort_by(|a, b| {
        b.exact.cmp(&a.exact).then(b.covered.cmp(&a.covered)).then(
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal),
        )
    });
    matches
        .into_iter()
        .take(limit)
        .map(|m| ToolSearchMatch {
            name: m.name,
            score: m.score,
        })
        .collect()
}

/// The upstream result text: `Loaded N tool(s). They are available from
/// your next call:` + one `- name: <first description line>` per tool, or
/// `No matching tools found.`
pub fn result_text(loaded: &[(&str, &str)]) -> String {
    if loaded.is_empty() {
        return "No matching tools found.".to_string();
    }
    let mut text = format!(
        "Loaded {} tool{}. They are available from your next call:\n",
        loaded.len(),
        if loaded.len() == 1 { "" } else { "s" }
    );
    for (i, (name, description)) in loaded.iter().enumerate() {
        if i > 0 {
            text.push('\n');
        }
        text.push_str(&format!(
            "- {name}: {}",
            description.trim().lines().next().unwrap_or("")
        ));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(name: &str, description: &str, params: Value) -> ToolSearchDocument {
        create_document(name, description, &params, "")
    }

    // --- tokenizer ---

    #[test]
    fn tokenize_splits_camel_case_and_drops_stop_words() {
        // The naive stemmer is upstream's as written: `radius` -> `radiu`
        // (a plural-s chop; the doc comment's examples are the intent).
        assert_eq!(
            tokenize("Read the devRadius file"),
            vec!["read", "dev", "radiu", "file"]
        );
        // The acronym rule: a >=2-letter uppercase run before a lowercase
        // letter splits before its last letter (upstream regex
        // `([A-Z]+)([A-Z][a-z])`) — and `https` stems to `http` (the same
        // chop). Verified against the upstream tokenizer (node, pin
        // 64a15f4).
        assert_eq!(tokenize("HTTPSServer"), vec!["http", "server"]);
        assert_eq!(tokenize("ABCdEFg"), vec!["ab", "cd", "e", "fg"]);
        assert_eq!(tokenize("parse_duration"), vec!["parse", "duration"]);
    }

    #[test]
    fn tokenize_stems_naively() {
        assert_eq!(tokenize("issues"), vec!["issue"]);
        assert_eq!(tokenize("searches"), vec!["search"]);
        assert_eq!(tokenize("boxes"), vec!["box"]);
        // `ss` stays; short words stay.
        assert_eq!(tokenize("class"), vec!["class"]);
        assert!(tokenize("as").is_empty()); // stop word
    }

    // --- documents ---

    #[test]
    fn document_text_carries_description_property_names_and_refs() {
        let params = json!({
            "type": "object",
            "properties": {
                "query": { "type": "string", "description": "The search query" },
                "filter": { "$ref": "#/$defs/filter" }
            },
            "$defs": {
                "filter": { "type": "object", "description": "A filter object", "properties": { "tag": { "type": "string" } } }
            }
        });
        let d = create_document("t", "Does the thing", &params, "ns name ns desc");
        // Description first, then property names + their descriptions, the
        // followed $ref's description + its property name. (The property
        // order is the `Value::Object` map order — alphabetical here.)
        assert_eq!(
            d.text,
            "Does the thing filter A filter object tag query The search query"
        );
        assert_eq!(d.namespace_text, "ns name ns desc");
        // A self-referencing schema is read once (the `seen` set).
        let recursive = json!({
            "type": "object",
            "properties": { "node": { "$ref": "#" } }
        });
        let r = create_document("t", "Tree", &recursive, "");
        assert_eq!(r.text, "Tree node");
    }

    // --- ranking (the deterministic vectors) ---

    /// Hand-computed BM25 vector (see the task log / the comments below):
    /// two fixture-shaped documents, query `text input` — only `echo`
    /// matches, once in the description and once as the property name.
    #[test]
    fn rank_fixture_vector_text_input() {
        let docs = vec![
            doc(
                "mcp__fixture__echo",
                "Returns the input text prefixed with echo:",
                json!({ "type": "object", "properties": { "text": { "type": "string" } }, "required": ["text"] }),
            ),
            doc(
                "mcp__fixture__counter",
                "Increments and returns the process-local counter",
                json!({ "type": "object", "properties": {} }),
            ),
        ];
        let matches = rank("text input", &docs, 8);
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].name, "mcp__fixture__echo");
        // N=2, df(text)=df(input)=1 → idf = ln(2) each.
        // echo: textLength 6 (return, input, text×2, prefixed, echo — "with"
        // is a stop word), avg 5.5, norm = 1.2·(0.25 + 0.75·6/5.5) = 1.2818.
        // score = ln2 · (2·2.2/(2+norm) + 1·2.2/(1+norm)) = 1.5976097…
        assert!(
            (matches[0].score - 1.5976097391180133).abs() < 1e-9,
            "{}",
            matches[0].score
        );
    }

    /// The exact-name rule outranks coverage: a query that IS a tool's name
    /// (or its `__` suffix) ranks that tool first.
    #[test]
    fn rank_exact_name_wins_before_coverage() {
        let docs = vec![
            doc("mcp__app__thread_read", "Reads a thread", json!({})),
            doc(
                "mcp__app__thread_write",
                "Writes and reads threads and posts",
                json!({}),
            ),
        ];
        // `thread read` is the first tool's name suffix after `__` → exact;
        // it ranks first before coverage (both tools cover 2 terms here).
        let matches = rank("thread read", &docs, 8);
        assert_eq!(matches[0].name, "mcp__app__thread_read");
        // `thread_read` tokenizes to the same terms and normalizes to the
        // same exact query — the same ranking.
        let matches2 = rank("thread_read", &docs, 8);
        assert_eq!(
            matches2[0].name, matches[0].name,
            "the underscore form must rank identically"
        );
    }

    /// Coverage beats score: two terms matched with a lower score outrank
    /// one term matched with a higher score.
    #[test]
    fn rank_coverage_beats_score() {
        let docs = vec![
            // Name match (heavy weight) for ONE query term.
            doc("screenshot", "Takes a picture of the screen", json!({})),
            // Two terms in the description (lighter weight) — the upstream
            // doc comment's example: for `screenshot window`, the tool
            // whose description has both words beats one whose name has
            // one.
            doc("window", "A window on the screenshot surface", json!({})),
        ];
        let matches = rank("screenshot window", &docs, 8);
        assert_eq!(matches[0].name, "window");
        assert_eq!(matches[1].name, "screenshot");
    }

    /// A name match beats any number of description mentions (the name
    /// weight 3 > the text cap k1+1 = 2.2); the namespace is worth 0.5
    /// (finds the server, not the tool in it).
    #[test]
    fn rank_name_and_namespace_weights() {
        // `alpha`: name match + 3 text mentions vs 8 pure text mentions.
        let a = doc("alpha", "alpha alpha alpha", json!({}));
        let b = doc(
            "beta",
            "alpha alpha alpha alpha alpha alpha alpha alpha",
            json!({}),
        );
        let matches = rank("alpha", &[a, b], 8);
        assert_eq!(
            matches.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(),
            vec!["alpha", "beta"]
        );
        // N=2, df=2 → idf = ln(1.2); avg 5.5. A: 3 + 3·2.2/(3+norm) plus
        // the full-name bonus; B: 8·2.2/(8+norm). Hand-computed (node,
        // same formula): 1.0467094 vs 0.3339400.
        assert!((matches[0].score - 1.0467093692199696).abs() < 1e-9);
        assert!((matches[1].score - 0.3339399564362309).abs() < 1e-9);

        // Namespace: a query term in the namespace text adds 0.5·IDF.
        let mut ns_doc = doc("tool", "unrelated words", json!({}));
        ns_doc.namespace_text = "the special namespace".to_string();
        let with_ns = rank("special", &[ns_doc], 8);
        let without = rank("special", &[doc("tool", "unrelated words", json!({}))], 8);
        assert_eq!(with_ns.len(), 1);
        assert_eq!(without.len(), 0);
        // N=1, df=1 → idf = ln(4/3); one namespace mention = 0.5·idf.
        assert!(
            (with_ns[0].score - 0.5 * (4.0f64 / 3.0).ln()).abs() < 1e-9,
            "{}",
            with_ns[0].score
        );
    }

    /// The local-name bonus: a tool whose whole local name is in the query
    /// gets a bonus worth one more match of every query term.
    #[test]
    fn rank_full_name_bonus() {
        let docs = vec![
            doc(
                "mcp__peekaboo__app",
                "A tool that does app things",
                json!({}),
            ),
            doc(
                "mcp__peekaboo__apply",
                "Applies app settings and things",
                json!({}),
            ),
        ];
        // `app` alone: both match in the name; `peekaboo__app`... the query
        // `peekaboo app` contains the first tool's whole local name
        // (`app`) — hmm, local name of `mcp__peekaboo__app` is `app`
        // (last `__` segment), which the query has → bonus.
        let matches = rank("peekaboo app", &docs, 8);
        assert_eq!(matches[0].name, "mcp__peekaboo__app");
    }

    #[test]
    fn rank_empty_query_no_match_limit() {
        let docs = vec![doc("only", "the only tool", json!({}))];
        assert!(rank("", &docs, 8).is_empty());
        assert!(rank("the of and", &docs, 8).is_empty()); // stop words only
        assert!(rank("nothing matches here", &docs, 8).is_empty());
        assert!(rank("only", &docs, 0).is_empty());
        assert_eq!(rank("only", &docs, 1).len(), 1);
    }

    #[test]
    fn result_text_matches_upstream_shape() {
        assert_eq!(result_text(&[]), "No matching tools found.");
        assert_eq!(
            result_text(&[("a", "First line\nsecond line")]),
            "Loaded 1 tool. They are available from your next call:\n- a: First line"
        );
        assert_eq!(
            result_text(&[("a", "A"), ("b", "B")]),
            "Loaded 2 tools. They are available from your next call:\n- a: A\n- b: B"
        );
    }

    #[test]
    fn definition_matches_upstream_name_and_parameters() {
        let d = definition();
        assert_eq!(d["name"], json!("tool_search"));
        assert_eq!(d["description"], json!(TOOL_SEARCH_DESCRIPTION));
        let params = &d["parameters"];
        assert_eq!(params["type"], json!("object"));
        assert_eq!(params["required"], json!(["query"]));
        assert_eq!(
            params["properties"]["query"],
            json!({ "type": "string", "description": "Search query for deferred tools." })
        );
        assert_eq!(
            params["properties"]["limit"],
            json!({ "type": "number", "description": "Maximum number of tools to return. Defaults to 8." })
        );
        assert!(params["properties"].get("limit").is_some());
        assert!(params["properties"]["limit"].get("type").is_some());
    }
}

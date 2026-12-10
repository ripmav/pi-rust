# E5S15 tool-search core-native (WP7)

Test files: `tests/e5s15_tool_search.rs` (+ the ranker unit vectors in
`src/tool_search.rs` `mod tests`, the `limit`-parse unit tests in
`src/agent.rs` and the `await_indirect` re-arm unit test in `src/mcp.rs`
— their homes; rows T-06/T-08/T-09 cross-reference them, and the sidecar
smoke's negative in `sidecar/smoke.mjs` — row T-07)
Issue: E5S15 (`docs/epics.md` — tool-search core-native; branch
`feat/e5s15-tool-search`, PR pending)

| ID   | Scenario                                              | Input / setup                                                                                     | Expected result                                                                                                                                                | Test name                                          |
| ---- | ----------------------------------------------------- | ------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------ | -------------------------------------------------- |
| T-01 | Node-free scripted search: ranking + loaded set       | Rust-only layout (packed `core-ext/`, fake `node` marker, clean cwd); agent-dir mcp.json with the stdio fixture at `deferred`; script: `tool_search {query:"text input"}`, `tool_search {query:"mcp fixture"}`, `mcp__fixture__echo {text}`, final text | exit 0 + the sidecar-skip report + no Node spawn; search 1 ranks the fixture `echo` (description + the `text` property name) with the byte-exact upstream result text; search 2 matches both tools' name terms but returns ONLY `counter` (the loaded set excludes `echo` — the upstream `!active` rule); the loaded tool round-trips (`echo:loaded-by-search`) | `e5s15_scenario_search_ranks_and_loads`            |
| T-02 | No match + typed errors                               | same layout/config; script: `tool_search {query:"zzz nothing matches"}`, `{query:""}`, `{query:"echo", limit:0}` | `No matching tools found.` (a successful empty result); `query must not be empty` and `limit must be a positive integer` are typed error tool results (the session continues — never a model-script abort) | `e5s15_scenario_search_no_match_and_typed_errors`  |
| T-03 | Declaration: active when MCP tools are present        | rpc mode (the e5s9 pattern — the declaration is core-side; rust-only rpc hangs pre-existing, see the task log); fixture at `deferred`, gated on the mcp.log `initialized` line; one prompt | the system message `toolsAdded` carries `tool_search` with the upstream parameters (`query` string required + `limit` number, the exact descriptions) and the upstream `TOOL_SEARCH_DESCRIPTION`; the fixture's deferred tools stay undeclared; the `mcp_servers` section names `- mcp__fixture (tool_search)` | `e5s15_rpc_tool_search_declared_when_searchable`   |
| T-04 | Activation: not active without searchable tools       | rpc mode; (a) no mcp.json at all; (b) the fixture at `direct` (gated on connect); one prompt each | (a) no `tool_search` in `toolsAdded`; (b) `mcp__fixture__echo` declared but NO `tool_search` (direct tools are declared already — nothing to search; upstream: no deferred server → the tool stays inactive) | `e5s15_rpc_tool_search_absent_without_searchable_tools` |
| T-05 | Sidecar source-level negative                         | read `sidecar/bridge.mjs` + `sidecar/smoke.mjs`                                                    | no `createToolSearchExtension` / `loadBuiltinToolSearchExtension` / `createBuiltinExtension("tool-search")` in the bridge; the codemode hosting stays (llama was removed in E5S16 — core-native `src/provider/llama.rs`); the smoke pins the negative | `e5s15_sidecar_source_drops_tool_search`           |
| T-06 | Unit: the deterministic BM25 vectors                  | `src/tool_search.rs` `mod tests` — tokenizer (camelCase/acronym splits, stop words, the naive stemming quirks `radius`→`radiu`, `https`→`http`, verified against upstream node), documents (description + property names + `$ref` walk + the recursion guard), the fixture vector (`text input` → echo, score 1.5976097391180133 pinned to 1e-9), exact-name-before-coverage, coverage-beats-score, name ×3 / namespace ×0.5 weights (pinned scores), the full-name bonus, empty-query/limit edges, the upstream result-text shape, the definition's name/parameters | ranker + documents + tool definition byte-match upstream behavior on the vectors | `tool_search::tests::*` (11 tests)                 |
| T-07 | Sidecar smoke negative (CI)                           | `node sidecar/smoke.mjs` (CI runs it directly — `.github/workflows/ci.yml`)                       | `tool_search` NOT in `ready.tools` (E5S15: core-native); ready lists 8 extensions (7 + builtin codemode — llama is core-native since E5S16); the gitlab-duo + D13 fixtures drop to 2/2; 90 checks pass | `sidecar/smoke.mjs` (b) / D13 sections             |
| T-08 | Unit: `limit` parse accepts integral floats (round 1) | `src/agent.rs` `tool_search_limit_tests` — `{"limit":8}` / `{"limit":8.0}` / `{"limit":1.0}` / `{"limit":1e19}` / absent; invalid: `8.5` / `0` / `0.0` / `-1` / `-1.0` / `"8"` / `true`| integral floats parse like integers (`8.0` → 8 — upstream `Number.isInteger(8.0)`, the schema says `"type": "number"`); `1e19` saturates to `i64::MAX` instead of erroring; absent → default 8; genuinely non-integral / non-positive / non-number limits → the typed error `limit must be a positive integer`| `agent::tool_search_limit_tests::*` (2 tests)      |
| T-09 | Unit: `await_indirect` re-arms per call (bug round 1) | `src/mcp.rs` `await_indirect_re_arms_per_call` — host with one codemode server; call 1 settles it; call 2 runs while the server is flipped back to `Starting` (a background task settles it after 150 ms)| the SECOND consecutive call waits again (elapsed ≥ the settle delay) instead of the once-per-session instant return — upstream waits on EVERY `tool_search` call (`tool_call` hook → `waitForServers`, `reachesTools: () => "all"`)| `mcp::tests::await_indirect_re_arms_per_call`      |
| T-10 | E2E: float + huge limits on a scripted search         | same Rust-only layout/config as T-02; script: `tool_search {query:"text input", limit:8.0}`, `{query:"echo", limit:8.5}`, `{limit:-1}`, `{limit:"8"}`, `{query:"zzz nothing matches", limit:1e19}`, final text| `8.0` loads `echo` with the byte-exact upstream text (behaves like `limit:8`); `8.5` / `-1` / `"8"` → typed error tool results (the session continues); `1e19` passes the limit gate → `No matching tools found.` (a successful empty result, not a limit error)| `e5s15_scenario_search_float_limit`                |

Notes:

- The ranker is the upstream port (pin 64a15f4): Okapi BM25 (k1 1.2, b
  0.75) over the description with the name (×3) and the namespace (×0.5)
  as separate fields, the full-local-name bonus, the exact-name-first
  rule, coverage-then-score ordering, ties keep document order (stable
  sorts both sides). `shortcut:` the tokenizer has no NFC normalization /
  Unicode word segmentation — the ASCII path (the realistic tool metadata)
  is exact; non-ASCII text tokenizes as whole runs.
- Activation (the core form of the upstream semantics): the MCP host
  declares `tool_search` while any connected, non-hidden tool has
  `codemode`/`deferred` exposure (the upstream `isSearchable` set — the
  core has no codemode until E5S17, so both exposures ride here; upstream
  activates the tool on deferred servers only). EVERY call waits for the
  searchable servers (10 s cap PER CALL — upstream's `tool_call` hook waits
  on each `tool_search`; the cap keeps a dead server from hanging a run),
  ranks, and declares the matches through the host's loaded set
  (the activation record; it survives a server reconnect under the same
  name). Loaded tools join the model's set on the NEXT call (upstream
  `setActiveTools` semantics).
- Pre-existing issue found while building the e2e (NOT introduced by
  WP7, reproduced on the base branch): `--mode rpc` on a Rust-only run
  (packed core-ext + no TS extensions) hangs non-deterministically —
  observed stall points: before `turn_start` and after the assistant
  message; all threads parked (gdb). The headless scenario path is
  unaffected; the declaration e2e therefore uses the sidecar-present rpc
  pattern (the declaration is core-side). Repro: `PI_RUST_CORE_EXT_DIR=<packed>
  PI_RUST_NODE=<fake> pi-rust --mode rpc --agent-dir <dir>` + a prompt on
  stdin (2 of 3 runs hang on the base binary).

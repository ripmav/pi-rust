# E5S15 tool-search core-native (WP7)

Test files: `tests/e5s15_tool_search.rs` (+ the ranker unit vectors in
`src/tool_search.rs` `mod tests` and the sidecar smoke's negative in
`sidecar/smoke.mjs` — their homes; rows T-06/T-07 cross-reference them)
Issue: E5S15 (`docs/epics.md` — tool-search core-native; branch
`feat/e5s15-tool-search`, PR pending)

| ID   | Scenario                                              | Input / setup                                                                                     | Expected result                                                                                                                                                | Test name                                          |
| ---- | ----------------------------------------------------- | ------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------ | -------------------------------------------------- |
| T-01 | Node-free scripted search: ranking + loaded set       | Rust-only layout (packed `core-ext/`, fake `node` marker, clean cwd); agent-dir mcp.json with the stdio fixture at `deferred`; script: `tool_search {query:"text input"}`, `tool_search {query:"mcp fixture"}`, `mcp__fixture__echo {text}`, final text | exit 0 + the sidecar-skip report + no Node spawn; search 1 ranks the fixture `echo` (description + the `text` property name) with the byte-exact upstream result text; search 2 matches both tools' name terms but returns ONLY `counter` (the loaded set excludes `echo` — the upstream `!active` rule); the loaded tool round-trips (`echo:loaded-by-search`) | `e5s15_scenario_search_ranks_and_loads`            |
| T-02 | No match + typed errors                               | same layout/config; script: `tool_search {query:"zzz nothing matches"}`, `{query:""}`, `{query:"echo", limit:0}` | `No matching tools found.` (a successful empty result); `query must not be empty` and `limit must be a positive integer` are typed error tool results (the session continues — never a model-script abort) | `e5s15_scenario_search_no_match_and_typed_errors`  |
| T-03 | Declaration: active when MCP tools are present        | rpc mode (the e5s9 pattern — the declaration is core-side; rust-only rpc hangs pre-existing, see the task log); fixture at `deferred`, gated on the mcp.log `initialized` line; one prompt | the system message `toolsAdded` carries `tool_search` with the upstream parameters (`query` string required + `limit` number, the exact descriptions) and the upstream `TOOL_SEARCH_DESCRIPTION`; the fixture's deferred tools stay undeclared; the `mcp_servers` section names `- mcp__fixture (tool_search)` | `e5s15_rpc_tool_search_declared_when_searchable`   |
| T-04 | Activation: not active without searchable tools       | rpc mode; (a) no mcp.json at all; (b) the fixture at `direct` (gated on connect); one prompt each | (a) no `tool_search` in `toolsAdded`; (b) `mcp__fixture__echo` declared but NO `tool_search` (direct tools are declared already — nothing to search; upstream: no deferred server → the tool stays inactive) | `e5s15_rpc_tool_search_absent_without_searchable_tools` |
| T-05 | Sidecar source-level negative                         | read `sidecar/bridge.mjs` + `sidecar/smoke.mjs`                                                    | no `createToolSearchExtension` / `loadBuiltinToolSearchExtension` / `createBuiltinExtension("tool-search")` in the bridge; the llama/codemode hosting stays; the smoke pins the negative | `e5s15_sidecar_source_drops_tool_search`           |
| T-06 | Unit: the deterministic BM25 vectors                  | `src/tool_search.rs` `mod tests` — tokenizer (camelCase/acronym splits, stop words, the naive stemming quirks `radius`→`radiu`, `https`→`http`, verified against upstream node), documents (description + property names + `$ref` walk + the recursion guard), the fixture vector (`text input` → echo, score 1.5976097391180133 pinned to 1e-9), exact-name-before-coverage, coverage-beats-score, name ×3 / namespace ×0.5 weights (pinned scores), the full-name bonus, empty-query/limit edges, the upstream result-text shape, the definition's name/parameters | ranker + documents + tool definition byte-match upstream behavior on the vectors | `tool_search::tests::*` (11 tests)                 |
| T-07 | Sidecar smoke negative (CI)                           | `node sidecar/smoke.mjs` (CI runs it directly — `.github/workflows/ci.yml`)                       | `tool_search` NOT in `ready.tools` (E5S15: core-native); ready lists 9 extensions (7 + builtins codemode/llama); the gitlab-duo + D13 fixtures drop to 3/3; 90 checks pass | `sidecar/smoke.mjs` (b) / D13 sections             |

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
  activates the tool on deferred servers only). A call waits for the
  searchable servers (the `await_direct` pattern, 10 s cap, once per
  session), ranks, and declares the matches through the host's loaded set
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
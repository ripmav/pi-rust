# E5S17 codemode core-native (WP9)

Test files: `tests/e5s17_codemode.rs` (e2e) + `src/codemode/mod.rs` `mod tests` (unit)
Issue: E5S17 (`docs/epics.md` — the codemode built-in becomes core-native; ADR 0007 / D22)

The e2e runs on the e5s15 Rust-only harness (a packed `core-ext/` + a fake
`node` that marks a spawn): every run asserts the sidecar-skip report and
that no Node process was spawned — the codemode script runs in the embedded
QuickJS sandbox (`rquickjs`), so a Node-free run is the acceptance.

| ID   | Scenario                                              | Input / setup                                                                                          | Expected result                                                                                                                              | Test name                                          |
| ---- | ----------------------------------------------------- | ------------------------------------------------------------------------------------------------------ | -------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------- |
| T-01 | text() + return value, Node-free                       | script `text("alpha"); text("beta"); return "gamma";` on a Rust-only run                                | `Script completed`; the three text items carry the `==> text 1/3 <==`…`3/3` headers (alpha, beta, gamma); `isError` false                     | `e5s17_reference_scripts_run_node_free`            |
| T-02 | nested tool call through the pipeline                  | script `await tools.read({path:"note.txt"})` (file in the run cwd), Rust-only run                       | `len=15` returned; `details.calls` records one `read` call (`status:"ok"`, id `<codemode call id>/<n>`) — the nested call went through `execute_tool_call` | `e5s17_reference_scripts_run_node_free`            |
| T-03 | console.*                                              | script `console.log("line", 42); text("after");`                                                         | the console lines follow in one `<console_output>` block (`line 42`); `after` is a text item                                                   | `e5s17_reference_scripts_run_node_free`            |
| T-04 | store()/load() within a script                         | script `store("k",{v:7}); text("got="+JSON.stringify(load("k")))`                                       | `got={"v":7}` (the write reads back in the same script)                                                                                       | `e5s17_reference_scripts_run_node_free`            |
| T-05 | exit() ends the script                                 | script `text("first"); exit(); text("never");`                                                          | `Script completed` with `first`; `never` never runs                                                                                           | `e5s17_reference_scripts_run_node_free`            |
| T-06 | models catalog reaches the registry                    | script `await models.getModelsOfType("chat")`                                                           | `chat-models=true` (the bundled catalog has chat models)                                                                                       | `e5s17_reference_scripts_run_node_free`            |
| T-07 | image() saves to a temp file                           | script `image("data:image/png;base64,<1x1 png>")`                                                       | `[Image saved to …` + `image/png` label; an image block is in the result content (the path is the only nondeterministic part)                 | `e5s17_image_script_saves_to_temp_file`            |
| T-08 | store()/load() round-trip via session entries          | two codemode calls in one run: the first `store("shared",{n:99})`, the second `load("shared")`          | a `codemode-store` custom session entry carries `{"set":{"shared":{"n":99}}}`; the second script loads `{"n":99}`                             | `e5s17_store_load_roundtrip_via_session_entries`   |
| T-09 | models.classify()/generateImages() → typed E5S11 error | script calls `models.classify({})` and `models.generateImages({})` in try/catch                          | both reject with an error whose message names E5S11 (no stubbed result)                                                                         | `e5s17_models_classify_and_generate_images_are_e5s11` |
| T-10 | blocked permission surfaces in the script              | the `permission-gate` core-ext loaded; script calls `tools.bash({command:"sudo true"})` in try/catch    | the gate blocks the NESTED call; the script catches `BLOCKED: Blocked by extension: Dangerous command blocked …` (`NOT-BLOCKED` never prints)  | `e5s17_permission_gate_blocks_the_nested_call`     |
| T-11 | sidecar no longer registers codemode                   | read `sidecar/bridge.mjs` + `sidecar/smoke.mjs`                                                         | no `loadBuiltinCodemodeExtension` / `createCodemodeExtension` / `createBuiltinMcpApi` in the bridge; the smoke pins `codemode NOT registered`  | `e5s17_sidecar_drops_codemode_builtin`             |
| T-12 | unit: `toCodemodeIdentifier` parity                    | `to_identifier` over the upstream identifier cases                                                       | byte-identical to upstream `toCodemodeIdentifier` (incl. the leading-digit → `_` rule)                                                          | `codemode::tests::identifier_matches_upstream`     |
| T-13 | unit: `// @options:` parsing                           | plain source; source with a leading `// @options: {…}` line                                             | no options → `None`; the options line parses `max_output_tokens`/`timeout_ms` and is stripped from the code                                   | `codemode::tests::parse_source_plain` / `parse_source_options_first_line` |
| T-14 | unit: `// @options:` validation                        | non-JSON options; out-of-range `timeout_ms`/`max_output_tokens`; unknown keys                            | each is a typed error naming the field (upstream `parseCodemodeOptions` rejects)                                                                | `codemode::tests::parse_source_rejects`            |
| T-15 | unit: description + inline budget                      | `description(&tools, true, Some(budget))`                                                               | the tool sections list the callable tools within the estimated-token budget; over-budget tools are dropped (`(N tools not listed)`)            | `codemode::tests::description_lists_tools_and_budget` |

## Notes

- The reference set (T-01…T-07) mirrors the upstream `packages/codemode`
  runtime surface: `text()`/`image()`/`exit()`, the `tools` proxy (nested
  calls), `console.*`, `store()`/`load()`, and the `models.*` catalog. The
  upstream test corpus is not vendored in this tree, so this curated set is
  the pinned acceptance (the orchestrator's pre-decision).
- Wall time is the only nondeterministic part of a deterministic script; the
  e2e asserts the deterministic content (the `contains` pins) rather than an
  exact byte match.
- `codemode.mode` (the `on`/`only` loadout presentation) and the
  `codemode.inlineBudget` setting are wired (config → `Core` →
  `merged_tool_defs`); the `inlineBudget` caps the description's tool
  sections (T-15). The `mode` loadout hiding of direct tool declarations is
  not fully ported (the description lists the callable tools regardless).
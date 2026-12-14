# E5S13 provider wire fidelity (WP14)

Test files: `tests/e5s13_wire_fidelity.rs` (+ the in-crate fixtures in
`src/provider/compat.rs`, `src/provider/openai.rs`, `src/provider/anthropic.rs`,
`src/provider/mod.rs` — their homes; rows T-09..T-13 cross-reference them)
Issue: E5S13 (`docs/epics.md` — provider wire fidelity; branch
`feat/e5s13-wire-fidelity`, PR pending)

| ID   | Scenario                                                       | Input / setup                                                                                             | Expected result                                                                                                                        | Test name                                          |
| ---- | -------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------- |
| T-01 | Compat flags honored on the wire (AC1 + AC4)                    | models.json provider `e5s13wire`: model `compat {thinkingFormat: zai, cacheControlFormat: anthropic}` + `samplingParams {temperature}` + provider `compat {sendSessionAffinityHeaders, promptCacheKeyMode: enabled}`; run `--thinking high` against the mock proxy | request body: `thinking {type: enabled, clear_thinking: false}` + `reasoning_effort: high`; `temperature: 0.5`; `cache_control` marker on the system message; `prompt_cache_key` == the session id; affinity headers `x-session-affinity`/`session_id` == the session id | `e5s13_compat_flags_honored_on_the_wire`           |
| T-02 | `cacheWarming: "off"` strips the cache machinery (AC1)          | same models.json; settings `{"cacheWarming": "off"}`                                                       | no `cache_control` anywhere in the body, no `prompt_cache_key`; the affinity headers still ride (the completions wire does not gate them on caching) | `e5s13_cache_warming_off_strips_cache_fields`      |
| T-03 | Retry succeeds after N failures (AC2)                           | settings `{"retry": {"maxRetries": 2, "baseDelayMs": 20}}`; mock: 500, 502, then 200                       | exit 0; exactly 3 requests (two failures + one success)                                                                                 | `e5s13_retry_succeeds_after_configured_retries`    |
| T-04 | Retry exhaustion after exactly the configured count (AC2)       | settings `{"retry": {"maxRetries": 1, "baseDelayMs": 10}}`; mock: always 500                               | non-zero exit; the typed error names HTTP 500 + "automatic retries exhausted"; exactly 2 requests (initial + 1 retry)                    | `e5s13_retry_exhausted_typed_error_after_exact_count` |
| T-05 | `retry.enabled: false` → one attempt                            | settings `{"retry": {"enabled": false}}`; mock: always 500                                                  | non-zero exit; exactly 1 request                                                                                                          | `e5s13_retry_disabled_single_attempt`              |
| T-06 | Cache stats on the usage event + session entry (AC3)            | mock SSE with `usage.prompt_tokens_details.cached_tokens: 30`; run with `--prompt` + `--print-usage`       | the `usage` event carries `cacheRead: 30`; the session file usage entry carries `usage.cacheRead: 30` (the TUI status bar consumes the same event — pinned by `e5s20_usage_event_renders_status_bar_stats`) | `e5s13_cache_stats_on_usage_event_and_session`     |
| T-07 | Unit: compat merge + collapse + cache-key clamp + affinity      | `src/provider/compat.rs` `mod tests`                                                                        | per-field model→provider→catalog merge; the system-text fold joins with "\n\n" (head + toolsAdded kept); the 64-char clamp; the three affinity header formats | `compat::tests::*` (4 tests)                        |
| T-08 | Unit: the OpenAI wire per compat flag (AC1 fixtures)            | `src/provider/openai.rs` `mod tests` — the mock proxy records the request                                  | zai/qwen/deepseek/openrouter thinking bodies; the mid-convo collapse (flag false folds, true keeps); the anthropic cache-control markers (+ the `1h` ttl, + `cacheWarming: off` stripping); the affinity headers (openai/openrouter/no-session); the prompt-cache key modes + `24h` retention; the `samplingParams` temperature merge | `openai::tests::e5s13_*` (8 tests)                  |
| T-09 | Unit: the Anthropic wire per compat flag (AC1 fixtures)         | `src/provider/anthropic.rs` `mod tests`                                                                     | the system fold (false → top-level fold, true → in-conversation system-role message); adaptive thinking (`forceAdaptiveThinking`); the affinity headers (+ the cache-off stripping); the `1h` ttl; `supportsCacheControlOnTools: false` | `anthropic::tests::e5s13_*` (5 tests)               |
| T-10 | Unit: the retry policy (AC2)                                    | `src/provider/mod.rs` `mod tests` — `status_mock` endpoints                                                | N-then-success; exhaustion after exactly maxRetries; the exponential backoff curve (timed); Retry-After honored; the quota/billing class fails fast; `enabled: false` single attempt; the defaults + `delay_ms` curve + `from_settings` | `provider::tests::e5s13_*` + `e5s13_retry_policy_defaults_and_delay_curve` (8 tests) |
| T-11 | Regression: the WP-904 retry tests re-pinned to the policy      | `src/provider/mod.rs` — 401 fails fast (no retry) + the redaction tests unchanged; the count assertions re-pinned per policy | 401 → key guidance, 1 request; no key/URL-creds leak; the old "one retry" assertions replaced by T-10's policy-driven counts | `provider::tests::wp904_*` (2 kept)                 |
| T-12 | Regression: the errored-turn RPC tests pin the retry settings   | `tests/rpc.rs` — the agent dir gets `{"retry": {"maxRetries": 1, "baseDelayMs": 10}}`                       | the errored turn still settles + the swap gate clears (the tests' intent unchanged; the retry budget is now explicit instead of the WP-904 single retry) | `e5s5_rpc_new_session_works_after_errored_turn`, `e5s5_rpc_new_session_after_errored_turn` (`tests/rpc.rs`) |
| T-13 | Bug round 1: `--thinking off` / `defaultThinkingLevel: "off"` sends the OFF wire shape on the new `thinkingFormat` branches | models.json zai-format reasoning model; run 1 `--thinking off`, run 2 settings `{"defaultThinkingLevel": "off"}` (no flag) | both requests: `thinking {type: disabled, clear_thinking: false}`, no `reasoning_effort` (pre-fix: `enabled` + effort — the slot's `Some("off")` enabled thinking) | `e5s13_bug_round1_thinking_off_sends_off_wire`     |
| T-14 | Bug round 1: `--thinking off` on the Anthropic wire — no thinking block on either branch | catalog `claude-fable-5` (adaptive compat) + `claude-haiku-4-5` (budget), `ANTHROPIC_BASE_URL` → the mock, `--thinking off` | no `thinking` / `output_config` in either request body (pre-fix: adaptive + effort high / `enabled` + 16384 budget)                      | `e5s13_bug_round1_anthropic_thinking_off_no_thinking_block` |
| T-15 | Bug round 1: project-level `retry`/`cacheWarming` honored (WP-1103 merge) | trusted project (`--approve`, cwd) `.pi/settings.json {"retry":{"maxRetries":0},"cacheWarming":"off"}`; mock: 500, then 200 | run 1: exactly 1 request, non-zero exit (pre-fix: 4 = default budget 3 + 1 — the project values were ignored); run 2: no `cache_control` / `prompt_cache_key` | `e5s13_bug_round1_project_settings_honored`        |
| T-16 | Bug round 1 unit: `Some("off")` == `None` for every `thinkingFormat` branch | `src/provider/mod.rs` `mod tests` — all 11 formats + the explicit zai shape                               | `openai_thinking_fields(meta, Some("off"), compat)` equals the `None` result for every format; zai = `disabled`, no effort; `Some("high")` still enables | `provider::tests::e5s13_bug_round1_off_level_is_off_for_every_format` |
| T-17 | Bug round 1 unit: `Some("off")` → no Anthropic thinking block  | `src/provider/anthropic.rs` `mod tests` — adaptive compat + the budget driver, level `Some("off")`        | no `thinking` / `output_config`, default `max_tokens` (pre-fix: adaptive + effort / `enabled` + budget — the budget branch is the E5S2-era twin of the same root cause) | `anthropic::tests::e5s13_bug_round1_off_level_sends_no_thinking_block` |

Notes:

- Bug round 1 (this fix round): the "off" level rides the driver slot as
  `Some("off")` on every path (`--thinking off`, `defaultThinkingLevel`,
  RPC/TUI set + cycle) — the field builders now filter it to `None` (the
  off wire shape), and the retry/cache-warming wire state is resolved once
  from the MERGED settings (`provider::wire_policy`, carried in
  `Core::wire_policy`) instead of re-reading the agent-dir `settings.json`
  at every driver build — the project-level values (WP-1103) are honored.


- The typed no-ops (AC1's "or its typed no-op documented" branch): strict
  tools (`supportsStrictMode`/`supportsStrictTools` — upstream applies
  `strict` only to JSON-schema constrained tools; v0 declares none),
  grammar tools (`supportsOpenAIGrammarTools` — no grammar-constrained
  tools in v0), `supportsFinishReason` (response-side; the v0 drivers
  already infer stop/tool-use at stream end), `supportsTemperature` (no
  Anthropic temperature producer in v0) — documented in
  `src/provider/compat.rs` + the README wire-fidelity section.
- `toolChoice` (AC4): no v0 producer (upstream's is SDK-level
  `SimpleStreamOptions`) — the bridge `provider_stream` options carry it
  on the wire shape; documented gap in the README section.
- The models.json thinking-metadata fix (a models.json model with
  `reasoning: true` + `thinkingLevelMap` now streams its thinking level —
  the entry was previously dropped) is pinned by T-01 (the zai fixture
  runs `--thinking high` through a models.json model).
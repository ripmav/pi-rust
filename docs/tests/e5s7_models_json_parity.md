# E5S7 models.json full field parity + endpoint breadth (WP16)

Test files: `src/models_json.rs` (in-crate — the homes of the field unit
tests and the per-family e2e; also ALL fix-round-2 tests), `tests/extension_bridge.rs` (the re-pinned
E3S1 typed-rejection test), `src/registry.rs` + `src/model.rs` (the
`cost.tiers` data surface — pinned from the `models_json` tests),
`src/provider/compat.rs` + `src/provider/openai.rs` (the fix-round-1
regressions — compat layering/merges, the by-level sampling seam),
`src/provider/mod.rs` (fix-round-2: the documented catalog-path residual
comment — no test there)
Issue: E5S7 (`docs/epics.md` — models.json full field parity + endpoint
breadth; branch `feat/e5s7-models-json`, PR pending)

Upstream reference: `upstream/packages/coding-agent/docs/models-configuration.md`
(pin `64a15f4`) + `src/core/provider-composer.ts` / `model-config.ts`
(the `applyModelsJson` / `modelFromJson` / `applyModelOverride` /
`withConfiguredAuth` / `calculateCost` semantics).

| ID   | Scenario                                                       | Input / setup                                                                                             | Expected result                                                                                                                        | Test name                                          |
| ---- | -------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------- |
| T-01 | Full field surface parses (Scope 1)                             | models.json provider with `name`/`headers`/`authHeader`/`modelOverrides` + a model with `api`/`baseUrl`/`headers`/`inputLimits`/`cost.tiers`/`promptCache`/`samplingParamsByThinkingLevel`/`compat` | every field lands in the typed structs; the model-level `api`/`baseUrl` win over the provider's                                          | `models_json::tests::e5s7_full_field_surface_parses` |
| T-02 | Load-time upstream validations                                  | oauth `github`; oauth without baseUrl; a provider with only `name`; a model with no api anywhere; `contextWindow`/`maxTokens` 0; input modality `video`; a modelOverrides-only provider | typed `Schema` errors naming the field (upstream `applyModelsJson`/`modelFromJson` messages); the modelOverrides-only provider loads     | `models_json::tests::e5s7_load_validations`         |
| T-03 | `cost.tiers` selection (Scope 1)                                | base rates + two tiers; requests below/at/above the thresholds; cache tokens count toward the request input | the highest strictly-matching `inputTokensAbove` prices the FULL request (upstream `calculateCost`); `Usage::cost_usd` prices with the tier rates; no tiers = base rates | `models_json::tests::e5s7_cost_tiers_select_rates` |
| T-04 | `modelOverrides` apply over the effective registry (Scope 1)    | models.json `modelOverrides` for a bundled catalog model (`claude-fable-5`) + an unknown id               | scalars replace, `cost`/`inputLimits`/`promptCache` merge field by field (nested `images.resize`), the unknown id is ignored, other catalog models untouched | `models_json::tests::e5s7_model_overrides_apply`  |
| T-05 | `inputLimits` enforced (Scope 1)                                | limits with `maxRequestBytes` 100 + image caps; oversized text convo; 1/2/3-image messages                 | typed errors naming the violated cap; the frozen catalog's own `inputLimits`/`cost.tiers` parse into the typed surface                  | `models_json::tests::e5s7_input_limits_enforced`   |
| T-06 | Header chain + `authHeader` on the wire (Scope 1)               | provider + model `headers` with `$ENV_VAR` values, `authHeader: true`; stream through the mock            | both headers ride resolved (`x-provider: env-key`, `x-model: model-value`); exactly ONE `Authorization: Bearer <key>` (the driver's default bearer yields to the explicit header) | `models_json::tests::e5s7_headers_and_auth_header_on_the_wire` |
| T-07 | `!command` header value is a typed rejection (D12)              | provider header value `!curl evil`                                                                        | typed error "shell commands are not supported" naming the layer — never executed                                                        | `models_json::tests::e5s7_command_header_value_is_typed_rejection` |
| T-08 | `oauth` typed rejection (Scope 1)                               | provider with `oauth: "radius"` + baseUrl (load-valid)                                                     | load OK; `build_driver` rejects with "the core cannot run that login flow" (no radius login in the core)                                | `models_json::tests::build_driver_requires_base_and_key` |
| T-09 | Dispatch per effective api (Scope 4)                            | provider api `openai-completions` + a model-level `api: anthropic-messages`                                | `build_driver` returns the Anthropic driver for the model-level api, the OpenAI driver for the provider's                                | `models_json::tests::build_driver_dispatches_per_effective_api` |
| T-10 | e2e: openai-completions family (the E3S1 baseline stays green)  | models.json provider, api `openai-completions`, mock SSE proxy                                             | the turn streams "ok" through `POST {base}/chat/completions`                                                                             | `models_json::tests::e5s7_e2e_openai_completions_family` |
| T-11 | e2e: openai-responses family                                    | api `openai-responses`; responses SSE events                                                               | the turn streams "ok" through `POST {base}/responses`                                                                                   | `models_json::tests::e5s7_e2e_openai_responses_family` |
| T-12 | e2e: anthropic-messages family                                  | api `anthropic-messages`; messages SSE events                                                              | the turn streams "ok" through `POST {base}/v1/messages` (x-api-key auth)                                                                 | `models_json::tests::e5s7_e2e_anthropic_messages_family` |
| T-13 | e2e: google-generative-ai family                                | api `google-generative-ai`; candidates SSE                                                                 | the turn streams "ok" through `POST {base}/models/{id}:streamGenerateContent?alt=sse`                                                    | `models_json::tests::e5s7_e2e_google_generative_ai_family` |
| T-14 | e2e: mistral-conversations family                               | api `mistral-conversations`; conversations SSE                                                             | the turn streams "ok" through `POST {base}/v1/chat/completions`                                                                          | `models_json::tests::e5s7_e2e_mistral_conversations_family` |
| T-15 | e2e: typesafe-system-one family                                 | api `typesafe-system-one`; JSON `{answers, usage}` response                                                | the classifier answer text renders through `POST {base}/systemone`                                                                       | `models_json::tests::e5s7_e2e_typesafe_system_one_family` |
| T-16 | e2e: bedrock-converse-stream family                             | api `bedrock-converse-stream`; AWS env credentials; the provider `baseUrl` endpoint override; AWS event-stream mock | the turn streams "ok" through `POST {base}/model/{id}/converse-stream`                                                                   | `models_json::tests::e5s7_e2e_bedrock_converse_stream_family` |
| T-17 | bedrock typed rejections                                        | no AWS env credentials; `authHeader: true` on the SigV4 wire; a literal `Authorization` header in the chain | typed errors naming the missing env var / "SigV4-owned" — no crash, no silent no-auth, never two Authorization headers | `models_json::tests::e5s7_bedrock_without_env_credentials_is_typed` + `models_json::tests::e5s7_bedrock_explicit_authorization_header_is_typed` (fix round 1) |
| T-18 | `samplingParamsByThinkingLevel` on the wire (Scope 2 verify)    | model with `samplingParams {temperature 0.5}` + `...ByThinkingLevel {high: 0.9}`, level `high`             | the request body carries `temperature: 0.9` (the level's params merge over the base) + the mapped `reasoning_effort`                    | `models_json::tests::e5s7_sampling_params_by_thinking_level_on_the_wire` |
| T-19 | Ownership rules under wire-API breadth (Scope 4, no regression) | models.json providers: new/openai-completions, anthropic-messages, unknown api, builtin-name collision, gateway precedence | anthropic-messages is core-native now; an unknown api is not; the bundled-catalog-wins + gateway-precedence rules (E2S1/E5S6 bug round 1) hold | `models_json::tests::owner_rules` (re-pinned)     |
| T-20 | Driver-build typed errors (no regression)                       | missing baseUrl; unknown api; `!command` apiKey; no apiKey → auth.json store                                | typed errors; the stored-credential provider builds                                                                                     | `models_json::tests::build_driver_requires_base_and_key` (extended) |
| T-21 | The E3S1 solheim e2e stays green                                | the WP-1401/E3S1 solheim case (mock OpenAI SSE, sidecar degraded)                                           | unchanged — the run streams through the core driver                                                                                       | `tests/extension_bridge.rs` (the E3S1 solheim tests) + `models_json::tests::build_driver_streams_through_mock_with_env_key` |
| T-22 | E3S1 typed-rejection test re-pinned to the new semantics        | models.json provider with an api the core has no driver for (`some-future-api`)                             | exit 1; the typed error names the unsupported api ("which the core cannot stream"); no crash (the old fixture's `anthropic-messages` is core-native since E5S7) | `tests/extension_bridge.rs::models_json_non_native_api_is_typed_error` (re-pinned) |

Notes:

- Hermetic: the per-family e2e tests run against the in-crate mock proxy
  (`crate::provider::mock` — no real provider traffic); the bedrock family
  uses the env-credential seam + the AWS event-stream framing the driver
  parses.
- The header chain ordering (model < provider < modelOverrides <
  definition, per key) follows upstream `resolveCompatibilityRequestConfig`
  + `rawModelHeaders`; an explicit `authorization` entry replaces the
  driver's default auth instead of duplicating it (upstream
  `withConfiguredAuth`).
- `images.resize` (maxWidth/maxHeight/maxBytes/jpegQuality) parses +
  validates + merges (T-04) but is NOT enforced — enforcement needs an
  image codec; no std-first dependency exists (flagged in the story
  report). The enforced caps are `maxRequestBytes` +
  `images.maxPerMessage`/`maxPerRequest` (T-05), measured at the
  `model_call` seam (the serialized conversation payload — the dominant
  term of the provider request body).
- The azure-openai-responses / openai-codex-responses variants stay typed
  rejections (azure needs deployment routing, codex a ChatGPT account —
  neither has a models.json seam yet); documented in `SUPPORTED_APIS`.

## Fix round 1 (WP16 bug review — 8 findings: 3 MED, 5 LOW)

Each finding verified against the pinned upstream first; all 8 confirmed
(7 fixed + 1 documented residual). Regressions:

| ID   | Finding                                                                                     | Fix                                                                                                                              | Regression test                                                                                       |
| ---- | ------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------- |
| F-01 | MED 1 — `$!` resolved to `$!` instead of `!`                                                 | `resolve_template`'s `Some('!')` arm pushes `!` and skips 2 (upstream `parseConfigValueTemplate`: `$`/`!` escapes identical)      | `models_json::tests::resolve_template_upstream_semantics` (extended: `$!`, `pass$!word`, `$!$!`, `$!$ENV`) |
| F-02 | MED 2 — literal `Authorization` header rode the SigV4 bedrock wire (two auth headers)       | bedrock arm rejects an explicit `authorization` entry in the header chain (`has_explicit_authorization`, case-insensitive) — typed  | `models_json::tests::e5s7_bedrock_explicit_authorization_header_is_typed` (incl. a non-auth chain false-positive check) |
| F-03 | MED 3 — `modelOverrides.compat` never reached any wire                                       | `compat::resolve` overlays the override compat layer on top (catalog ← provider ← model ← modelOverrides; one fix, all build paths) | `compat::tests::resolve_overlays_model_overrides_compat_on_top` (incl. a sibling-id no-leak check)      |
| F-04 | LOW 4 — the map's "off" entry never applied at the default level                             | `level.as_deref().unwrap_or("off")` for the by-level block only (the default run leaves the slot `None`)                          | `openai::tests::e5s7_sampling_params_by_level_off_applies_at_default_level` (default slot == explicit `off`; non-off unaffected) |
| F-05 | LOW 5 — override-layer nested merges replaced wholesale                                      | (a) `Compat::merge` merges `chat_template_kwargs`/`args` per top-level key (upstream `mergeCompat` spread); (b) `samplingParamsByThinkingLevel` merges per level (upstream `mergeSamplingParamsByThinkingLevel`, fixed level list — unknown override keys dropped, parity) | `compat::tests::merge_chat_template_objects_merge_per_key` + `models_json::tests::e5s7_model_overrides_sampling_by_level_merge_per_level` |
| F-06 | LOW 6 — an empty env var resolved to an empty value                                          | `Ok(v)` with `v.is_empty()` counts as unset → typed resolve error (upstream `resolveEnvConfigValue`'s falsy-`""` chain); the message drops the misleading "apiKey references" prefix | `models_json::tests::resolve_template_upstream_semantics` (extended: empty var in `$NAME` + `${NAME}` forms) |
| F-07 | LOW 7 — gateway-collision ids: the models.json entry's metadata was ignored                  | `ModelRegistry::set_model` + `ModelsJson::effective_registry` (the `Core::registry` rule, now testable without a `Core`): gateway-provider ids take the models.json entry in place of a colliding bundled one (upstream `applyModelsJson` replaces); `modelOverrides` apply on top; non-gateway collisions keep the bundled entry (E2S1) | `models_json::tests::e5s7_gateway_collision_entry_replaces_bundled_in_effective_registry` (real `opencode/beam-free` collision; override order; E2S1 counter-case) + `registry::tests::set_model_replaces_an_existing_entry` |
| F-08 | LOW 8 — sidecar extension models bypass `inputLimits`                                        | **Documented residual (no code fix)** — the bridge protocol carries no limit data for extension-registered models; enforcing would need the extension protocol to advertise limits first (structural v0 shape). Plugin models ARE covered (`plugins.all_models()` rides the effective registry). Noted at the enforcement seam (`agent.rs` `model_call`). | — (documented; no enforcement path exists to test)                                                    |

Fix-round checks: `cargo test --workspace` green (1117 passed), `cargo fmt`
clean, `cargo clippy --all-targets` — no new warnings vs the base
(38 = 38; the `agent.rs:13` orphaned-doc-comment warning pre-exists).

## Fix round 2 (WP16 bug re-review — 3 LOW + 1 scope observation)

All 7 fix-round-1 fixes re-verified correct; the re-review returned 3 LOW
bugs + 1 scope observation. All 4 confirmed against the code and fixed
(the scope one as a quick/safe fix; its catalog-path sibling documented as
a residual).

| ID   | Finding                                                                                     | Fix                                                                                                                              | Regression test                                                                                       |
| ---- | ------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------- |
| R2-01 | LOW — gateway-collision duplicate ids: a gateway provider listing the same id twice → `effective_registry`'s `set_model` loop applied both (LAST won in the registry) while the wire (`owner()`/`model()`/`build_driver` — `find`: FIRST) ran the first — re-creating the LOW 7 misalignment | dedupe `gateway_entries` by provider/id keeping the FIRST occurrence (`BTreeSet` seen-filter), mirroring `owner()`'s `find` | `models_json::tests::e5s7_gateway_duplicate_id_resolves_to_first_occurrence` (both entries reach the merge; wire == registry == first) |
| R2-02 | LOW — per-level sampling merge on a non-object override: `{"samplingParamsByThinkingLevel": {"low": null}}` wiped a base `{"low": {...}}` (`merge_objects`' replace arm); upstream's spread of a non-object contributes nothing — the base survives | `merge_sampling_params_by_level`: only object values merge (`.filter(\|v\| v.is_object())`); a non-object level with no base stays absent (wire-equivalent to upstream's `{}`) | `models_json::tests::e5s7_model_overrides_sampling_by_level_non_object_keeps_base` (null/number/string levels keep the base / stay absent; object levels still merge) |
| R2-03 | LOW (test-only) — the MED-2 regression's X-Trace negative case was not hermetic: the sibling bedrock e2e test sets `AWS_ACCESS_KEY_ID`+`AWS_SECRET_ACCESS_KEY` in-process (parallel `cargo test`) → `build_driver` returns `Ok` → `unwrap_err()` panics (deterministic in an AWS-credentialed shell) | `remove_var` both vars before the X-Trace case (mirror the sibling's `remove_var` hermeticism); `e5s7_bedrock_without_env_credentials_is_typed` hardened the same way at its start | the two bedrock rejection tests, verified green WITH the AWS creds set in the shell env |
| R2-04 | scope — `modelOverrides` wire-gap: `reasoning`/`thinkingLevelMap`/`maxTokens`/`samplingParams`/`samplingParamsByThinkingLevel` merged into the registry by `apply_model_override`, but `build_driver` read them from the RAW entry — an override for them was silently ignored on the wire (binding Scope 1: `modelOverrides` honored; same class as MED 3) | `build_driver` applies the provider's override for the model id to the entry (the SAME `apply_model_override` the registry uses — wire/registry merges cannot diverge) and reads the five fields from the result; `compat` still layers via `compat::resolve` (MED 3); unlisted models keep the registry's "unknown ids ignored" rule | `models_json::tests::e5s7_model_overrides_thinking_and_sampling_on_the_wire` (entry carries NO thinking/sampling data; the mock wire shows the override's `reasoning_effort` + by-level `temperature` merged over its `samplingParams` per key) |

Residual (R2-04 sibling, documented — `src/provider/mod.rs`
`build_provider_keyed` doc comment): the CATALOG path builds drivers from
the BUNDLED registry (`ThinkingMeta::for_model`, no sampling data attached)
and never consults the effective registry — a `modelOverrides` entry
targeting a bundled-catalog model (an override-only provider, or a
non-gateway shadowing provider whose id `owner()` declines) still does not
ride the wire. Closing it needs the effective registry threaded through the
catalog dispatch (E5S6/E5S13 driver machinery) — structural, flagged for
the orchestrator, not forced.

Fix-round checks: `cargo test --workspace` green (1120 passed, 2 ignored),
`cargo fmt` clean, `cargo clippy --all-targets` — ZERO warnings mentioning
the touched files (`src/models_json.rs`, `src/provider/mod.rs`; every
warning in the full output pre-exists in other files).

## Fix round 3 (WP16 final re-review — 1 LOW, test-only)

All production fixes + the scope fix verified correct; the final re-review
returned 1 LOW bug (test-only). Confirmed and fixed.

| ID   | Finding                                                                                     | Fix                                                                                                                              | Regression test                                                                                       |
| ---- | ------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------- |
| R3-01 | LOW (test-only) — R2-03's hermetic fix left the three bedrock tests racing on the shared `AWS_ACCESS_KEY_ID`/`AWS_SECRET_ACCESS_KEY` vars under parallel `cargo test` (`std::env` is process-global), in BOTH directions: the e2e test's `set_var` landing in a rejection test's remove→build gap → `build_driver` `Ok` → `unwrap_err()` panics; a rejection test's `remove_var` landing between the e2e test's `set_var` and its build → the e2e build fails on absent credentials → panics | test-module-only serialization: a shared `static AWS_ENV_LOCK: std::sync::Mutex<()>` (poison-recovering `lock_aws_env` helper) held to the end of each test body — `e2e_family` locks when `env` is non-empty (only the bedrock family), both rejection tests lock at their start; the R2-03 remove-at-start hermeticism is kept (covers a panic that leaked the vars). No production code touched | the same three tests (`e5s7_e2e_bedrock_converse_stream_family`, `e5s7_bedrock_without_env_credentials_is_typed`, `e5s7_bedrock_explicit_authorization_header_is_typed`), run together with default `--test-threads` — no interleaving possible |

Fix-round checks: `cargo test --workspace` green, `cargo fmt` clean,
`cargo clippy --all-targets` — no new warnings.
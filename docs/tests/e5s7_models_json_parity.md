# E5S7 models.json full field parity + endpoint breadth (WP16)

Test files: `src/models_json.rs` (in-crate — the homes of the field unit
tests and the per-family e2e), `tests/extension_bridge.rs` (the re-pinned
E3S1 typed-rejection test), `src/registry.rs` + `src/model.rs` (the
`cost.tiers` data surface — pinned from the `models_json` tests)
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
| T-17 | bedrock typed rejections                                        | no AWS env credentials; `authHeader: true` on the SigV4 wire                                                | typed errors naming the missing env var / "SigV4-owned" — no crash, no silent no-auth                                                    | `models_json::tests::e5s7_bedrock_without_env_credentials_is_typed` |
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
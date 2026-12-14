# E5S11 classifier + image models (WP15)

Test files: `tests/e5s11_classifier_images.rs` (e2e) + `src/provider/system_one.rs` / `src/provider/images.rs` / `src/registry.rs` / `src/codemode/execute.rs` `mod tests` (unit)

The e2e runs on the e5s17 Rust-only harness (a packed `core-ext/` + a fake
`node` that marks a spawn) with the `{PROVIDER}_BASE_URL` env override
pointing at a local mock endpoint — no real provider traffic, no API keys
(the credential is an `auth.json` api-key entry written per run). The
`models.classify()`/`generateImages()` validation gate lives in the e5s17
suite (`docs/tests/e5s17_codemode.md` T-09/T-31/T-32).

| ID   | Scenario | Input / setup | Expected result | Test name |
| ---- | -------- | ------------- | --------------- | --------- |
| T-01 | e2e: `models.classify()` — the docs example on a mock classifier endpoint | script: `getModelOfType("classifier","typesafe","jev-latest")` + `classify(jev, { state, questions: {approved: bool, sentiment: choice} })`; `TYPESAFE_BASE_URL` = mock; auth.json api-key | the mock sees `POST /systemone` + `authorization: bearer e2e-classify-key` + `{model:"jev-latest", state, questions}` with the bool question mapped to the wire `noul` type (the choice question untouched), exactly one hit; the script receives the result: `answers.approved = {type:"bool", probability:0.97}`, the choice answer with its probabilities/confidence, `usage {input:42, output:7, totalTokens:49, cost.total:0}` (jev-latest carries no catalog price) | `e5s11_classify_hits_the_mock_endpoint_with_the_upstream_request_shape` |
| T-02 | e2e: a classifier provider failure settles as the error result | the mock answers `{"error":"model overloaded"}` (a 2xx body with an `error` field) | the script's `result.stopReason` is `"error"` and `errorMessage` carries the wire error — classify never throws on provider errors (upstream `classifierErrorResult`) | `e5s11_classify_provider_failure_settles_as_the_error_result` |
| T-03 | e2e: `models.generateImages()` — the fixture image reaches the script | script: `getModelOfType("image","openrouter","google/gemini-2.5-flash-image")` + `generateImages(painter, { input: [text block] })` + `image(block)` for the output; `OPENROUTER_BASE_URL` = mock; auth.json api-key | the mock sees `POST /chat/completions` + bearer + `{model, messages:[{role:"user", content:[text]}], stream:false, modalities:["image","text"]}` (the modalities from the catalog entry's output); the script receives `output` = the text block + the image block (`mimeType:"image/png"`, the 1x1 PNG fixture's base64), `usage {input:10, output:4}`; the `image()` call attaches the block to the codemode result content | `e5s11_generate_images_returns_the_fixture_image_to_the_script` |
| T-04 | e2e: the registry resolves the classifier/image roles from the frozen catalog | script: `getAvailableOfType("classifier")` / `("image")` + `getModelOfType` for jev-latest and the painter + an unknown classifier id | 73 classifier / 72 image entries (the frozen snapshot after the per-`provider/id` dedupe — the audit's dynamic counts were 81/74); jev resolves on `typesafe-system-one`, the painter on `openrouter-images`, every listed entry carries its role; an unknown id resolves `undefined` | `e5s11_registry_lists_the_frozen_catalog_classifier_and_image_roles` |
| T-05 | unit: the System One classify wire request/parse | `classify_post` against the in-crate mock: a host-built `{model, state, questions}` body, a `{answers, usage}` response | `POST /systemone` + bearer auth; the body rides unchanged; `answers`/`usage` parse; a 2xx body with an `error` field is a typed error (never a silent empty result) | `provider::system_one::tests::classify_post_sends_the_wire_request_and_parses_the_body` + `classify_post_error_field_is_typed` |
| T-06 | unit: the OpenRouter images wire request/parse + usage | `generate_images_post` against the in-crate mock: a text content block, `["image","text"]` modalities, a chat-completion response with an `images` data URL | `POST /chat/completions` + bearer; `{model, messages, stream:false, modalities}` pinned; the message content/images parse; `parse_usage` splits the cache tokens (`cached_tokens` minus `cache_write_tokens`) and prices from the catalog rates (per million); no usage object → no usage | `provider::images::tests::posts_the_chat_completions_request_and_parses_the_body` + `usage_parsing_splits_cache_tokens_and_prices` |
| T-07 | unit: the frozen snapshot carries the roles | the committed `catalog/data/*.json` counted the build.rs merge way (name-sorted files, last `provider/id` wins) vs `ModelRegistry::bundled()` | 73 classifier / 72 image entries in both counts; `openai/gpt-6-luna` resolves as chat (its classifier entry is shadowed by the chat twin in the dedupe); `typesafe/jev-latest` resolves as classifier on `typesafe-system-one`; the painter as image on `openrouter-images` with `output ["image","text"]`; a chat model carries no output modalities | `registry::tests::classifier_and_image_roles_match_the_snapshot` + `resolves_classifier_and_image_entries` |
| T-08 | acceptance 4: no registry-stub remnants | read `sidecar/bridge.mjs`, `sidecar/api.mjs`, `src/codemode/execute.rs` | the bridge carries no `modelRegistryStub` reference; api.mjs exports no stub object; the core's typed E5S11 error constants are gone (the seams are live) | `e5s11_no_model_registry_stub_remnants` |

## Notes

- Hermetic by construction: every run gets a fresh agent dir (auth.json
  credential) and a local mock proxy; the `{PROVIDER}_BASE_URL` override is
  the same e2e seam the chat drivers' tests use (`tests/rpc.rs`).
- The catalog dedupe fact behind T-04/T-07: 6 model ids ride two api groups
  in the frozen snapshot (`openai/gpt-6-luna` classifier+chat, 5 openrouter
  ids chat+image). The registry keeps ONE entry per `provider/id` (build.rs,
  last group wins) — so the classifier count is 73, not the file-level 74,
  and `gpt-6-luna` is a chat model in pi-rust (documented in docs/codemode.md
  §Limits).
- The v0 wire coverage: the System One classify wire serves the catalog's
  `typesafe-system-one` classifiers; `cloudflare-workers-ai-system-one` and
  `openai-decisions` classifier models settle with an error result (no driver
  yet); classify image input (`compat.imageInput` forms) rejects; calls run
  serially (upstream: at most four at once); the call usage is not added to
  the tool-result session-cost accounting.
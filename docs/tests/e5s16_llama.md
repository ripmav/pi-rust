# E5S16 llama core-native provider (WP8)

Test files: `tests/e5s16_llama.rs` (+ the client/HF-parser unit vectors in
`src/provider/llama.rs` `mod tests` — their home; row T-07 cross-references
them; the sidecar source-level negative in `sidecar/bridge.mjs` +
`sidecar/smoke.mjs` — row T-06; the `extension_bridge.rs` re-pins
`wp1005_sidecar_llama_builtin_removed_pin` + the `wp1405` extension-count
drop — row T-08)
Issue: E5S16 (`docs/epics.md` — llama core-native provider; ADR 0007 / D22;
branch `feat/e5s16-llama`, PR pending)

| ID   | Scenario                                              | Input / setup                                                                                          | Expected result                                                                                                                              | Test name                                          |
| ---- | ----------------------------------------------------- | ------------------------------------------------------------------------------------------------------ | -------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------- |
| T-01 | Node-free catalog stream (cache hit)                  | Rust-only layout (packed `core-ext/`, fake `node` marker, clean cwd); mock llama.cpp router (Rust `TcpListener` mock — the e5s12 pattern) with one `loaded` catalog model; `--provider llama --model <catalog>` | exit 0 + the sidecar-skip report + no Node spawn; the streamed response lands in the transcript; ONE `/v1/chat/completions` request with the catalog model id and `Bearer local` (the upstream default key); NO `POST /models` (a catalog hit downloads nothing); `GET /models` consulted | `e5s16_catalog_model_streams_end_to_end`           |
| T-02 | Node-free tool-call stream                            | same layout; the mock's first chat response is an OpenAI `tool_calls` delta (`read` on a fixture file), the second (carrying the tool result) the final text | exit 0; the `read` tool executes (the session `toolResult` carries the file content); the final text lands; TWO chat requests, the second's `messages` include a `tool` role | `e5s16_tool_call_streams_end_to_end`               |
| T-03 | `LLAMA_API_KEY` seam                                  | same layout; `LLAMA_API_KEY=sk-llama-test`                                                              | the chat request carries `Bearer sk-llama-test` (upstream `credential?.key ?? env LLAMA_API_KEY ?? "local"`)                                  | `e5s16_llama_api_key_env_reaches_the_server`       |
| T-04 | Download path (cache miss) + progress                 | same layout; `--model org/test-repo` (bare GGUF spec); mocked HF endpoint (`LLAMA_HF_BASE_URL`) serving `details` (Q4_K_M shards + Q8_0 + mmproj); the router starts WITHOUT the model and serves the download (`POST /models` → `downloading` progress → `loaded`, SSE events) | exit 0; ONE `POST /models` with `org/test-repo:Q4_K_M` (the HF-resolved quantization — Q4_K_M "recommended"); progress lines `Downloading model — 400 B / 1000 B (40%)` on stderr (the status-line stand-in for the upstream progress UI); the reloaded-catalog model (`org/test-repo:Q4_K_M`) streams | `e5s16_download_path_progress_and_select`          |
| T-05 | Typed errors                                          | (a) `--model not-a-model` (no slash); (b) `--provider llama` with no `--model`; (c) `LLAMA_BASE_URL` at a closed port | (a) exit 1 `not in the llama.cpp server catalog`; (b) exit 1 `--provider llama requires --model`; (c) exit 1 `Could not reach llama.cpp server at …` (the upstream connection-error shape) | `e5s16_typed_errors`                               |
| T-06 | Sidecar source-level negative                         | read `sidecar/bridge.mjs` + `sidecar/smoke.mjs`                                                         | no `llamaExtensionFactory` / `loadBuiltinLlamaExtension` / `createBuiltinExtension("llama")` in the bridge; the codemode hosting was removed in E5S17 too (core-native `src/codemode/`); the smoke pins `llama.cpp NOT advertised` and drops the old positive registration check | `e5s16_sidecar_drops_llama_builtin`                |
| T-07 | Unit: the client + HF parsers                         | `src/provider/llama.rs` `mod tests` — URL normalize (strip hash/search/trailing `/v1`), `formatBytes`, the progress-line render, `parseLoadProgress` (stage position), `parseDownloadProgress` (sums every `{done,total}`), the SSE frame splitter, `modelIsSelectable` (loaded/sleeping/autoload-preset rules), the hand-written `quantization_of` matcher (upstream regex vectors), shard-suffix strip, `parseHuggingFaceModel`, `payloadError`, the rate-limit `t=` parse, `urlencode`, the HF `details` hit/miss/rate-limit against an in-test mock, plus the bug-round-1 regression vectors (unicode shard-suffix/UD- prefix no-panic, saturating download-progress sums, the bounded download wait against a stalled router, the watch-request no-timeout seam, HF shard-size-sum saturation against a
mock serving two u64::MAX Q4_K_M shards (bug round 2)) | the ports byte-match upstream behavior on the vectors (the quantization matcher reproduces `QUANTIZATION_PATTERN` without a regex dep); a 404 `details` is the typed payload error; a 429 names the `retry in Ns` delay; the bug-round vectors hold (no panic / typed errors / bounded wait / saturating HF total) | `llama::tests::*` (20 tests)                       |
| T-08 | Sidecar runtime negative + count drop (CI)            | `node sidecar/smoke.mjs` (CI runs it directly — `.github/workflows/ci.yml`); `cargo test --test extension_bridge` | the smoke: `llama.cpp` NOT in `ready.providers`, ready lists 7 extensions (no builtins — codemode is core-native since E5S17), the gitlab-duo + D13 fixtures drop to 1/1, 90 checks pass; the extension_bridge re-pin: the switch to `llama.cpp` returns `switched:false` with no `model_change`, and the `wp1405` ready count drops 4 → 3 | `sidecar/smoke.mjs` + `wp1005_sidecar_llama_builtin_removed_pin` / `wp1405_register_mcp_server_not_hosted_pin` |
| T-09 | Failed download is a typed error (bug round 1 #2)     | same layout; the mock router accepts `POST /models` but the entry surfaces FAILED in the catalog (`{"value":"failed","failed":true,"exit_code":1}`) with NO `download_failed` SSE event; `--model org/test-repo` (HF endpoint unreachable → warn-and-proceed) | exit 1 `Model exited with code 1` (the typed `load_failure`); NO chat request (no driver built for the failed model — the repro streamed exit 0) | `e5s16_failed_download_is_a_typed_error`           |

Notes:

- The wire is OpenAI `chat/completions` at `{server}/v1` — the driver is the
  built-in `OpenAiDriver` (upstream `provider.ts` maps llama models to
  `api: "openai-completions"`), so there is no new wire code and no new
  `ProviderDriver` variant. The sync `build_provider` entry point runs the
  async catalog resolution on a worker-thread runtime (the `src/oauth.rs`
  `block_on` pattern — the caller may be inside a tokio context).
- Contract (upstream — there is NO server spawn anywhere upstream): the
  llama.cpp server is user-provided/already-running (`LLAMA_BASE_URL`,
  default `http://127.0.0.1:9931`); the core only talks to it. Pure HTTP
  (reqwest/rustls) → cross-platform by construction (nothing
  platform-specific to gate); an unreachable server is the typed
  `Could not reach llama.cpp server at …` error. A real GGUF download is a
  manual smoke, not a CI test (the router fetches server-side; the client
  contract is mocked in T-01/T-04).
- Server URL precedence: the stored `llama` credential's `env.LLAMA_BASE_URL`,
  then the `LLAMA_BASE_URL` env var, then the default (upstream
  `credentialServerUrl`/`resolveServerUrl`). Key precedence: `--api-key`
  override, then the stored/env api key, then `"local"`.
- `LLAMA_HF_BASE_URL` is the e2e/test seam for the HuggingFace client (the
  `*_BASE_URL` precedent — `KIMI_BASE_URL`/`OPENAI_BASE_URL`: "for local/mock
  endpoints — no real provider traffic"); unset → `https://huggingface.co`.
- Bug round 1 (WP8 review verdict): the download wait is bounded by
  `DOWNLOAD_WAIT_TIMEOUT` (30 min, typed "did not progress" error — the unit
  test exercises the injectable `download_and_wait_within` deadline with a
  short cap); the SSE watch request carries no request timeout (reqwest's
  timeout covers the whole response — it would kill the watcher mid-download);
  failed catalog entries never build a driver (T-09); unicode filenames can no
  longer panic the shard-suffix/UD- parsing (T-07); the download-progress sums
  saturate (T-07).
- Bug round 2 (final, WP8 review verdict): the HF `details` shard-size sum
  saturates — same trust-boundary shape as bug 5, HF side; two u64::MAX Q4_K_M
  shards no longer overflow-panic/wrap (T-07,
  `hf_details_shard_sizes_saturate_instead_of_overflowing`).
- Skipped vs upstream (noted on the epics line): the classifier/decision
  models (System One routing), the chat-template thinking map
  (`enable_thinking`), the `/llama` TUI manager (`ui.ts`) — a download/load
  progress status line stands in; `auth login llama` (env-only auth in v0);
  `--list-models` live llama catalog (D14: the listing stays the frozen
  snapshot; llama resolves at driver build); runtime `pi.setModel` switching
  to a llama model (the bundled-registry resolve path — startup
  `--provider/--model` is the v0 selection path).
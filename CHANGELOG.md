# Changelog

User-facing release history for pi-rust, newest first. Every release tag
since the first staging release is listed. Dates are tag dates.
Entries from the first release-please release onward are generated from
conventional commits (see `README.md` → Releases).

## [1.7.0](https://github.com/ripmav/pi-rust/compare/v1.6.0...v1.7.0) (2026-12-26)


### Features

* **server:** E7S1 — private socket channel (p4 server foundation) ([#269](https://github.com/ripmav/pi-rust/issues/269)) ([2359ee0](https://github.com/ripmav/pi-rust/commit/2359ee0bd5376d67dc17cb32fbf966a67b3809fb))
* **server:** E7S2 — server daemon: serve + status on the E7S1 channel ([#270](https://github.com/ripmav/pi-rust/issues/270)) ([9d3a5ca](https://github.com/ripmav/pi-rust/commit/9d3a5cae83141193a06d4ec2a8ae99a25ff96d7b))
* **server:** E7S3 — supervisor: detached, process group, crash-restart with p4 parity ([#275](https://github.com/ripmav/pi-rust/issues/275)) ([da86f73](https://github.com/ripmav/pi-rust/commit/da86f7362810754fd16a3fc36c7af57d03bd79b3))
* **server:** E7S4 — worker-per-session: hidden __worker mode, worker↔server IPC, server-side lifecycle + crash boundary ([#276](https://github.com/ripmav/pi-rust/issues/276)) ([e70a424](https://github.com/ripmav/pi-rust/commit/e70a42422650a19e3fc9f8ee74372eb871f5dd93))
* **server:** E7S5 — server-control CLI: start/stop/restart/list/paths ([#284](https://github.com/ripmav/pi-rust/issues/284)) ([5f12c65](https://github.com/ripmav/pi-rust/commit/5f12c65309fbc9f34657324ffc11d77ad77ccaf2))
* **server:** E7S6 — file layout: canonical config/data/state/cache mapping + socket short-path symlink ([#285](https://github.com/ripmav/pi-rust/issues/285)) ([18d9811](https://github.com/ripmav/pi-rust/commit/18d9811c5bd3a7f3d95460704d541e18619b97eb))


### Bug Fixes

* **deps:** update rust crate windows-sys to 0.101 ([#283](https://github.com/ripmav/pi-rust/issues/283)) ([c924a5c](https://github.com/ripmav/pi-rust/commit/c924a5c870738c0c64debb0d5524b8803d9e2e83))
* **server:** Windows named-pipe channel — overlapped IO deadlines ([#277](https://github.com/ripmav/pi-rust/issues/277)) ([#279](https://github.com/ripmav/pi-rust/issues/279)) ([5e6e95c](https://github.com/ripmav/pi-rust/commit/5e6e95c6a234b4dc7ad46a05948d9d979302701e))

## [1.6.0](https://github.com/ripmav/pi-rust/compare/v1.5.0...v1.6.0) (2026-12-17)


### Features

* **models-json:** E5S7 — full field parity + endpoint breadth ([#259](https://github.com/ripmav/pi-rust/issues/259)) ([435c47a](https://github.com/ripmav/pi-rust/commit/435c47add402245ecad836877b6d415d9f2af379))


### Bug Fixes

* **tui:** slash menu + picker scroll/wrap — window follows selection ([#263](https://github.com/ripmav/pi-rust/issues/263)) ([#264](https://github.com/ripmav/pi-rust/issues/264)) ([1a94189](https://github.com/ripmav/pi-rust/commit/1a941899b8bab7c0811d54efd708b779dbb95ee1))

## [1.5.0](https://github.com/ripmav/pi-rust/compare/v1.4.2...v1.5.0) (2026-12-14)


### Features

* **cli:** E5S12 slice A — one-shot input, session flags, model/provider flags, print auto-selection ([#237](https://github.com/ripmav/pi-rust/issues/237)) ([964bc43](https://github.com/ripmav/pi-rust/commit/964bc436cac1a3f84984bfc0faa759852c0340c7))
* **cli:** E5S12 slice B — resource/tool flags, verbosity, --export, auth subcommands ([#239](https://github.com/ripmav/pi-rust/issues/239)) ([adb10e4](https://github.com/ripmav/pi-rust/commit/adb10e4735d8713b9de369bfd20f5dc891e476b0))
* **codemode:** E5S11 — classifier + image models (codemode models.classify/generateImages live) ([#256](https://github.com/ripmav/pi-rust/issues/256)) ([ab5ebc9](https://github.com/ripmav/pi-rust/commit/ab5ebc9ec0ccdded91779ba4f514d62b870be525))
* **codemode:** E5S17 — core-native codemode (embedded QuickJS via rquickjs; completes P1-6) ([#244](https://github.com/ripmav/pi-rust/issues/244)) ([c5d4e0d](https://github.com/ripmav/pi-rust/commit/c5d4e0de2d7a5099f95cdfad066d376382d97ccc))
* **e5s3:** full RPC command surface (WP10 / E5S3) ([#248](https://github.com/ripmav/pi-rust/issues/248)) ([5103da6](https://github.com/ripmav/pi-rust/commit/5103da6e41d91fd87ce00958bbb4db2e503e5b82))
* **e5s5:** manual /compact — on-demand compaction with transcript outcome (audit 2.B) ([#226](https://github.com/ripmav/pi-rust/issues/226)) ([534c3ec](https://github.com/ripmav/pi-rust/commit/534c3ec5d0a5a8e06efb72ec1e252cb9fc72d8b7))
* **e5s5:** session I/O — /export (HTML+JSONL), /import, /share, /bug (completes E5S5) ([#235](https://github.com/ripmav/pi-rust/issues/235)) ([87e7c25](https://github.com/ripmav/pi-rust/commit/87e7c255a452f1badc13e18b1b1f7fe28714a407))
* **e5s5:** session navigation — /new, /name, /fork, /clone, /tree (+double-Esc), session stats ([#234](https://github.com/ripmav/pi-rust/issues/234)) ([59fb0f1](https://github.com/ripmav/pi-rust/commit/59fb0f1247b78ac46b8a494f346a89f5a4649f14))
* **e5s6:** slice a — the 15 openai-completions catalog providers as core drivers ([#229](https://github.com/ripmav/pi-rust/issues/229)) ([aa27603](https://github.com/ripmav/pi-rust/commit/aa2760396cc17e9e2c23047c1cf798d0078e917b))
* **e5s6:** slice b — the anthropic-messages family + per-model API dispatch for the gateways ([#231](https://github.com/ripmav/pi-rust/issues/231)) ([4708600](https://github.com/ripmav/pi-rust/commit/4708600f207a9ac1a1dbf3f71e248a480ecd9fac))
* **e5s6:** slice c — the special wires: mistral, typesafe, openai-responses, codex-backend ([#232](https://github.com/ripmav/pi-rust/issues/232)) ([92a3f72](https://github.com/ripmav/pi-rust/commit/92a3f72b7f444c0d28658e6d737c6ae3d70bd5fe))
* **ext:** E5S19 — ext new from an installed release (WP12) ([#252](https://github.com/ripmav/pi-rust/issues/252)) ([e046ed4](https://github.com/ripmav/pi-rust/commit/e046ed4f4c2aecddb07098d053dc75c4cb0448ef))
* first-run experience — no silent fake default (E5S18, audit P0-1) ([#221](https://github.com/ripmav/pi-rust/issues/221)) ([3876283](https://github.com/ripmav/pi-rust/commit/38762831c454eb7c19d3d175a530585ccc6e827d))
* **mcp:** E5S9 v0 slice — resource tools, pi mcp CLI, /mcp status, mcp.log, mcp_servers section ([#240](https://github.com/ripmav/pi-rust/issues/240)) ([17b23f7](https://github.com/ripmav/pi-rust/commit/17b23f755a43432519a68e8b7cd270e4b1a51710))
* **provider:** E5S13 — provider wire fidelity (compat flags, retry policy, cache, stream fields) ([#255](https://github.com/ripmav/pi-rust/issues/255)) ([01ecfa6](https://github.com/ripmav/pi-rust/commit/01ecfa6d892c9005a08625719c45f6fda989bc71))
* **provider:** E5S16 — core-native llama provider (GGUF resolution + HF download + streaming) ([#242](https://github.com/ripmav/pi-rust/issues/242)) ([aa120af](https://github.com/ripmav/pi-rust/commit/aa120afa481ee3cc4f91cb4063a0804dc92221c5))
* **sdk:** E5S14 — in-process embedding SDK (WP11) ([#250](https://github.com/ripmav/pi-rust/issues/250)) ([16676a5](https://github.com/ripmav/pi-rust/commit/16676a5f543ee4f96889bc3f3a081556c16220a5))
* status bar shows per-turn usage + context usage (E5S20) ([#224](https://github.com/ripmav/pi-rust/issues/224)) ([d944717](https://github.com/ripmav/pi-rust/commit/d9447173ed7c1488ecbab0bfc0708d7c6700742f))
* thinking content streams into the TUI as a collapsible block (E5S2, display side) ([#223](https://github.com/ripmav/pi-rust/issues/223)) ([6751555](https://github.com/ripmav/pi-rust/commit/675155594e2be5672c20b80f3675854cbbc85902))
* thinking levels with provider-side effect (E5S2, wire side) ([#222](https://github.com/ripmav/pi-rust/issues/222)) ([559b697](https://github.com/ripmav/pi-rust/commit/559b6971408225bfbb4f0916f8aa85309722086b))
* **tools:** E5S15 — core-native tool_search (BM25 ranker + MCP-host activation; sidecar hosting removed) ([#241](https://github.com/ripmav/pi-rust/issues/241)) ([6a5fa92](https://github.com/ripmav/pi-rust/commit/6a5fa9265ae0a42369fd07b2dcee03fb8d8e83c9))
* **tui:** E5S10 — advanced terminal features (WP13) ([#253](https://github.com/ripmav/pi-rust/issues/253)) ([0e0bf4d](https://github.com/ripmav/pi-rust/commit/0e0bf4d857531963514718a1663dfd9a45939820))


### Bug Fixes

* **e5s5:** response-order regression — started response precedes run events ([#236](https://github.com/ripmav/pi-rust/issues/236)) ([8e184f9](https://github.com/ripmav/pi-rust/commit/8e184f9edd6eca52fd2fc8fee857fc08d90e1a8e))
* route core-ext init lines to the TUI log file (audit P2-8) ([#217](https://github.com/ripmav/pi-rust/issues/217)) ([3e3b071](https://github.com/ripmav/pi-rust/commit/3e3b0715bda592f0491303c1293c62be06c8044a))

## [1.4.2](https://github.com/ripmav/pi-rust/compare/v1.4.1...v1.4.2) (2026-12-03)


### Bug Fixes

* release pipeline acts as the ripmav-bot app (approval-free) ([#211](https://github.com/ripmav/pi-rust/issues/211)) ([3ca64d0](https://github.com/ripmav/pi-rust/commit/3ca64d065bcc0498ef04ff45ebf625b46ca63208))

## [1.4.1](https://github.com/ripmav/pi-rust/compare/v1.4.0...v1.4.1) (2026-12-03)


### Bug Fixes

* release manifest apiVersion — read from the source constant ([#210](https://github.com/ripmav/pi-rust/issues/210)) ([3d3f008](https://github.com/ripmav/pi-rust/commit/3d3f0082ea236824d9e5458023457f1ead06e846))

## [1.4.0](https://github.com/ripmav/pi-rust/compare/v1.3.2...v1.4.0) (2026-12-02)


### Features

* WP-1204 — pi-ext API surface rest + catalog↔API parity test ([#190](https://github.com/ripmav/pi-rust/issues/190)) ([df08d25](https://github.com/ripmav/pi-rust/commit/df08d25010d8a924287c5b40e84ee89bc482b42f))
* WP-1205 — pi-ext user target (bridge-v6 process runtime) ([#191](https://github.com/ripmav/pi-rust/issues/191)) ([36cde3c](https://github.com/ripmav/pi-rust/commit/36cde3c27fe45b503be0c615e5d3798a4fd27945))
* WP-1206 — pi-ext core target (C ABI vtable + dlopen host) ([#193](https://github.com/ripmav/pi-rust/issues/193)) ([8b5f087](https://github.com/ripmav/pi-rust/commit/8b5f0879fa80de537146400d3b28c4c4d10ca1b7))
* WP-1207 — N-peer runtime (sidecar + N Rust extension peers) ([#194](https://github.com/ripmav/pi-rust/issues/194)) ([dfc3e18](https://github.com/ripmav/pi-rust/commit/dfc3e183d8701b38bbda4cde19ea583d437c3471))
* WP-1208 — core-owned discovery, bridge v7, trust gate ([#195](https://github.com/ripmav/pi-rust/issues/195)) ([2c4e5b9](https://github.com/ripmav/pi-rust/commit/2c4e5b93355d7c7e2a18ec3f22ac5ccab9a607f0))
* WP-1209 — port hello (first core extension) ([#196](https://github.com/ripmav/pi-rust/issues/196)) ([d2d6806](https://github.com/ripmav/pi-rust/commit/d2d6806b648741537073d0a59e44e83b8a5714a8))
* WP-1210 — core-extension loading in the core (dlopen, registry, dispatch, release payload) ([#197](https://github.com/ripmav/pi-rust/issues/197)) ([9840b96](https://github.com/ripmav/pi-rust/commit/9840b9609ed105c94a7cc98b6c97fed10a16da7d))
* WP-1212 — port permission-gate (blocking decision + UI dialog reference) ([#199](https://github.com/ripmav/pi-rust/issues/199)) ([8717e2b](https://github.com/ripmav/pi-rust/commit/8717e2b9da15e3b63b04607138e803d7a9627877))
* WP-1213 — port claude-rules (file-I/O + prompt-injection reference) ([#200](https://github.com/ripmav/pi-rust/issues/200)) ([e512b65](https://github.com/ripmav/pi-rust/commit/e512b65caa5a779563dfdff1f3aa29aeccb12c73))
* WP-1214 — port prompt-customizer (systemPromptOptions.sections reference) ([#201](https://github.com/ripmav/pi-rust/issues/201)) ([18be911](https://github.com/ripmav/pi-rust/commit/18be91102234e6a8e5d7171fa805b4cfd72acfb5))
* WP-1215 — port with-deps (core-ext with its own external dependency) ([#202](https://github.com/ripmav/pi-rust/issues/202)) ([2058e90](https://github.com/ripmav/pi-rust/commit/2058e905c2cc815da2dc3aef0292f34bd1917d4c))
* WP-1216 — port plan-mode (deep-API reference) + porting guide (closes E1S4) ([#204](https://github.com/ripmav/pi-rust/issues/204)) ([0772c9d](https://github.com/ripmav/pi-rust/commit/0772c9d31812c8c6aafed94491f43338f1d8dc66))
* WP-1217 — ext new scaffolding + authoring docs (closes E1S5 + E1) ([#205](https://github.com/ripmav/pi-rust/issues/205)) ([61838c6](https://github.com/ripmav/pi-rust/commit/61838c6a263babdc03511f199dee2d0d2dbc00c7))

## [1.3.2](https://github.com/ripmav/pi-rust/compare/v1.3.1...v1.3.2) (2026-11-27)


### Bug Fixes

* release — build and bundle the four provider plugins (providers/ dir missing from tarballs) ([e9738d0](https://github.com/ripmav/pi-rust/commit/e9738d02b35509d32e0ff3ba39bdadb03eedfd66))
* release — build and bundle the four provider plugins (providers/ dir missing from tarballs) ([3bad136](https://github.com/ripmav/pi-rust/commit/3bad136d8807fa275cd5c5728aa556ae2864ee26))

## [1.3.1](https://github.com/ripmav/pi-rust/compare/v1.3.0...v1.3.1) (2026-11-27)


### Bug Fixes

* cut-tag dispatches release.yml explicitly after tag push ([31877b0](https://github.com/ripmav/pi-rust/commit/31877b003460fcb374adbe41b7b2c796ea6e8ca4))
* cut-tag moves release PR label to autorelease: tagged ([c069528](https://github.com/ripmav/pi-rust/commit/c069528b32451c7e5658da80e297a70726d528ef))
* cut-tag moves release PR label to autorelease: tagged (release-please aborts otherwise) ([bdfd19a](https://github.com/ripmav/pi-rust/commit/bdfd19a47977c947111d65c2cec8037b6b1413ba))
* cut-tag triggers release.yml explicitly (workflow token tag pushes don't fire push:tags) ([c589137](https://github.com/ripmav/pi-rust/commit/c58913714238cbbcd825b819f66932aeb21d09b1))

## [1.3.0](https://github.com/ripmav/pi-rust/compare/v1.2.1...v1.3.0) (2026-11-26)


### Features

* release pipeline — cut tags + create asset-bearing releases under immutable releases ([40ebe57](https://github.com/ripmav/pi-rust/commit/40ebe575b13e56f90fb7850c1e932619368a8345))
* release pipeline — cut tags + create asset-bearing releases under immutable releases ([e6b1c8e](https://github.com/ripmav/pi-rust/commit/e6b1c8e78d8a8eb612ec8ea41d3c3c4551f96ad9))


### Bug Fixes

* release workflow — publish under immutable release assets ([32b4cdc](https://github.com/ripmav/pi-rust/commit/32b4cdc20b4ae9813f8d8a8e44d7c90af7e71a3f))
* release workflow — publish under immutable release assets ([0979e85](https://github.com/ripmav/pi-rust/commit/0979e85ef59753b2f50cba78c97bed2b8888710c))

## [1.2.1](https://github.com/ripmav/pi-rust/compare/v1.2.0...v1.2.1) (2026-11-26)


### Bug Fixes

* release workflow — support API-created tags via workflow_dispatch ([51de416](https://github.com/ripmav/pi-rust/commit/51de416599ab13c9351ded5b276f81a0a891a24b))
* release workflow — support API-created tags via workflow_dispatch ([638160c](https://github.com/ripmav/pi-rust/commit/638160ccdaf80d953b29656ae981eb9eac8d21bf))

## [1.2.0](https://github.com/ripmav/pi-rust/compare/v1.1.0...v1.2.0) (2026-11-25)


### Features

* core-native MCP hosting (WP-1403, E3S3) ([e5eb6b1](https://github.com/ripmav/pi-rust/commit/e5eb6b1c79238391be65ada580c5e0c22e1bf737))
* core-native models.json + OpenAI-compatible streaming (WP-1401, E3S1) ([9efadf0](https://github.com/ripmav/pi-rust/commit/9efadf00dccb1e08872c0f2356e60daff89229a4))
* core-native oauth builtins (WP-1404, E3S4) ([c8ad94f](https://github.com/ripmav/pi-rust/commit/c8ad94f8cc55259bb5c1ea548fd26e48439afbce))
* core-native oauth builtins (WP-1404, E3S4) ([14c2d73](https://github.com/ripmav/pi-rust/commit/14c2d736787fedcdb47f84cb18dff86019f3a128))
* custom providers from models.json (WP-1301, E2S1) ([4760431](https://github.com/ripmav/pi-rust/commit/47604317d8ffb12ecd5943a9862bb6e1a99337af))
* E3S5 follow-up — D11 (modelsPath: null) + D13 (registerMcpServer forward) (WP-1405) ([0088a93](https://github.com/ripmav/pi-rust/commit/0088a93b15c837e44bf0c5d03c6c2929896f5e27))
* provider plugin ABI v1 + directory loader (WP-1501, E4S1) ([3b42f27](https://github.com/ripmav/pi-rust/commit/3b42f271cda99d60ae0a08dc362bd2ba6d5e75dc))
* radius/github-copilot/xai/meta as core provider plugins (E4S2) ([a8f5da3](https://github.com/ripmav/pi-rust/commit/a8f5da34368c3805db0f840b7a5a35f91bbed977))
* radius/github-copilot/xai/meta as core provider plugins (WP-1502, E4S2) ([2747c63](https://github.com/ripmav/pi-rust/commit/2747c63bb3241afd28b6698180f39c387e77c1ce))


### Bug Fixes

* c_char-independent CStr reads (u8 &lt;-&gt; c_char placeholder cast) ([cc0cd2d](https://github.com/ripmav/pi-rust/commit/cc0cd2d650c0644abecb64bccea707002cf8f69b))
* c_char-independent FFI pointers + platform cdylib exts in plugin tests ([44c0920](https://github.com/ripmav/pi-rust/commit/44c092092e82052d0e5a9fba7e188dcad418e4d9))
* convert extension custom messages before every LLM call (upstream parity) ([cf88e16](https://github.com/ripmav/pi-rust/commit/cf88e165399917de40137e94e3ffca57b684f971))
* convert extension custom messages before every LLM call (upstream parity) ([26ed9ba](https://github.com/ripmav/pi-rust/commit/26ed9ba894f13bfa22cd352b53f4af54d43ac94c))
* e2e plugin cdylib name — Windows has no lib prefix ([97bfd5e](https://github.com/ripmav/pi-rust/commit/97bfd5ef85197964a142cd1bffeb27a7b1330271))
* e2e plugin cdylib uses the platform extension (.so/.dylib/.dll) ([a4e063f](https://github.com/ripmav/pi-rust/commit/a4e063febc29cdc0544b83c7bd29bf72682effe8))
* image-capability e2e no longer depends on models.dev drift ([90e2c2c](https://github.com/ripmav/pi-rust/commit/90e2c2c2a008f2a9b2ab11972b0279c68814d1d1))
* keep idle RSS at the WP-905 baseline (lazy effective registry) ([4122b7e](https://github.com/ripmav/pi-rust/commit/4122b7e37fb04f8334981a49bc5beb47a1b205f6))
* models.json review fixes — upstream defaults, E3S2 pin, dead field, shared string-skip (WP-1402) ([0a1c238](https://github.com/ripmav/pi-rust/commit/0a1c238b59adee77348696c8199dff202ea367a7))
* point GitHub releases at their tags so release-please can compute commits ([7fe77cc](https://github.com/ripmav/pi-rust/commit/7fe77cc6262de63b37991d52aea1f7d62d30ee73))
* re-bundle stale upstream catalog in CI (WP-1403 incident) ([8a0bc77](https://github.com/ripmav/pi-rust/commit/8a0bc77b9481fd7a370f7ef6a891a1b5275a71a5))
* re-point the registry drift test at the committed catalog (D14) ([f669bca](https://github.com/ripmav/pi-rust/commit/f669bcab2047ce0e56f0001af4b64147898d200f))
* rebase onto main — task log line break (L17/L18) + duplicate serde import ([1eda58a](https://github.com/ripmav/pi-rust/commit/1eda58a5cf11b885ee0de98b37d84927a775f17d))
* refresh-catalog step dies under set -e/pipefail on cold builds ([32f4cae](https://github.com/ripmav/pi-rust/commit/32f4cae77afbf3d936735a7f45f17d34e0a830ab))
* **release-please:** manifest root component is "", not "." ([b524403](https://github.com/ripmav/pi-rust/commit/b524403e5300548af6b8052ecccb7985eca32900))
* **release-please:** manifest root component is empty string, not "." ([7909d4d](https://github.com/ripmav/pi-rust/commit/7909d4d500d7ce445063415b059d88e16c907c73))
* user-override fixture uses the platform cdylib extension ([d71259b](https://github.com/ripmav/pi-rust/commit/d71259bc01506d8f34220331e9cbbe021e1fc3a4))

## v1.1.0 (2026-11-21)

Milestone M12 (E1S2, 3/6) — Rust extension platform groundwork. No
user-facing core behavior changes.

- **`pi-ext` framework crate** (new workspace member, ADR 0003):
  - WP-1201 — Cargo workspace + crate skeleton.
  - WP-1202 — `pi-ext::wire`: bridge protocol v6 wire types (single
    source of truth; all catalog commands/events, init/ready payloads,
    LLM message/content types, dialogs, panes).
  - WP-1203 — `pi-ext::pi`: `Extension` trait (init + 22 catalog event
    handlers), `Pi` object (messages, session name/label, exec,
    settings, setModel, thinking level), `Tool` registration +
    JSON-schema helpers, `ExtensionTransport` hook for the upcoming
    transports. Doc examples compile verbatim.
  - Note: `pi-ext` is version-locked with the core (both `1.1.0`) while
    it is unpublished; independent versioning is a follow-up.
- Docs — Epic E1 ADRs (0001–0006), `docs/architecture.md`, per-WP task
  index + status files.
- Release tooling — release-please (PR #155, #156): conventional
  commits on main open a release PR; merging it cuts the tag + GitHub
  release. This v1.1.0 is the last hand-cut release.

## v1.0.0 (2026-11-21)

Milestone M11 — project trust & v1.0 sealing.

- **Project trust model** (upstream parity): untrusted `<cwd>/.pi/`
  content has **zero behavioral effect**; granting trust is an explicit,
  persistent, user-visible decision.
  - Trust decisions are stored per path in `<agentDir>/trust.json`
    (nearest-ancestor lookup: a decision for a parent directory covers
    everything below it).
  - New flags: `--approve`/`-a` (trust project-local files for this run)
    and `--no-approve`/`-na` (ignore them for this run).
  - New `defaultProjectTrust` setting: `"ask"` (default), `"always"`,
    `"never"`.
  - Interactive startup prompt when no decision is stored (5 options in
    upstream order/labels), re-openable with `/trust`; an untrusted run
    with trust-requiring resources shows a warning line in the
    transcript.
  - Headless runs without an explicit decision are **not trusted**
    (default-deny).
  - Behavior change: project skills (`<cwd>/.pi/skills`), prompts
    (`<cwd>/.pi/prompts`) and extensions (`<cwd>/.pi/extensions`) are now
    loaded **only for trusted projects** (agent-dir and
    `--extension-dir` resources are unaffected).
- **Project `.pi/` config under the gate** (trusted projects only):
  - `<cwd>/.pi/settings.json` is merged over the agent-dir settings;
    project values win per field. An invalid file is rejected with a
    logged message naming the path; the session continues with the
    global settings.
  - `<cwd>/.pi/mcp.json` project MCP servers are merged into the
    agent-dir `mcp.json` (upstream `loadMcpConfig` semantics: a full
    project entry replaces the same-named global server; an entry
    without `command`/`url`/`type` is an override limited to
    `enabled`/`exposure`/`toolExposure`).
- **Upstream pin refresh**: `earendil-works/pi` 17d6ca7 → 64a15f4
  (no behavior change for pi-rust; zero code migration).
- **v1.0 sealing**: stability contract in
  [`docs/stability-contract.md`](docs/stability-contract.md) (what v1
  freezes: CLI surface, bridge protocol v6, session file format,
  `~/.pi` layout, auth.json format) and this changelog.

## v0.2.1 (2026-11-15)

Fixed re-release of v0.2.0 — identical content, corrected version number.
The v0.2.0 acceptance check had caught `pi-rust --version` printing
`pi-rust 0.1.0` (the crate version had never been bumped); the v0.2.0
release was deleted before it could be pulled. Verify:
`pi-rust --version` → `pi-rust 0.2.1`.

## v0.2.0 (2026-11-15)

Milestone M10 — ecosystem + platform. **Retracted**: published once,
then deleted after the `--version` bug described under v0.2.1 above; the
fixed re-release is v0.2.1.

- `pi-rust auth login <provider>` — the upstream terminal login flow runs
  unmodified in a dedicated sidecar; oauth credential kinds (radius,
  kimi-coding, github-copilot, xai, meta) work end to end with
  sidecar-side token refresh (no token crosses the wire).
- `ctx.ui.custom` — descriptor pane (title/lines/list/input, live
  updates, keys, dialog-like timeout); headless keeps the upstream noOp.
- codemode hosting (`models: false`) and llama native provider capture.
- tool-search activation (tool exposure + active tool set on the bridge
  wire).
- **Windows x86_64 (msvc)** — fifth release target
  (`pi-rust-…-x86_64-pc-windows-msvc.tar.gz`, `pi-rust.exe`); the CI test
  matrix includes windows-latest.
- TUI parity pass: non-vision image UX (named-model warning, per-request
  image placeholder) and bash capture removes its temp log.
- `--version` now ships with the binary (the published v0.1.0 tag
  predates the flag).
- Advisory sweep (single-sourced upstream SHA in CI, atomic agent-dir
  creation) and CI hardening.
- Ships on upstream pin `earendil-works/pi` at 17d6ca7 (refreshed in
  v0.1.0).

## v0.1.0 (2026-11-14)

The first stable tag — milestone M9 (hardening & release) delivered, plus
the M10 upstream pin refresh.

- Release pipeline proven: 4 targets (Linux x86_64 gnu, Linux arm64 musl,
  macOS x86_64 + arm64) + `install.sh`; every artifact is smoke-checked
  in CI.
- CI: full test matrix, clippy + rustfmt as hard gates, perf bench job
  (`--bench` mode, baseline comparison) and a fresh-clone job that follows
  the README recipe on a clean container.
- Provider error UX: errors mapped by class with one automatic retry
  (401/403 → key guidance, no retry; 429 → one retry honoring
  `Retry-After`; 5xx/network → one retry); error text is redacted (never
  the key or the URL).
- Security hardening: agent dir created `0700` when pi-rust creates it;
  the bash full-output log is `0600`.
- Docs: README rewritten as the real docs; `docs/cli-reference.md` is
  diff-tested against `pi-rust --help`.
- Upstream pin refresh: `earendil-works/pi` 085c84e → 17d6ca7.

## v0.0.0-staging.8 (2026-11-14)

Pre-1.0 dev release — release-pipeline fix (the smoke runner is a command
prefix, not a binary argument). Last staging release; the pipeline is
proven for v0.1.0.

## v0.0.0-staging.7 (2026-11-14)

Pre-1.0 dev release — release-pipeline fix (the aarch64 smoke check had
run the cross binary natively; the smoke invocation is fixed).

## v0.0.0-staging.6 (2026-11-14)

Pre-1.0 dev release — release-pipeline fix (stripping cross-built
binaries is best-effort with a diagnostic; the smoke check stays the
gate).

## v0.0.0-staging.5 (2026-11-14)

Pre-1.0 dev release — release-pipeline fix (musl cross build via
`cross`; single publish job).

## v0.0.0-staging.4 (2026-11-14)

Pre-1.0 dev release — release-pipeline fix (upstream npm steps run in
the upstream dir).

## v0.0.0-staging.3 (2026-11-14)

Pre-1.0 dev release — provider error UX (errors mapped by class with one
automatic retry, redacted) + release-pipeline fix (upstream npm steps run
in the upstream dir).

## v0.0.0-staging.2 (2026-11-14)

Pre-1.0 dev release — clippy + rustfmt are now hard CI gates; releases
publish with the gh CLI.

## v0.0.0-staging.1 (2026-11-14)

First release from the new tag → release pipeline (4 targets: Linux
x86_64 gnu, Linux arm64 musl, macOS x86_64 + arm64, + `install.sh`).
Contents: the then-current feature set — interactive TUI, model
providers, built-in tools, MCP, unmodified upstream extensions, skills,
RPC mode (M1–M8).

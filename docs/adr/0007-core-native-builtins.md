# 7. Core-native built-ins: port codemode, llama, and tool-search to the Rust core

Date: 2026-12-03

## Status

Accepted

## Context

The WP-1210 Rust-only sidecar-skip rule (no TS extension discovered +
Rust-native work present → no Node process) is a design goal: a release
run works **without Node installed**. But the Node sidecar also hosts the
three upstream js/ts built-ins (`upstream/.../src/extensions/{codemode,
llama, tool-search}`), which upstream loads unconditionally. Since every
non-musl release bundles `core-ext/`, a release user **without any TS
extension** hits the skip rule and silently loses all three built-ins
(usability audit 2026-12-03 §P1-6) — a default-release regression versus
both upstream and pi-rust ≤1.3.x.

Decision D22 (PO, 2026-12-03) settled the question: keep the
"works without Node" rule and implement the built-ins in Rust. The
rejected alternatives (recorded in D22): starting the sidecar whenever
Node exists (parity, but Node becomes de-facto mandatory), keeping the
gap and only surfacing it (the release stays worse out-of-box than
upstream), and bundling Node into the release (artifact bloat, erodes the
no-runtime advantage).

One constraint shapes the port: codemode scripts are **real JavaScript**,
executed upstream in a QuickJS sandbox (`upstream/packages/codemode`:
QuickJS-WASM + a JS prelude defining the `tools`/`models`/`console` API).
A pure-Rust reimplementation of the script language is not feasible —
the port embeds QuickJS natively instead.

## Decision

- The sidecar remains the host for **user js/ts extensions only**; the
  Rust-only sidecar-skip rule is unchanged.
- The three built-ins become **core-native Rust features**, present on
  every run — including the Node-free Rust-only default:
  - **tool-search** → core tool (story E5S15).
  - **llama** → core-native provider in the M14/E3 provider pattern
    (story E5S16).
  - **codemode** → core tool embedding QuickJS via `rquickjs` (native
    QuickJS — same engine semantics as upstream's sandbox). The prelude
    API surface stays JS and is injected into the embedded engine; the
    host side (tool bridge with nested calls through the agent-loop
    pipeline, `models.*`, `store()`/`load()`, renderer, settings) is Rust
    (story E5S17).

## Consequences

- `rquickjs` becomes a core dependency (native; no WASM build step).
- E5S17 is the large piece (multi-WP at implementation time); E5S15/E5S16
  are smaller and independent.
- The `rust_only_run_spawns_no_node` e2e (docs/tests/core_ext.md T-02)
  stays green and is extended: a Rust-only run must show the built-ins
  (tool-search activation, a listed llama model, a codemode script run).
- The sidecar's built-in hosting (`sidecar/bridge.mjs`,
  `createBuiltinMcpApi`) is removed per port as it lands — the sidecar
  converges on the ADR 0001 design intent (user js/ts extensions only).

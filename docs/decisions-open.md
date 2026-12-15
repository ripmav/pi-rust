# Open decisions — pi-rust

Decisions still open or answered but not yet recorded. Each row names what it blocks and what is assumed until
then. `Status` is `open` until the user answers; as soon as an answer arrives the row
becomes `answered — in progress` with the answer quoted, before any other work. Once the
answer is recorded (ADR, story, tenet or `AGENTS.md`), the row is deleted in that change.

| D | Decision | Blocks | Assumed until answered | Status |
|---|---|---|---|---|
| **D23** | Does pi-rust adopt the whole p4 model, or only the server scaffolding? | the E7 scope (what is in / out) | — | **answered — in progress** (2026-12-15): „2“ = option (b) as vision, in Etappen — E7 ports the server scaffolding first (testable, `pi-rust serve`); Things-Layer, Web-Page + Plugin-API become follow-up epics. The whole p4 model is the direction, not a single epic. |
| **D24** | Chord/Durable: rebuild them in Rust, or build a lean native equivalent? | the server daemon design (E7S2) | — | **answered — in progress** (2026-12-15): „b“ — a lean rust-native equivalent; no 1:1 Chord/Durable rebuild. |
| **D25** | Node-free direction: is the p4 server rust-native (not TypeScript in the sidecar)? | the server architecture (E7S2) | — | **answered — in progress** (2026-12-15): „a“ — rust-native server, consistent with D15/D22 + ADR 0007. |
| **D26** | Worker topology + session store: fork vs in-process; keep JSONL v3 or a Durable-like store? | the worker design (E7S4) + the session-store bridge (E7S7) | — | **answered — in progress** (2026-12-15): „D26a: a; D26b: a“ — worker = fork (isolation, like p4); session store = keep JSONL v3 (a Durable-like store only if a later story needs it). |

Also open but non-blocking: the server-command name/branding (`pi-rust serve` vs a separate `p4`-style binary) is a UX choice for E7S5.

Answered and recorded (2026-11-28, PO) — rows deleted per the lifecycle: **D18 → Option (a)** (musl release target: the musl core is built dynamically so dlopen works and the four plugins are bundled for musl — recorded as new story **E4S4**; interim state until then: the musl tarball ships without `providers/`, typed "plugin not found" login path), **D19 → Option 1** (provider-driver breadth: all 43 bundled catalog providers become reachable eventually — recorded in E5S6), **D20 → Option 1** (integration surface: full RPC/SDK/CLI parity is a product goal — recorded in E5S3/E5S12 + new E5S14, the in-process embedding API), **D21 → Option 3** (extension-package distribution deferred — recorded in E5S8). **D22 → Option (b)** (release-default built-ins: the "works without Node" Rust-only rule stays; codemode/llama/tool-search are ported core-native to Rust — recorded in [ADR 0007](adr/0007-core-native-builtins.md) + stories E5S15–E5S17)

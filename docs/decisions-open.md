# Open decisions — pi-rust

Decisions still open or answered but not yet recorded. Each row names what it blocks and what is assumed until
then. `Status` is `open` until the user answers; as soon as an answer arrives the row
becomes `answered — in progress` with the answer quoted, before any other work. Once the
answer is recorded (ADR, story, tenet or `AGENTS.md`), the row is deleted in that change.

| ID | Status | Decision | Options | Assumed until decided | Blocks |
|---|---|---|---|---|---|
| D27 | answered — in progress: option (a) (user, 2026-12-17) | E7S2's channel command set: only the story-named `status`, or also a `ping` liveness echo + a defined status payload? | (a) minimal: `ping` + `status` (daemon identity, pid, uptime, data dir, store path, session count); (b) `status` only; (c) already the full control surface | (a) — `ping` + `status`; `start/stop/restart/list/paths` stay in E7S5 (the stories' own split) | E7S2, E7S5 |
| D28 | answered — in progress: option (a) (user, 2026-12-17) | „The pi-rust core becomes the managed work object" — how lean is the daemon's hold? | (a) lean: the daemon holds the session store (JSONL v3, D26b) + the agent-dir as managed objects and reports them in `status`; the session/worker lifecycle stays in E7S4; (b) the daemon already spawns/manages sessions | (a) — lean hold; worker spawning stays in E7S4 (D26a) | E7S2, E7S4 |
| D29 | answered — in progress: option (a) (user, 2026-12-17) | `serve` lifecycle: a foreground process or self-daemonizing? | (a) foreground — the e2e spawns it as a managed child; backgrounding/detaching comes with E7S3 (supervisor, like the p4 split); (b) `serve` daemonizes itself in E7S2 | (a) — foreground in E7S2; backgrounding/detaching = E7S3 | E7S2, E7S3 |
| D30 | answered — in progress: option (a) (user, 2026-12-17) | How is the E7S3 supervisor launched — for the story's e2e and, later, by users? | (a) a `pi-rust supervise` subcommand — the detached supervisor process itself, p4's shape; E7S5's `start/stop/restart` wrap it; (b) a `serve --supervised` flag; (c) a hidden test-only entry | (a) — `pi-rust supervise` as E7S3's spawnable entry (the story's e2e „crash → restart" needs one); the user-facing control CLI stays E7S5 | E7S3, E7S5 |

Raised 2026-12-17 with the E7S2 implementation (user instruction: proceed with the defaults, option (b); the rows stay open for confirmation or correction — the assumed column is what the code does meanwhile). D30 raised with the E7S3 implementation (same instruction).

Also open but non-blocking: the server-command name/branding (`pi-rust serve` vs a separate `p4`-style binary) is a UX choice for E7S5.

Answered and recorded (2026-11-28, PO) — rows deleted per the lifecycle: **D18 → Option (a)** (musl release target: the musl core is built dynamically so dlopen works and the four plugins are bundled for musl — recorded as new story **E4S4**; interim state until then: the musl tarball ships without `providers/`, typed "plugin not found" login path), **D19 → Option 1** (provider-driver breadth: all 43 bundled catalog providers become reachable eventually — recorded in E5S6), **D20 → Option 1** (integration surface: full RPC/SDK/CLI parity is a product goal — recorded in E5S3/E5S12 + new E5S14, the in-process embedding API), **D21 → Option 3** (extension-package distribution deferred — recorded in E5S8). **D22 → Option (b)** (release-default built-ins: the "works without Node" Rust-only rule stays; codemode/llama/tool-search are ported core-native to Rust — recorded in [ADR 0007](adr/0007-core-native-builtins.md) + stories E5S15–E5S17)

Answered and recorded (2026-12-15, PO) — rows deleted per the lifecycle: **D23 → (b)** whole p4 model as a vision, in Etappen; **D24 → (b)** lean rust-native equivalent; **D25 → (a)** rust-native server; **D26a → (a)** fork worker; **D26b → (a)** keep JSONL v3 — all recorded in [ADR 0008](adr/0008-p4-server-architecture.md) + E7 stories E7S1–E7S7.

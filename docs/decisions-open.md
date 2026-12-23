# Open decisions — pi-rust

Decisions still open or answered but not yet recorded. Each row names what it blocks and what is assumed until
then. `Status` is `open` until the user answers; as soon as an answer arrives the row
becomes `answered — in progress` with the answer quoted, before any other work. Once the
answer is recorded (ADR, story, tenet or `AGENTS.md`), the row is deleted in that change.

| ID | Status | Decision | Options | Assumed until decided | Blocks |
|---|---|---|---|---|---|
| D31 | open | E7S4's worker entry: how is the forked worker process spawned (D26a)? | (a) the same `pi-rust` binary in a hidden internal mode (`pi-rust __worker --session <id> --data-dir <dir>`) — the rust-native „forked worker“ (a separate OS process; POSIX `fork()` is unsafe in a multithreaded Rust process); (b) an in-process task (rejected by D26a — no crash boundary); (c) a separate worker binary | (a) — spawn the same binary in a hidden `__worker` mode that boots the agent runtime for one session, connects to the server, heartbeats, idle-stops; hidden from `--help` | E7S4, E7S5 |
| D32 | open | E7S4's worker↔server IPC: reuse the E7S1 channel or a separate socket? | (a) reuse the E7S1 channel (Unix socket + framing) — the worker connects as a client; worker-control messages (heartbeat / session events / stop / crash-report) extend the channel; (b) a separate worker IPC socket/protocol (p4's `ipcLink` analogue) | (a) — reuse the E7S1 channel + add the worker-control message types; a second socket only if the channel genuinely cannot carry it (reported) | E7S4 |

(D27–D30 recorded 2026-12-17 — see the history below; D31–D32 are open for E7S4.)

Also open but non-blocking: the server-command name/branding (`pi-rust serve` vs a separate `p4`-style binary) is a UX choice for E7S5.

Answered and recorded (2026-11-28, PO) — rows deleted per the lifecycle: **D18 → Option (a)** (musl release target: the musl core is built dynamically so dlopen works and the four plugins are bundled for musl — recorded as new story **E4S4**; interim state until then: the musl tarball ships without `providers/`, typed "plugin not found" login path), **D19 → Option 1** (provider-driver breadth: all 43 bundled catalog providers become reachable eventually — recorded in E5S6), **D20 → Option 1** (integration surface: full RPC/SDK/CLI parity is a product goal — recorded in E5S3/E5S12 + new E5S14, the in-process embedding API), **D21 → Option 3** (extension-package distribution deferred — recorded in E5S8). **D22 → Option (b)** (release-default built-ins: the "works without Node" Rust-only rule stays; codemode/llama/tool-search are ported core-native to Rust — recorded in [ADR 0007](adr/0007-core-native-builtins.md) + stories E5S15–E5S17)

Answered and recorded (2026-12-15, PO) — rows deleted per the lifecycle: **D23 → (b)** whole p4 model as a vision, in Etappen; **D24 → (b)** lean rust-native equivalent; **D25 → (a)** rust-native server; **D26a → (a)** fork worker; **D26b → (a)** keep JSONL v3 — all recorded in [ADR 0008](adr/0008-p4-server-architecture.md) + E7 stories E7S1–E7S7.

Answered and recorded (2026-12-17, user) — rows deleted per the lifecycle: **D27 → (a)** (channel command set: `ping` + `status` minimal; `start/stop/restart/list/paths` stay E7S5), **D28 → (a)** (lean hold: the daemon manages the store roots + agent-dir; the session/worker lifecycle stays E7S4/D26a), **D29 → (a)** (`serve` foreground; backgrounding/detaching = E7S3 supervisor), **D30 → (a)** (`pi-rust supervise` as the spawnable entry; the user-facing control CLI stays E7S5) — all recorded in [ADR 0008](adr/0008-p4-server-architecture.md) (Implementation decisions).
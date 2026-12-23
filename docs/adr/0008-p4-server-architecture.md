# 8. p4 server architecture: rust-native scaffolding, forked workers, JSONL sessions

Date: 2026-12-15

## Status

Accepted

## Context

`p4` is the new upstream app — it arrived after the pin `64a15f4` and replaces `p3`. It is a server-based architecture instead of pi-rust's current single-process CLI: a per-user **background server**, a **supervisor** that auto-restarts it, **one worker per session**, command↔server talk over a **private Unix socket** (trust boundary = the OS user; no HTTP, no token), a **plugin** system, the **`p4` command**, and a **web page**. It is built on **Chord + Durable** (TypeScript).

A 2026-12-15 scoping pass (p4 vs pi-rust, recorded in `docs/parity/2026-12-15-p4-scoping.md`) found that pi-rust already has the **agent runtime** that p4 embeds as its session worker — the whole server architecture is new. Two constraints shape the port: pi-rust's direction is **Rust-native / Node-free** (D15/D22, ADR 0007), but p4 is 100 % TypeScript on Chord + Durable, for which there is no Rust equivalent.

The PO answered four decisions (D23–D26, 2026-12-15) that determine how p4's architecture lands in pi-rust. This ADR records them.

## Decision

- **D23 — scope: the whole p4 model, as a vision in stages.** E7 (M18) ports the **server scaffolding** first — socket channel, server daemon, supervisor, worker-per-session, control CLI, file layout — testable and user-facing as `pi-rust serve`. The **Things-Layer** (multi-user ACL), the **web page** and the **multi-host plugin API** become follow-up epics. The whole p4 model is the direction, not a single epic.
- **D24 — Chord/Durable: a lean rust-native equivalent, not a 1:1 rebuild.** E7 builds only what the p4 server actually needs (session store, facet/registry concept, IPC). There is no Chord/Durable port.
- **D25 — the server is rust-native.** Not TypeScript in the sidecar — consistent with D15/D22 + ADR 0007 (Node-free).
- **D26a — worker topology: fork.** Each session's worker is a **forked process** (isolation + crash boundary, like p4), not an in-process task.
- **D26b — session store: keep JSONL v3.** pi-rust's existing `src/session.rs` JSONL v3 store stays. A Durable-like store is adopted only if a later story needs it; E7S7 is a compat/migration story and optional.

## Implementation decisions (2026-12-17, user-confirmed)

Four finer-grained decisions for the E7 server scaffolding were raised during the E7S2/E7S3 implementation; the user confirmed all of them on 2026-12-17 (each option (a) — the lean split the code already implements):

- **D27 — channel command set: minimal.** The E7S2 channel carries `ping` (liveness echo) + `status` (daemon identity, pid, uptime, data dir, store roots, session count); `start/stop/restart/list/paths` stay in E7S5 (the control CLI).
- **D28 — the daemon's hold is lean.** The daemon holds the session store (JSONL v3, D26b) + the agent-dir as managed objects and reports them in `status`; the session/worker lifecycle stays in E7S4 (D26a).
- **D29 — `serve` runs foreground.** The e2e spawns it as a managed child; backgrounding/detaching comes with E7S3 (the supervisor), like the p4 split — `serve` does not self-daemonize.
- **D30 — `pi-rust supervise` is the spawnable supervisor entry.** The detached supervisor process itself (p4's shape); E7S5's user-facing `start/stop/restart/list/paths` wrap it.

## Consequences

- E7 stays a testable scaffolding epic; the full p4 product surface (web, multi-user, plugins) is deferred to follow-up epics rather than blocked on.
- The server stays rust-native (no Node), preserving the Node-free direction.
- Worker isolation comes from forked processes, so one session's crash does not take another's.
- Session storage stays JSONL v3; no Durable migration unless a later story demands it.
- The scoping pass's PORT/SKIP/COVERED analysis (agent runtime already covered; server architecture wholly new) is the basis for the E7 story cut.
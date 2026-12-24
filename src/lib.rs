//! The pi-rust library surface.
//!
//! WP11/E5S14: the crate grew a lib target so programs can embed an agent
//! session in-process — [`sdk`] is the curated public API (the Rust
//! counterpart of the upstream `createAgentSession` TypeScript SDK, see
//! `docs/sdk.md`). E7S1 added [`server`], the p4 server-architecture
//! foundation (the private socket channel, ADR 0008) — public as the
//! namespace the E7 stories build on (and the E7 integration tests
//! drive); E7S2's daemon (`serve`/`status`) stays crate-private (the
//! binary's subcommands drive it).
//! The rest of the modules stay crate-private: the SDK is the only
//! supported embedding surface for agent sessions, and the CLI/RPC/TUI
//! surfaces keep using the internals through the `pi-rust` binary.

pub(crate) mod agent;
pub(crate) mod auth;
pub(crate) mod auth_cli;
pub(crate) mod auth_login;
pub(crate) mod bridge;
pub(crate) mod cli;
pub(crate) mod client;
pub(crate) mod codemode;
pub(crate) mod config;
pub(crate) mod coreext;
pub(crate) mod corelog;
pub(crate) mod discovery;
pub(crate) mod edit_diff;
pub(crate) mod ext_new;
pub(crate) mod first_run;
pub(crate) mod mcp;
pub(crate) mod mcp_cli;
pub(crate) mod model;
pub(crate) mod models_json;
pub(crate) mod oauth;
pub(crate) mod prompt;
pub(crate) mod provider;
pub(crate) mod registry;
pub(crate) mod server_cli;
pub(crate) mod server_control;
pub(crate) mod server_supervisor;
pub(crate) mod session;
pub(crate) mod session_io;
pub(crate) mod skills;
pub(crate) mod templates;
pub(crate) mod tool_search;
pub(crate) mod tools;
pub(crate) mod transport;
pub(crate) mod trust;
pub(crate) mod tui;
pub(crate) mod worker;

/// The in-process embedding SDK (WP11/E5S14).
pub mod sdk;

/// The private server channel — the p4 server architecture foundation
/// (E7S1, ADR 0008): unix domain socket / named pipe in a private data
/// dir, NDJSON framing, the socket doubling as the single-instance lock.
pub mod server;

/// The CLI entry point — the `pi-rust` binary's `main` wraps this (the
/// process-level `PI_*` markers stay in `main.rs`, next to `process::exit`).
pub async fn run() -> anyhow::Result<i32> {
    cli::run().await
}

mod agent;
mod auth;
mod auth_cli;
mod auth_login;
mod bridge;
mod cli;
mod client;
mod codemode;
mod config;
mod coreext;
mod corelog;
mod discovery;
mod edit_diff;
mod ext_new;
mod first_run;
mod mcp;
mod mcp_cli;
mod model;
mod models_json;
mod oauth;
mod prompt;
mod provider;
mod registry;
mod session;
mod session_io;
mod skills;
mod templates;
mod tool_search;
mod tools;
mod transport;
mod trust;
mod tui;

use anyhow::Result;

#[tokio::main]
async fn main() -> Result<()> {
    // E5S21 (upstream cli/setup.ts + rpc-entry.ts, pinned): the pi process
    // markers for child processes (the bash tool re-injects the PI_*
    // session vars per session; these two mark the pi run itself).
    std::env::set_var("PI_CODING_AGENT", "true");
    std::env::set_var("AI_AGENT", "pi");
    match cli::run().await {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            eprintln!("[core] fatal: {e:#}");
            std::process::exit(1);
        }
    }
}

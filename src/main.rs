mod agent;
mod auth;
mod auth_login;
mod bridge;
mod cli;
mod client;
mod config;
mod coreext;
mod corelog;
mod discovery;
mod edit_diff;
mod ext_new;
mod first_run;
mod mcp;
mod model;
mod models_json;
mod oauth;
mod prompt;
mod provider;
mod registry;
mod session;
mod skills;
mod templates;
mod tools;
mod transport;
mod trust;
mod tui;

use anyhow::Result;

#[tokio::main]
async fn main() -> Result<()> {
    match cli::run().await {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            eprintln!("[core] fatal: {e:#}");
            std::process::exit(1);
        }
    }
}

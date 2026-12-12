use anyhow::Result;

#[tokio::main]
async fn main() -> Result<()> {
    // E5S21 (upstream cli/setup.ts + rpc-entry.ts, pinned): the pi process
    // markers for child processes (the bash tool re-injects the PI_*
    // session vars per session; these two mark the pi run itself).
    std::env::set_var("PI_CODING_AGENT", "true");
    std::env::set_var("AI_AGENT", "pi");
    // WP11/E5S14: the CLI lives in the lib target now (the same code the
    // embedding SDK runs on) — the binary stays the thin wrapper.
    match pi_rust::run().await {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            eprintln!("[core] fatal: {e:#}");
            std::process::exit(1);
        }
    }
}

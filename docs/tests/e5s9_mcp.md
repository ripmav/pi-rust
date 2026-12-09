# E5S9 MCP remainder (WP6, v0 slice)

Test files: `tests/e5s9_mcp.rs` (+ the `mcp_servers` prompt-section test in
`tests/rpc.rs` and the `/mcp` smoke in `tests/tui.rs` — their homes; rows
T-07/T-08 cross-reference them)
Issue: E5S9 (`docs/epics.md` — MCP remainder; branch `feat/e5s9-mcp-remainder`, PR pending)

| ID   | Scenario                                              | Input / setup                                                                                          | Expected result                                                                                                                              | Test name                                          |
| ---- | ----------------------------------------------------- | ------------------------------------------------------------------------------------------------------ | -------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------- |
| T-01 | Resource tools called, results in transcript          | agent-dir mcp.json with the fixture server (`direct`); scenario calls `list_mcp_resources {server}`, `list_mcp_resource_templates {}`, `read_mcp_resource {server, uri}`, `mcp__fixture__echo` | exit 0; 4 tool executions; the listings reach the model as JSON tagged `server` (both URIs, the `uriTemplate`, `_meta` dropped); the read returns the fixture text; the echo still round-trips; the transcript carries user + 4 toolResults + assistant | `e5s9_resource_tools_called_results_in_transcript` |
| T-02 | mcp.log lifecycle lines                               | same config; scenario calls echo + `read_mcp_resource`                                                  | `<agentDir>/mcp.log` carries `<time> [fixture] info fixture: initialized` (ISO-8601 UTC with millis), `… info handled call echo` (tools/call) and `… info read file://notes/todo.txt` (resource read) — the upstream `notifications/message` format | `e5s9_mcp_log_lifecycle_lines`                     |
| T-03 | Resource tools declared on the RPC wire               | `--mode rpc` + the fixture server (`direct`); one prompt                                                | the system message `toolsAdded` contains `list_mcp_resources`, `list_mcp_resource_templates`, `read_mcp_resource` + `mcp__fixture__echo`; a direct-only server carries NO `mcp_servers` section | `e5s9_rpc_resource_tools_declared`                 |
| T-04 | `mcp_servers` prompt section (RPC wire)               | agent-dir mcp.json: a codemode server with `description` + a deferred server; one prompt (`tests/rpc.rs`) | the system message `sections.mcp_servers` carries the upstream intro (both reach mechanisms), `- mcp__docs (codemode): <description>` and `- mcp__search_srv (tool_search)`; a direct-only config has no section | `e5s9_rpc_mcp_servers_section` (`tests/rpc.rs`)    |
| T-05 | `/mcp` TUI status report (smoke)                      | PTY harness; agent-dir mcp.json with one DISABLED server; type `/mcp ` + Enter (`tests/tui.rs`)        | the transcript prints the status report — `off: disabled (codemode)` (state + exposure from the host's config/state)                        | `tui_mcp_command_smoke` (`tests/tui.rs`)           |
| T-06 | Unit: host status/section/resource defs/log sink      | `src/mcp.rs` `mod tests` — `status_lines_and_section_from_config`, `resource_tool_defs_match_upstream_shapes`, `clean_resource_item_drops_meta_icons_and_mcp_apps`, `log_message_formats_like_upstream_and_rotates` (format + 5 MB rotation + failed-open no-op) | status lines per server (state/transport/tools/offers resources); the section lists the codemode/deferred servers with descriptions; MCP-App resources + `_meta`/icons dropped; the log line format/rotation match upstream | `mcp::tests::*` (4 tests)                          |
| T-07 | Unit: prompt section rendering                        | `src/prompt.rs` `mcp_servers_section_renders_last_when_present`                                         | the `<mcp_servers>` wrap renders after `<cwd>` (the upstream section-map order) and is absent when no server has indirect tools             | `prompt::tests::mcp_servers_section_renders_last_when_present` |
| T-08 | Unit: `/mcp` TUI dispatch                             | `src/tui/mod.rs` `e5s9_mcp_dispatch`                                                                    | bare `/mcp` → `TuiAction::McpStatus`; `/mcp login\|logout` → the typed E3S6 rejection; `/mcp reconnect` + junk args → typed v0 errors; the menu lists `/mcp` | `tui::tests::e5s9_mcp_dispatch`                    |

Notes:

- The fixture server (`tests/fixtures/mcp-server-fixture.mjs`) carries the
  E5S9 resource surface (2 resources + 1 template + `resources/read`) and
  emits `notifications/message` at the initialize / tools/call / read
  lifecycle points; existing fixture consumers (WP-702/WP-1403 e2e) are
  unaffected (the extra capability/listings are additive).
- v0 limits (documented in `src/mcp.rs` + cli-reference.md): resource
  listings are stdio-only (HTTP servers stay connected without them), all
  pages are fetched at connect (a `cursor` argument is a typed rejection),
  binary resource contents are a typed placeholder (no temp-file save), and
  the `mcp_servers` section carries no character caps.
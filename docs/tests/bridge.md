# N-peer bridge runtime (WP-1207)

Test files: `src/bridge.rs` (in-crate `tests` module), fixture
`tests/fixtures/fake-v6-peer.mjs` (a fake v6 bridge peer — the protocol
shape of a Rust extension subprocess, ADR 0001; `--tool`, `--events`,
`--block`, `--touch`)
Issue: WP-1207 (`docs/roadmap/m12-rust-extension-platform/wp-1207-n-peer-runtime.md`)

| ID   | Scenario                                              | Input / setup                                                                              | Expected result                                                                                                                                    | Test name                                            |
| ---- | ----------------------------------------------------- | ------------------------------------------------------------------------------------------ | -------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------- |
| T-01 | Sidecar + two fake v6 peers in one session            | real sidecar (peer #0, no extensions) + `fake-v6-peer` alpha/beta (tools `alpha_tool`/`beta_tool`, `--touch`); init + ready on all three | all three `Running`; `ready` aggregation: the model tool set = `[alpha_tool, beta_tool]`; the sidecar's `ready` (`apiVersion: 0`) reaches the cli's handshake wait | `n_peer_sidecar_plus_two_fake_peers_kill_one` |
| T-02 | Decision combination — input threading                | `tool_call` decision, both peers touch the input (`--touch`)                               | the combined data's input carries `alpha-touched` and `beta-touched` (architecture order: sidecar → alpha → beta) and the original `command`      | `n_peer_sidecar_plus_two_fake_peers_kill_one` |
| T-03 | `extension_tool_call` routes to the owning peer       | call `beta_tool`                                                                             | success; beta's text result (`beta says hi`)                                                                                                       | `n_peer_sidecar_plus_two_fake_peers_kill_one` |
| T-04 | Kill one peer mid-session (no respawn)                | `child_kill` on alpha while the session runs                                                 | alpha → `Degraded` (EOF); **only alpha's tool drops** — the model set is `[beta_tool]`; alpha's tool is no longer routable (the typed `Unknown extension tool: alpha_tool` error); a `tool_call` decision still succeeds via beta (no `alpha-touched`); the sidecar's exit-code semantics are preserved (clean shutdown, no failure recorded); beta exits on `session_shutdown` → `Stopped` | `n_peer_sidecar_plus_two_fake_peers_kill_one` |
| T-05 | First `block` wins                                    | sidecar slot dead (spawn failure); alpha `--block`, beta `--touch`; `tool_call` decision     | the response is alpha's block data (`result.block: true`, reason `blocked by alpha`); beta is never asked (no `beta-touched`)                   | `first_block_wins_and_collision_drops_later` |
| T-06 | Tool name collision → later peer's tool dropped       | alpha and beta both register `shared` (path order alpha < beta)                              | the model tool set has exactly one `shared` tool (the earlier peer owns it; the collision diagnostic is logged once)                             | `first_block_wins_and_collision_drops_later` |

Regression net: the full existing suite (notably `tests/extension_bridge.rs`
— the sidecar e2e harness) stays green — the sidecar path (handshake,
decisions, tools, dialogs, panes, provider streams, exit codes) runs
through the runtime unchanged.

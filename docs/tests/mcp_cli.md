# E5S9 `pi mcp` CLI (WP6, v0 slice)

Test files: `tests/mcp_cli.rs` (+ the unit tests in `src/mcp_cli.rs` `mod tests`)
Issue: E5S9 (`docs/epics.md` — MCP remainder; branch `feat/e5s9-mcp-remainder`, PR pending)

| ID   | Scenario                                              | Input / setup                                                                                          | Expected result                                                                                                                              | Test name                                          |
| ---- | ----------------------------------------------------- | ------------------------------------------------------------------------------------------------------ | -------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------- |
| T-01 | add/list/remove round-trip                            | pre-existing mcp.json (another entry + an unrelated top-level key); `mcp add fixture -- node <fixture>`; `mcp list`; `mcp add fixture --url …`; `mcp remove fixture` | add writes command+args (the other entry + the key untouched); `list` connects (exit 1 via the unconnectable `other` entry) and prints `fixture: connected, 2 tools`, `tools: echo, counter`, `offers resources`; re-add replaces by name (url form drops the command fields); remove takes the entry out, the other stays | `e5s9_mcp_add_list_remove_round_trip`              |
| T-02 | typed errors (unknown name + add validation)          | `mcp remove nope`; `mcp add x` (neither command nor url); both-or-neither; bad name charset; bad exposure; unknown option; invalid config entry; no config at all | unknown remove → exit 1, error names the configured servers, file untouched; each add validation → exit 1 writing nothing; an invalid entry → `config error` on stderr + exit 1; no config → `No MCP servers configured.`, exit 0 | `e5s9_mcp_typed_errors`                            |
| T-03 | login/logout typed rejection (E3S6)                   | `mcp login docs`; `mcp logout docs`; `mcp login` (no name)                                              | exit 1; stderr says "not implemented … E3S6" (D17 backlog, PO 2026-11-24); no mcp.json written; a missing name is the usage error, still exit 1 | `e5s9_mcp_login_logout_typed_rejection`            |
| T-04 | help + unknown command                                | `mcp` (bare); `mcp --help`; `mcp bogus`                                                                 | bare/`--help` print the usage block (exit 0); unknown → `error: Unknown mcp command "bogus".` (exit 1)                                       | `e5s9_mcp_help_and_unknown_command`                |
| T-05 | Unit: option parsing + file edit                      | `src/mcp_cli.rs` `mod tests` — `parse_options_cap_and_double_dash`, `add_remove_roundtrip_preserves_entries`, `unknown_name_and_validation_are_typed_errors`, `login_logout_are_typed_rejections_naming_e3s6`, `help_and_unknown_command` | `--` ends the options and the positional cap swallows the command's own args; the edit round-trip preserves entries/keys; the rejections exit 1 | `mcp_cli::tests::*` (5 tests)                      |

Notes:

- Every e2e run spawns the real binary with `PI_CODING_AGENT_DIR` pointed at
  a fresh temp dir — the `mcp` subcommand short-circuits before provider
  resolution (no model, no sidecar, no session), like `auth`.
- v0 deviations (documented in `src/mcp_cli.rs` + cli-reference.md): no
  `--local` project file, no OAuth `add` flags, no `--json` on `list`, no
  scope column / project-file merge; the mcp.json rewrite normalizes to
  two-space indent + sorted keys (entries untouched — serde_json has no
  `preserve_order` in this workspace).
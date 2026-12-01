# with-deps core extension — dlopen test host (the dependency story)

Test files: `core-ext/with-deps/tests/host.rs` (integration, `dlopen`s
`libwith_deps.so` — the `core-ext/with-deps` cdylib, the FIRST core-ext
crate with its OWN external dependency (`humantime`, declared in the
crate's own Cargo.toml, NOT the workspace root) — and drives the
original's single tool, `parse_duration`, through the WP-1206
core-target ABI)
Issue: WP-1215
(`docs/roadmap/m12-rust-extension-platform/wp-1215-port-with-deps.md`)

| ID   | Scenario                                                          | Input / setup                                                            | Expected result                                                                                                                                        | Test name                                 |
| ---- | ------------------------------------------------------------------ | ------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------ | ------------------------------------------- |
| H-01 | Init + tool registration parity (dlopen host, headless seed)       | `pi_ext_core_init_v2(api)` on the cdylib (which links `humantime` itself), seed `{mode: "json", cwd: /tmp}` | returns 0; exactly ONE tool registered, field-for-field parity with `with-deps/index.ts`: name `parse_duration`, label `Parse Duration`, description `Parse a human-readable duration string (e.g., '2 days', '1h', '5m') to milliseconds`, parameters one required `duration: string` (`description: "Duration string like '2 days', '1h', '5m'"`) | `dlopen_host_drives_the_with_deps_extension` |
| H-02 | The original's e2e scenario, in-process: the acceptance `1h` step  | `invoke_tool("parse_duration", {"duration": "1h"})`                        | exactly `{"content": [{"type": "text", "text": "1h = 3600000 milliseconds"}], "details": {}}` (the original's `${params.duration} = ${ms(params.duration)} milliseconds` + its `details: {}`) | `dlopen_host_drives_the_with_deps_extension` |
| H-03 | The FORMAT function, not one example                               | `{"duration": "90m"}`, then `{"duration": "2 days"}` (space + plural — the tool description's own example), then `{"duration": "2.5ms"}` (a fractional value — the original's f64 output) | exactly `90m = 5400000 milliseconds` / `2 days = 172800000 milliseconds` / `2.5ms = 2.5 milliseconds` (each + `details: {}`) — byte for byte what the unmodified original returns | `dlopen_host_drives_the_with_deps_extension` |
| H-04 | The INVALID-input error, the original's exact throw                | `{"duration": "not-a-duration"}`                                          | exactly `{"content": [{"type": "text", "text": "Invalid duration: \"not-a-duration\""}], "isError": true}` (the original's `ms` → `undefined` → `throw new Error('Invalid duration: "<input>"')`, crossed as the in-process error convention) | `dlopen_host_drives_the_with_deps_extension` |
| H-05 | A missing/non-string `duration` is a typed error; the extension survives the error calls | `{}` (no `duration`); then a valid `{"duration": "5m"}` again | `isError: true` with `parse_duration: missing or non-string 'duration'` (the in-process core rejects it — the `hello` convention for a missing `name`); the FOLLOW-UP valid call returns `5m = 300000 milliseconds` (the extension is alive after the error calls); `shutdown` idempotent | `dlopen_host_drives_the_with_deps_extension` |

The A/B baseline (the unmodified TS original) stays
`tests/extension_bridge.rs`' `bridge_scenario_end_to_end` (which loads
the original `with-deps/` dir — its npm `ms` dependency resolved by
jiti — through the sidecar) — untouched by this WP and green in the WP
run. The in-core e2e (loading through the real core) is
`tests/core_ext.rs`' D-01 (`docs/tests/core_ext.md`): the same
scenario — `1h` → `1h = 3600000 milliseconds` + the invalid-input
error — over the real binary with the manifest gate.

The `humantime` ↔ npm `ms` semantic deltas (documented, per the WP the
point is the dependency story, not parser byte-parity; the scenario
inputs are byte-exact) are pinned in the crate module doc
(`core-ext/with-deps/src/lib.rs`): `humantime` is more permissive
(multi-component `1h30m`/`1h 50m`, sub-millisecond `ns`/`us`/`µs`,
months, `wk`/`wks`, whitespace-padded `" 1h"`/`"1h "` incl. nbsp —
`ms`'s anchored regex errors, `humantime` skips the whitespace) and
more strict (bare numbers, negative values, leading-dot decimals
`.5s` = 500 in `ms` / an error here, overflow-sized numbers — `ms`
succeeds as JS f64, `humantime`'s checked arithmetic errors,
case-sensitive units — `1M` diverges in VALUE: `ms` reads one minute,
`humantime` one month); same value, different rendering (inputs ≥
~1e18 s — `ms` JS exponential `1.8446744073709552e+22` for
`18446744073709551615s`, port Rust f64 Display
`18446744073709552000000`; sub-nanosecond `0.0000000001s` — `ms`
`1.0000000000000001e-7 milliseconds`, port `0 milliseconds`,
integer-ns division drops the sub-ns fraction); empty input errors on
both (different messages); inputs >100 chars are refused by `ms` but
parsed by `humantime`.

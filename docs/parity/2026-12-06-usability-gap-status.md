# Usability-gap-audit — Status (Original 2026-12-06 @ `534c3ec`, nachgezogen 2026-12-14 @ `ab5ebc9`)

> Vergleich der [Usability-Gap-Audit vom 2026-12-03](2026-12-03-usability-gap-audit.md)
> (Abschnitt §2, 19 Lücken) gegen den aktuellen Stand von `main` (`534c3ec`,
> 2026-12-06 — PR #214…#226 sind drin).
> **Methode:** zwei read-only Vergleichs-Subagents (pi, qwen3.8-27b) haben die
> Audit-Aussagen gegen `docs/epics.md` (Epic-E5-Tabelle) und den Quellcode
> spot-checked (2–4 gezielte Checks pro Lücke, grep/read, kein Build/Test).
> Dieses File hielt ursprünglich **alles Offenstehende** fest.
> **Nachgezogen 2026-12-14 (Stand `main` @ `ab5ebc9`):** 18 von 19 Lücken sind
> abgearbeitet (WP1–WP15, alle via dev-cycle + Merge-Gate); die eine offene
> (P1-8 / E5S8) ist bewusst deferred per D21. Übersicht + Detailsektionen sind
> auf den aktuellen Stand gebracht.

## Übersicht — alle 19 Lücken der Audit

| Gap | Story | Status auf `main` (nachgezogen 2026-12-14 @ `ab5ebc9`) | PR |
|---|---|---|---|
| P0-1 First-Run statt silent `fake` | E5S18 | ✅ done | #221 |
| P0-2 System-Prompt + Kontext-Discovery | E5S1 | ✅ done (Audit-Zeile veraltet, s. Anhang) | #219 |
| P0-3 24/43 Catalog-Provider unerreichbar | E5S6 | ✅ **done** (24/24 — alle 43/43 Catalog-Provider erreichbar; E5S6-Stack PRs #229, #231, #232) | #229, #231, #232 |
| P1-1 Tools 4/8 + Tool-Selection | E5S4 | ✅ done | #220 |
| P1-2 In-Session-Verwaltung + Output | E5S5 | ✅ **done** (alle Slices: `/compact`, `/new`, `/tree`+double-Esc, `/fork`, `/clone`, `/name`, `/session`-Stats, `/import`, `/export` (HTML/JSONL), `/share` + `/bug` (lokal — hosted-Upload dokumentierte v0-Lücke), RPC-Session-Commands inkl. `export_html`/`export_jsonl`/`import_session`/`share_session`/`bug_report`) | #226, WP4b |
| P1-3 Thinking wire + Display | E5S2 | ✅ done | #222, #223 |
| P1-4 CLI-Fläche dünn | E5S12 | ✅ done (WP5a #237 + WP5b #239) | #237, #239 |
| P1-5 MCP-Rest (CLI, OAuth, Resources) | E5S9 | ✅ done (WP6, v0-Slice) | #240 |
| P1-6 js/ts-Builtins auf Rust-only-Default | E5S15–E5S17 | ✅ done (E5S15 #241 + E5S16 #242 + E5S17 #244) | #241, #242, #244 |
| P1-7 RPC 1/33, kein SDK | E5S3 + E5S14 | ✅ done (WP10 RPC-Fläche + WP11 in-process SDK) | #248, #250 |
| P1-8 Paket-Management + Self-Update | E5S8 | ❌ nicht angefangen (D21-deferred) | — |
| P2-1 TUI-Advanced-Terminal-Features | E5S10 | ✅ done (WP13) | #253 |
| P2-2 `ext new` braucht Checkout | E5S19 | ✅ done (WP12) | #252 |
| P2-3 Status-Bar: Token/Context | E5S20 | ✅ done | #224 |
| P2-4 Settings-Surface | E5S21 (Slice) | ✅ done (Slice, Rest by design offen) | #225 |
| P2-5 Provider wire fidelity | E5S13 | ✅ done (WP14) | #255 |
| P2-6 Classifier + Image-Modelle | E5S11 | ✅ done (WP15) | #256 |
| P2-7 Env-Var-Parität | E5S21 (Slice) | ✅ done (Slice, Rest → E5S12) | #225 |
| P2-8 `[pi-ext]`-Zeilen vor Alt-Screen | (kein Story) | ✅ done | #217 |

**Zusammen: 18 von 19 Lücken abgearbeitet; die eine offene (P1-8 / E5S8) ist
bewusst deferred per D21.**
Alle "done"-Markierungen sind im Code gegen-checked (Evidenz in der
Audit-Datei/`epics.md` + den je-weiligen WP-Review-Verdiensten in den PRs).

---

## Details (Teil 1) — alle inzwischen done

### P1-2 — In-Session-Session-Management + Session-Output (E5S5) — **done**

**Fertig (Slice 1, PR #226):** `/compact [instructions]` im TUI führt die
bestehende Compaction-Pfad on-demand aus (`compact_on_demand`,
`src/agent.rs:2071`; `reason`-Feld auf dem `CompactionEntry`; Outcome im
Transcript inkl. Fehlerbericht `compact: failed — {reason}`); im `/`-Menü wired
(`src/tui/commands.rs:107`, Dispatch `src/tui/mod.rs:538-549`).

**Fertig (Slice 2, 2026-12-06):** die in-session Lifecycle-Commands nach
Upstream-Semantik (pin 64a15f4):

- `/new` — neue Schwestern-Session (gleiche Datei, neue Session-Datei neben
  der aktuellen; Identität + Transcript + Usage im Prozess neu; Upstream-`
  ✓ New session started`-Zeile im Transcript).
- `/name [name]` — `session_info`-Entry (Upstream-`appendSessionInfo`-
  Sanitizing: Newline-Runs → ein Leerzeichen, trim; leer = Titel weg);
  bare `/name` zeigt den aktuellen Namen bzw. Usage-Hinweis; Name im
  Statusbar-Segment (`cwd • name`, Upstream-Footer).
- `/fork` — User-Nachrichten-Selektor (Upstream `showUserMessageSelector`),
  Fork VOR der gewählten Nachricht (neue Datei, `parentSession` = alte id),
  gewählter Text wird im Editor neu eingegeben (Upstream `selectedText`).
- `/clone` — Kopie der Session an der aktuellen Position (Upstream
  `fork(leafId, {position: "at"})`; leere Session: Upstream-Tippfehler
  `Cannot clone session: no current entry selected`).
- `/tree` + double-Esc (leerer Editor, 500 ms — Upstream
  `doubleEscapeAction`-Default `tree`) — Baum-Ansicht mit `●`-Leaf-Marker;
  Auswahl = In-Datei-Navigation (`SessionManager.branch()`, nächste
  Ergänzung wird Kind des Eintrags); Upstream-Lücken v0: keine
  Branch-Zusammenfassung/Labels, `doubleEscapeAction`-Setting fehlt
  (E5S10).
- `/session` — Upstream-`get_session_stats`-Form: Nachrichten-/Tool-Zählungen
  über alle Entries, Tokens aus Assistant/ToolResult/Compaction-
  `usage`, Cost aus den `usage`-Entries (`costUsd`), `contextUsage` wenn
  Kontextfenster bekannt.
- RPC: `new_session`, `set_session_name`, `fork`, `clone`, `get_tree`,
  `get_fork_messages`, `get_session_stats` (Upstream-Response-Formen;
  `parentSession` bei `new_session` wird akzeptiert und ignoriert —
  dokumentierte v0-Abweichung; Extension-Cancel-Events
  `session_before_switch`/`session_before_fork` nicht verdrahtet,
  `cancelled` ist immer `false`).
- E2E: `tests/rpc.rs` (`e5s5_rpc_session_lifecycle`,
  `e5s5_rpc_fork_rejects_non_user_entries`) + Unit-Tests (`session::wp4a_tests`,
  `tui::tests::wp4a_*`); TUI-Dispatch-Tests für alle sechs Commands und den
  double-Esc.

**Fertig (Slice 3 / WP4b, 2026-12-07):** die Session-I/O-Commands nach
Upstream-Semantik (pin 64a15f4), Core-Logik in `src/session_io.rs` +
Apply-Funktionen in `src/agent.rs`:

- `/export [path]` — Upstream-`handleExportCommand`: `.jsonl`-Argument →
  JSONL (Upstream-`serializeSessionBranch`: Header mit frischem Timestamp +
  aktive Branch root→leaf mit re-linearisierten `parentId`), sonst HTML
  (Upstream-`exportToHtml`-Semantik: self-contained Transcript mit
  Nachrichten, Tool-Calls/Results, Thinking, Modell-/Compaction-Changes +
  Global-Stats: Zählungen, Tokens, Cost; System-Prompt + Tool-Schemas als
  zusammenklappbare Blöcke — die v0-Abweichung: server-side gerendert statt
  JS-Template, gleicher Inhalt/Aufbau, keine byte-identischen Bytes);
  Default-Namen im CWD (`session-<ts>.jsonl`, `pi-rust-session-<basename>.html`).
- `/import <path.jsonl>` — Upstream-`importFromJsonl`: Copy in das Session-Dir
  (Basename erhalten; bestehender Name → Upstream-`-1`/`-2`-Suffix,
  niemals Overwrite; `sourceAlreadyStored` wird in-place wiederverwendet),
  dann Open der Copy: die `Session::load` VALIDIERT (corrupt/truncated →
  typisierte, actionable Fehler mit Datei + Problem, z.B. `line 3 of … is
  not valid JSON`; bei Fehlschlag wird die Copy entfernt — Store bleibt
  unverändert, kein Partial-Import; Reihenfolge jetzt Upstream-parität:
  copy → open, die frühere v0-Abweichung „validiert vor dem Copy“ ist weg)
  und MIGRIERT v1/v2-Dateien automatisch auf v3 (Upstream-`migrateV1ToV2`/
  `migrateV2ToV3`: v1 → `id`/`parentId`-Kette + Compaction-
  `firstKeptEntryIndex` → `firstKeptEntryId`; v2 → `hookMessage`-Role →
  `custom`; die Copy wird als v3 neu geschrieben, die Quelldatei bleibt
  unverändert — `session-format.md`: Legacy-Dateien werden bei der Load
  migriert). Danach Session-Swap (ID + CWD der Datei bleiben erhalten →
  resumable); v0-Lücke: das Upstream-Confirm-Dialog fehlt.
- `/share` — Upstream-`shareSession`, der lokale Teil: Share-JSONL
  (Branch + trailing `pi.share`-Custom-Entry mit System-Prompt +
  Tool-Schemas, Upstream-`createShareTrailingEntries`-Form) + HTML-Export in
  einem `pi-share-<uuid>`-Tempdir; v0-Lücke: der Hosted-Upload (Radius-
  Gateway, `gh gist`-Fallback) braucht einen Service → Artefakte bleiben auf
  Disk, die Antwort trägt die Lücke als Note.
- `/bug [description]` — Upstream-`reportBug`, der lokale Teil:
  Paste-ready-Report `pi-bug-report-<id>.md` im CWD (Upstream-
  `collectBugReportMetadata`/`collectBugReportDiagnostics`-Form: pi-rust-
  Version/Plattform, Modell + Thinking-Level, Session-ID/Datei/CWD/Stats,
  fehlgeschlagene Assistant-Turns, Transcript) + `pi.bug-report`-Session-
  Record-Entry (Upstream-`recordInSession`); v0-Lücken: kein Zip, kein
  Upload (kein Issue-Tracker-Post), kein Modell-geschriebener Summary.
- RPC: `export_html` (Upstream-RPC-Command, `outputPath` → `{path}`),
  `export_jsonl` (pi-rust-Zusatz für den TUI-`.jsonl`-Pfad),
  `import_session`, `share_session`, `bug_report` (Upstream hat diese drei
  nur im TUI; Command-Namen im pi-rust-Hausstil).
- E2E: `tests/rpc.rs` (`e5s5_rpc_export_jsonl` — Byte/Zeilen-Prüfung,
  `e5s5_rpc_export_html` — Inhalts-/Struktur-/Escape-Prüfung, `e5s5_rpc_
  import_roundtrip` — export→import→Resumable + `-1`-Suffix, `e5s5_rpc_
  import_rejects_corrupt_files` — typisierte Fehler + unveränderter Store,
  `e5s5_rpc_import_old_versions` — v1/v2-Import: Migration auf v3 in der
  Store-Copy + Resumable + Quelle unverändert, `e5s5_rpc_share_writes_the_
  artifacts`, `e5s5_rpc_bug_report_content`) +
  Unit-Tests (`session_io::wp4b_tests`, `session::wp4b_import_tests` —
  hostile Files + v1/v2-Fixtures in `tests/fixtures/session-import/`);
  `Session::load`-Fehler jetzt mit Zeilennummer + fehlender Parent-ID
  (actionable Import-Validierung).
  Alle RPC-Commands werden mit `serde_json` gebaut (keine rohe Pfad-
  Interpolation in JSON-Strings — Windows-portabel), und Pfad-Assertions
  kanonisieren beide Seiten (macOS `/var` → `/private/var`).

**Completeness Round 1 (2026-12-07):** Review-Gap „v1/v2-Import-Akzeptanz“
+ CI-Portabilität (macOS/Windows): Upstream akzeptiert v1/v2-Session-Dateien
beim Import (Auto-Migration auf v3 bei der Load — `session-format.md`
§Session Version, `migrateV1ToV2`/`migrateV2ToV3` in `session-manager.ts`).
Portiert nach `Session::load` (`migrate_to_v3`): v1 → `id`/`parentId`-Kette
(8-Zeichen-IDs, Collision-geprüft) + Compaction-`firstKeptEntryIndex` (volle
Datei-Position, Header = 0) → `firstKeptEntryId`; v2 → `hookMessage`-Role →
`custom`; Header auf `version: 3`. Die migrierte Datei wird in-place als v3
neu geschrieben (Upstream-`_loadEntries` rewrites immediately after a
migration) — beim Import ist das die Store-Copy, die Quelldatei bleibt
unverändert; beim Resume (`--session-file`/Picker) die geladene Datei selbst.
`/import`-Reihenfolge jetzt Upstream-parität (copy → open; Copy bei
Fehlschlag entfernt, `sourceAlreadyStored` via Datei-Identität statt
String-Vergleich — macOS-`/var`→`/private/var`). macOS-E2E: die 4 gefallenen
Pfad-Assertions kanonisieren jetzt beide Seiten; Windows-E2E: alle
`tests/rpc.rs`-RPC-Commands via `serde_json` gebaut (48 Call-Sites,
`rpc_cmd` nimmt jetzt ein Params-Objekt). Neue Fixtures `v1-linear.jsonl`
(+ `hookMessage`-Eintrag in `v2-header.jsonl`), neue Tests
`session::wp4b_import_tests::old_version_files_migrate_to_v3_on_load` (+
geflippter v2-Assert in `hostile_files_…`) + E2E `e5s5_rpc_import_
old_versions`. Commit e6c85a7.

**Bug Round 1 (2026-12-08):** HIGH HTML-metadata-XSS gefixt — `esc()`
jetzt auf den drei Metadata-Interpolationen in `src/session_io.rs`
(`id8` im `<title>`, Entry-`timestamp` in `ts_line`, Provider/Model-
Zeile der Assistant-Messages); der Transcript-Body war bereits escaped,
das `Created:`-Header-Timestamp auch (die Lücke war versehentlich).
Hostile Session-Metadaten (realistisch via `/import` oder `--resume`
einer Fremd-Datei) + `/export`/`/share` erzeugen keine rohen Tags mehr
im exportierten/geteilten HTML. Regression-Test
`session_io::wp4b_tests::render_html_escapes_hostile_session_metadata`
(hostile Header-ID/Entry-Timestamps/Provider-Model mit
`</div><script>alert(N)</script>` — Reviewer-Repro; ohne Fix rot:
„raw `<script>` in the HTML“, mit Fix grün). Windows-`e5s5_rpc_
export_jsonl`: die Header-CWD-Assertion kanonisiert jetzt BEIDE Seiten
(Process-CWD auf Windows ist die 8.3-Kurzform `RUNNER~1` aus
`%TEMP%`, `canonicalize` die Langform `runner` — Produkt-Verhalten
unverändert, die Header-CWD bleibt der Process-CWD). Deferred
Questions aus dem Review (KEINE Findings — Verhalten bewusst
unverändert): (a) nicht-integrale `version`-Header (`"4"`/`3.0`)
divergieren von Upstream — `as_u64().unwrap_or(1)` → destruktive
v1-Migration statt Upstream-JS-Coercion (lädt unverändert);
nur Malformed-Input (niemand schreibt String/Float-Versionen);
(b) In-place-Import (Quelle bereits im Store-Dir) einer v2-Datei mit
gebrochener Parent-Kette: die Migration schreibt die Quelle auf v3 um,
BEVOR der Ketten-Walk fehlschlägt — Import fehlschlägt („unknown
parent“), Quelle bleibt modifiziert (verlustfrei, nach Reparatur
wieder importierbar; Upstream rewrites ebenfalls in-place beim Open).
Commit bfb5ab8.

**E5S3 ist inzwischen gelandet (#248) — die RPC-Fläche ist complete.** Der
frühere „Offen (-Teil aus P1-2)“-Rest:

| Offener Teil | Status |
|---|---|
| RPC-`compact`-Command (landet mit E5S3) | ✅ done mit E5S3 (#248 — einer der 33 Commands) |
| headless `--compact` | als CLI-Flag nie gelandet; headless-Compaction läuft über den RPC-`compact`-Command (`--mode rpc`) |

(Die E5S5-Commands sind aus dem "not supported in v0"-Fall-through weg —
von den 16 unverbundene Menü-Einträgen — `new, tree, fork, clone, name,
import, export, share, bug, settings, scoped-models, copy, changelog, login,
logout, reload` — stehen 9 in der P1-2-Acceptance und sind alle erledigt.
Die übrigen 7
(`settings, scoped-models, copy, changelog, login, logout, reload`) sind
Upstream-Parity ohne eigene Audit-Lücke.)

---

### P0-3 — 24 von 43 Catalog-Provider unerreichbar (E5S6) — **done (43/43 erreichbar)**

**Slice a (E5S6-Stack, PR #229, 2026-12-06):** die 15
openai-completions-Provider sind Core-Drivers —
`ant-ling`, `baseten`, `moonshotai`(±`-cn`), `nvidia`, `qwen-token-plan`×4,
`xiaomi`×4, `zai`, `zai-coding-cn` — durch die bestehende
OpenAI-kompatible Familie (`compat_family_base`,
`src/provider/mod.rs`), Base-URLs aus dem gefrorenen Catalog (D14),
tool-call-Runs e2e gegen Mock-SSE.

**Slice b (E5S6-Stack, PR #231, 2026-12-06):** `minimax`(±`-cn`) als
Anthropic-kompatible Core-Drivers (Base-URLs aus dem Catalog:
`api.minimax.io/anthropic` / `api.minimaxi.com/anthropic`, der Driver
hängt `/v1/messages` an). Die 4 Multi-API-Gateways `fireworks`,
`opencode`(±`go`), `vercel-ai-gateway` mit per-Model-Dispatch über die
Catalog-Einträge (`api` + `baseUrl`, `src/provider/mod.rs`):
`openai-completions` → OpenAI-Chat/Completions-Driver,
`anthropic-messages` → Anthropic-Messages-Driver, `google-generative-ai` →
Google-Driver (arbeitet generisch mit Custom-Base-URL, mock-e2e-geprüft);
die Modell-`baseUrl` gewinnt über die Provider-Default. Die übrigen
Wire-APIs von slice b landen in slice c (unten).

**Slice c (E5S6-Stack, PR #232, 2026-12-06):** die vier restlichen
Wire-APIs als Core-Drivers — `mistral-conversations` (Mistral
`/v1/chat/completions`, 9-Zeichen-Tool-Call-Id-Normalisierung,
`reasoning_effort`/`prompt_mode`-Thinking-Felder), `openai-responses`
(OpenAI-Responses-Wire — die `opencode`(±`go`)-Gateway-Modelle, die
typisierten Reste aus slice b, jetzt live), `typesafe-system-one`
(TypeSafe-Classifier-Wire `POST /systemone`, nicht-streamendes JSON;
die Konversation reist als Modell-`state`, keine Tool-Oberfläche) und
`openai-codex-responses` (der `openai-codex`-Provider:
`chatgpt.com/backend-api/codex/responses`, `instructions`-Feld,
ChatGPT-Auth-Header inkl. `chatgpt-account-id`; Auth-Seam: die
gespeicherte ChatGPT-OAuth-Credential wird Core-seitig refreshed
(upstream `refresh_token`-Grant, kein PKCE), Account-Id aus dem
`chatgpt_account_id`-JWT-Claim (wie upstream bei der Anfrage);
Fallback: eingeklebtes ChatGPT-Sign-in-Token über die api-key-Seam;
nicht-ChatGPT-Credentials sind typisierte Rejections mit
Credential-Namen. SSE-Transport; der WebSocket-Transport ist E5S13).
Der generische typisierte Bail für unbekannte `api`-Werte bleibt als
Vertrag (kein Catalog-Modell trifft ihn mehr).

**Stand: 43/43 erreichbar** — E5S6 done. (15 Core-Drivers + 4
Provider-Plugins + 15 openai-completions-Core-Drivers + 2
anthropic-messages-Core-Drivers + 4 Gateway-Core-Drivers + mistral +
typesafe + openai-codex). Kein Catalog-Provider bleibt typisierte
Rejection (`not_supported_v0` trägt nur noch die sidecar-routeten
Plugin-Namen `xai`/`meta`/`github-copilot`).

- D19 (2026-11-28, Option 1): **alle 43** werden erreichbar (Core-Drivers oder
  Provider-Plugin-ABI, E4S1) — erfüllt.
- **P0** — war der einzige offene P0; mit slice c geschlossen.

---

## Details (Teil 2) — alle done, außer P1-8 (deferred per D21)

### P1-4 — Model/Provider-CLI-Fläche dünn (E5S12) — ✅ DONE (2026-12-09)

Geliefert in zwei gestapelten PRs (Upstream-cli.md-Parität, Flags/Aliases
exakt; `docs/cli-reference.md` diff-getestet):

- **WP5a (#237, `461fb24`):** One-Shot-Matrix (positional / `@file` /
  piped stdin — gleicher Transcript), `-c/--continue`, `--session`,
  `--session-id`, `--session-dir` (CLI > Env > Settings), `--no-session`,
  `-n/--name`, `--fork`+`--session-id`, `--api-key` (run-only, auth.json
  unverändert), `--thinking`, `--models`/`--list-models`, Mode-Auto-
  Selektion (non-TTY ⇒ print, Upstream-`resolveAppMode` exakt).
- **WP5b (#239, `fd89df6`):** `--system-prompt`/`--append-system-prompt`
  (Text+Datei), `-e/-ne`, `--no-mcp`, `--skill/-ns`,
  `--prompt-template/-np`, Theme-Flags, `-nc`, `--verbose`, `--offline`
  (lokaler Snapshot, `PI_OFFLINE`-Äquivalent), `--export` (reuset den
  E5S5-Export), `auth logout/check/print-api-key/print-bearer-token`
  (Upstream-Exit-Codes 0/1/2 + Output-Shapes).
- Review-Nachweis: beide Zyklen completeness+bug complete/clean
  (WP5a: 1 Completeness-Gap, 4 Bugs; WP5b: 3 Completeness-Gaps, 2 Bugs +
  2 Regressionen — alle gefixt, Re-Reviews clean). CI grün alle 3 OSes.
- Dokumentierte v0-Subsets: Theme-Applikation TUI-only, `--tui-mode
  regular`, `builtin:<name>`, Bearer-Refresh, fuzzies Auth-Matching.
- Vorbestehend, separat follow-up (nicht in diesem Slice): explizites
  `-p` auf einem TTY öffnet weiterhin das TUI statt print.

### P1-5 — MCP-Rest: Management, OAuth, Resources (E5S9) — ✅ DONE (v0-Slice, 2026-12-10)

Geliefert in WP6 (#240, Upstream-mcp.md-Parität):

- **Resource-Tools:** `list_mcp_resources`, `list_mcp_resource_templates`,
  `read_mcp_resource` (Modell-deklariert, `mcp__<server>__...`-Naming,
  aufgerufen gegen den Fixture-Server).
- **`pi mcp` CLI:** `add`/`remove`/`list` verwalten das Agent-Dir
  `mcp.json` (Upstream-Shape, bestehende Entries unberührt, typed
  Errors); `login`/`logout` = typed Rejections mit E3S6-Verweis (kein
  OAuth in diesem WP — D17).
- **`/mcp` TUI-Command:** Server-Liste + Live-Status (connected/tool
  count/error).
- **mcp.log:** Agent-Dir-Lifecycle-Log (initialize/list/call) nach
  Upstream-mcp.md.
- **`mcp_servers` Prompt-Sektion:** listet konfigurierte Server + deren
  Tools (E5S1-Section-Ordering).
- Review: Completeness COMPLETE; Bug-Runde 1 (3 Bugs: HIGH-Deadlock
  Re-Lock, Serve-Loop-ID-Reuse, mcp.json-Race) → Fix; Bug-Runde 2
  (Pagination-ID-Undercount) → Fix; finale Re-Review clean. CI grün
  (bench idle-RSS beim Re-Run within band — WP6 hebt idle-RSS von 5.4
  auf ~8 real an, Re-Baseline-Entscheidung offen).
- Dokumentierte v0-Limits: HTTP-Server-Resources, cursor-Pagination =
  typed rejection, Sektion-Char-Caps, Binary-Resource-Temp-File,
  `--local`/`--json`/scope-Spalte.

### P1-6 — js/ts-Builtins (codemode/llama/tool-search) fehlen im Release-Default (E5S15–E5S17) — ✅ DONE

- Die Rust-only-Sidecar-skip-Regel ist intakt (`src/cli.rs:874-889`):
  Release-User ohne TS-Extension läuft Node-free **und** ohne
  codemode/llama/tool-search (Upstream liefert sie immer).
- D22 (2026-12-03, [ADR 0007](../adr/0007-core-native-builtins.md)): Regel
  bleibt, die drei Builtins werden core-native portiert —
  **E5S15** tool-search (Bm25-Ranker), **E5S16** llama-Provider (GGUF +
  HuggingFace), **E5S17** codemode (eingebettetes QuickJS via `rquickjs`).
- **E5S15 tool-search: DONE (WP7, #241, 2026-12-10):** core-natives
  `tool_search` (src/tool_search.rs, reines Rust-BM25, Upstream-Formeln
  k1 1.2/b 0.75, name ×3/namespace ×0.5), Upstream-Aktivierung (aktiv bei
  MCP-Tools), Sidecar-Hosting entfernt, Node-free-e2e + 11 Unit-Vektoren
  (BM25-Score auf 1e-9 gepinnt). Review: Completeness COMPLETE; 2 Bugs
  (MED limit-Float, LOW await_indirect-Re-Arm) → Fix → Re-Review clean.
  v0-Limits (Shortcut-Kommentare): Tokenizer ohne NFC/Unicode-
  Segmentierung; Codemode-Exposure-Autoaktivierung + `searchTools()` +
  Resource-Tools-indirekte Erreichbarkeit → E5S17; geladener Set-State
  pro Session (kein Transcript-Record). Vorbestehend (nicht hier):
  `--mode rpc` hängt nicht-deterministisch auf Rust-only-Runs (auf Base
  reproduziert) — Follow-up-WP vorgeschlagen.
- **E5S16 llama: DONE (WP8, #242, 2026-12-10):** core-nativer llama-
  Provider (src/provider/llama.rs): Router-Client (List/Props/Load/
  Download, SSE-Watch + Poll-Cadences + Progress-Event-Shape nach
  Upstream), HuggingFace-Client (Token-Discovery, Search, Details mit
  handgeschriebenem Quantization-Matcher), Model-Resolution streamt über
  den built-in `OpenAiDriver` (Upstream mappt llama auf
  `openai-completions` — kein neuer Wire). Sidecar-llama-Hosting
  entfernt. Node-free-e2e (Cache-Hit/miss, Tool-Call, `LLAMA_API_KEY`,
  typed errors) + 14 Unit-Vektoren. Review: Completeness COMPLETE;
  5 Bugs (3 MED: Unicode-Shard-Suffix-Panic, failed-download-still-
  streams, kein Download-Deadline; 2 LOW: SSE-Watch-Timeout, Progress-
  Overflow) + 1 Residual (HF-Size-Sum-Overflow) → 2 Fix-Runden →
  Re-Review clean. v0-Scope (notiert): `/llama`-TUI-Manager (Progress-
  Line als Ersatz), Classifier/Decision-Models, Chat-Template-Thinking-
  Map, `auth login llama` (env-only), Runtime-`pi.setModel`.
- **E5S17 codemode: DONE (WP9, #244, 2026-12-11):** core-natives codemode
  — eingebettetes QuickJS via `rquickjs` (die einzige autorisierte neue
  Dep; Cargo.toml mit E5S17/ADR-0007-Kommentar), Prelude-Surface
  byte-identisch zu Upstream, Tool-Bridge durch die
  Permission-Gate-Pipeline, `models.*` mit typed E5S11-Fehler,
  `store()`/`load()` via `codemode-store`-Entries, `@options`/
  `inlineBudget`, Sidecar-codemode-Hosting entfernt. Kuratiertes
  6-Skript-Referenzset ist die gepinnte Abnahme (Upstream-Corpus nicht
  vendored). Review: Completeness COMPLETE (nach 4-Gap-Fix-Runde);
  Bug-Runde 1 (4 Bugs: HIGH unkillable Runaway → StopOnDrop, MED
  nested-call-Timeout, MED >1MB-Input-Cap, LOW Timeout-Misreport) → Fix;
  Bug-Re-Review clean. **Windows-Limitierung (dokumentiert, nicht
  vollbehoben):** `timeout_ms` unterbricht auf Windows einen In-Flight-
  Nested-Call nicht (der tokio::process-Dispatch verhindert das Feuern des
  Runtime-Timers bis das Kind endet — der Call läuft zu Ende, der Timeout
  wird danach gemeldet); ein standalone Runaway-Skript wird weiterhin
  prompt abgeschnitten. Bench-`idle_rss_mb`-Re-Baseline (seit WP6 veraltet)
  bleibt offene PO/User-Entscheidung.

### P1-7 — RPC 1/33 Commands, kein Embedding-SDK (E5S3 + E5S14) — ✅ DONE

Geliefert in zwei gestapelten PRs (D20 volle Parity, gemergt als Stack #251):

- **WP10 (#248, E5S3):** volle RPC-Command-Fläche — die 32 fehlenden Upstream-
  Commands verdrahtet (typisierte Shapes); dev-cycle completeness COMPLETE,
  bug-review clean, CI grün alle 3 OSes. Schließt auch den RPC-`compact`-Teil
  aus P1-2.
- **WP11 (#250, E5S14):** in-process-Embedding-SDK — lib-Target auf dem bin-Crate
  + externes `sdk-e2e/`-Crate (`src/sdk.rs`, `docs/sdk.md`); completeness
  COMPLETE, 3 Bugs in einer Fix-Runde, Re-Review clean.

### P1-8 — Kein Paket-Management, kein Self-Update (E5S8, backlog — **deferred per D21**)

Keine `pi install/remove/uninstall/list/update/config`-Subcommands. Explizit
zurückgestellt (D21, 2026-11-28, Option 3) bis Usage-Patterns klar sind —
bewusst offen, nicht vergessen.

### P2-1 — TUI-Advanced-Terminal-Features (E5S10) — ✅ DONE

Geliefert in WP13 (#253): Mouse (Selection/Scrollrad + OSC 52-Clipboard),
Inline-Bilder (kitty + iterm2), OSC 8-Hyperlinks, truecolor, External-Editor
(`$VISUAL`/`$EDITOR`-Round-Trip), Tab-File-Completion, Working-Indicator,
`/settings`-Menü (11 Felder) + `/reload`. dev-cycle completeness COMPLETE +
bug-review clean nach 2 Fix-Runden; CI grün alle 3 OSes. PTY-Acceptance-Tests
sind Linux-only (Windows/macOS dokumentierter manueller Smoke per Story-AC4).

### P2-2 — `ext new` (Rust-Extension-Authoring) braucht Source-Checkout (E5S19) — ✅ DONE

Geliefert in WP12 (#252): `ext new` scaffoldet aus der installierten Release
(Installed-Layout-Resolution + Release-Pipeline), kein Source-Checkout mehr
nötig. dev-cycle completeness COMPLETE + bug-review clean (1 MED in einer
Fix-Runde); CI grün alle 3 OSes.

### P2-5 — Provider-Wire-Fidelity: compat/retry/cache (E5S13) — ✅ DONE

Geliefert in WP14 (#255): typisierte `compat`-Flag-Maschinerie (per
Provider/Modell, in den Drivern geortet), Upstream-`retry.*`-Settings
(maxRetries/Backoff/retryable classes), prompt-cache + Cache-Stats, die
fehlenden Stream-Fields (temperature/`toolChoice`/session-id). dev-cycle
completeness COMPLETE + bug-review clean nach 1 Fix-Runde (HIGH: `--thinking
off` aktivierte Thinking auf dem Wire; MED: project-level retry ignoriert);
CI grün alle 3 OSes.

### P2-6 — Classifier + Image-Modelle unerreichbar (E5S11) — ✅ DONE

Geliefert in WP15 (#256): `models.classify()` + `models.generateImages()` in
codemode (live, statt typed E5S11-Fehler), `ctx.modelRegistry` löst
classifier/image-Modelle aus dem Frozen-Katalog (73/72), Sidecar-Stub entfernt.
dev-cycle completeness COMPLETE + bug-review clean nach 1 Fix-Runde (3 LOW
Error-Message-Kosmetik + 1 Doc-Fehler); CI grün alle 3 OSes.

---

## Anhang

### Veraltete Markierungen in der Audit-Datei (2026-12-03-File)

1. **P0-2-Zeile** sagt noch `tracked — E5S1`; `epics.md` + Code (PR #219,
   `src/prompt.rs`: Preamble, `<tools>`/`<rules>`, `AGENTS.md`/`CLAUDE.md`-Walk,
   `SYSTEM.md`/`APPEND_SYSTEM.md`, PoC-Placeholder weg) zeigen **done** →
   Markierung fehlt in der Audit-Datei.
2. **Zeilenverweise** durch PR #219–#226 verschoben (Aussagen selbst korrekt),
   z. B.: P1-6 `src/cli.rs:807-821` → `874-889`; P1-7 `src/cli.rs:1833-1874` →
   ~`1968-2010`; P1-2 Fall-through `src/tui/mod.rs:450` → `556`.

### Bewusst partiell (Slice-Markierungen korrekt, Rest ist Scope anderer Stories)

- **P2-4 (E5S21-Slice):** `sessionDir`/`compaction`/`shellPath`/`hideThinkingBlock`
  + Unknown-Key-Diagnostic sind da; die ~35 restlichen Upstream-Settings-Fields
  bleiben by design aus; `retry.*` → E5S13, `--session-dir` (CLI) → E5S12.
- **P2-7 (E5S21-Slice):** `PI_CODING_AGENT`/`AI_AGENT` + Bash-Tool-
  `PI_SESSION_*`/`PI_PROVIDER`/`PI_MODEL`/`PI_REASONING_LEVEL`-Injection
  (Parent-Strip) sind da; `PI_OFFLINE`/`PI_PACKAGE_DIR`/Telemetry/Terminal-
  Overrides → E5S12.

### Verwandt, aber nicht in der Audit nummeriert

- **E5S7** (`models.json`-Full-Field-Parity + Wire-APIs jenseits
  `openai-completions`): ebenfalls noch **backlog** (`epics.md`).

### Methodik-Einschränkungen

- Nur statische Checks (grep/read) auf einem sauberen `main`-Worktree;
  **kein** Build/Test/Laufzeit-Run (read-only-Vorgabe an die Subagents).
  PTY/TUI-Verhalten, e2e-Tests und Live-Provider wurden nicht re-verifiziert.
- Zeilennummern-Stand: `main` @ `534c3ec`.

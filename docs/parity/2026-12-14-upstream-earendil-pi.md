# Upstream-Vergleich: `earendil-works/pi` ↔ `pi-rust`

- **Datum:** 2026-12-14
- **Unser Upstream-Pin:** `64a15f4` (2026-11-16, „docs(p3): Windows is a target; server identity over HTTP")
- **Upstream-`main` bei Prüfung:** `7738deaf1` (2026-12-14 19:26 UTC)
- **Methode:** Klon von `github.com/earendil-works/pi`, per GitHub-API gegengeprüft (keine URL-Rewrites/Proxies). Alle Zahlen sind `git diff 64a15f4..origin/main`.

> **Auffälligkeit (wichtig):** Alle **5343** neuen Commits tragen Author-Daten vom **2026-12-14** (einem einzigen Tag); die Committer-Daten sind auf ~36 min gepresst — die History wurde neu erzeugt/umgeschrieben. Die Fakten unten sind echt (vom GitHub-API bestätigt), aber der Verlauf ist **nicht** der normale schrittweise Upstream-Verlauf. THIS ist der Stand, wie er ist.

## Kurzfassung

| Kennzahl | Wert |
|---|---|
| Geänderte Dateien seit Pin | **5458** |
| Zeilen | **+856 694 / −76 890** |
| Neue Commits seit Pin | 5343 (alle an `2026-12-14`) |
| Neue App-Generation | **`p4`** (+ `p4-mac`, `p4-windows`) |
| Entfernte App | **`p3`** |
| Kern `packages/coding-agent` src | 116 geändert · 7 neu · 2 gelöscht |
| Upstream-Version | **1.10.0** (2026-12-11) |

## 1. Struktur-Unterschiede

### 1.1 `apps/` — neue App-Generation

| App | beim Pin | jetzt | Status |
|---|---|---|---|
| `p2` | ✓ | ✓ | existiert, **experimental** |
| `p2-mac` | ✓ | ✓ | existiert |
| `p3` | ✓ | **✗ entfernt** | **entfernt** |
| `p4` | ✗ | **✓ neu** | neuer Server-Ansatz |
| `p4-mac` | ✗ | **✓ neu** | macOS-Variante von p4 |
| `p4-windows` | ✗ | **✓ neu** | Windows-Variante von p4 |

### 1.2 `packages/` — alle vorhanden, aber stark verändert

Beim Pin schon vorhanden: `agent, ai, chord, codemode, coding-agent, durable, env, evals, mcp, schema, telemetry, tui`.

Geänderte Dateien im Diff (Top): `chord` **733**, `ai` **206**, `coding-agent` **310**, `durable` **162**, `env` 62, `evals` 58, `tui` 46, `mcp` 34, `codemode` 20.

## 2. Kern-Unterschiede (`packages/coding-agent`) — relevant für `pi-rust`

`src`: **116 geändert, 7 neu, 2 gelöscht** · `test`: 143 · `docs`: 25.

**Die 7 neuen src-Dateien:**

- `src/cli/agent-dir-arg.ts`
- `src/core/mcp-config-schema.ts`
- `src/extensions/llama/model-kind.ts`
- `src/modes/diagnostics-stderr.ts`
- `src/modes/interactive/components/easter-egg-radius.ts`
- `src/modes/interactive/program-resume-reporter.ts`
- `src/utils/flush-stdout.ts`

**Aus dem CHANGELOG (Auszug):**

*Version 1.10.0 (2026-12-11):*
- **GPT-6.3 Astra** auf den Providern `openai` + `openai-codex`.
- **llama.cpp thinking levels** aus dem chat template (z. B. Qwen3.8: `low`, `medium`, `xhigh`).
- Schnellere Transcript-Renduierung: ein Frame einer 50 000-Zeilen-Transkript-Renditur in ~8 ms statt 57 ms; non-ASCII-Wrapping ~8× schneller.

*Unreleased (neuer als 1.10.0):*
- Setting `markdown.showLinkUrls` („Show link URLs" in `/settings`).
- `ModelRuntime.dispose()` — stoppt Catalog-Refresh + Auth-Resolution einer retired model runtime.
- `@`-File-Completion im Editor fügt Pfade ohne `@`-Präfix ein.
- `powershell`-Tool setzt `POWERSHELL_TELEMETRY_OPTOUT=1` (~25 ms von ~330 ms `pwsh`-Start).
- **Windows-Perf:** `powershell`/`bash` cachen den Shell-Lookup statt `where.exe` vor jedem Befehl (~100–250 ms Ersparnis; ein `pwsh`-Befehl ~456 ms → ~331 ms).
- **Unicode-Pfad-Fix:** File-Tools drehen leading `@` nicht mehr ab + behandeln Unicode-Spaces (U+3000 etc.) korrekt.
- Mermaid-Transformer lexed nur noch bei „mermaid" (~12–18 % weniger CPU beim Streaming).
- OAuth-Refresh wird nicht mehr beim Exit verloren; ssh-Update-Check mit `BatchMode=yes`.

## 3. Die neuen Apps (Extra-Abschnitt)

### 3.1 `p4` — „One Pi per person" (NEU)

Ein **Server auf der eigenen Maschine mit einem Worker pro Session**, plus dem Befehl `p4`, der ihn startet. Gebaut auf **Chord** und **Durable**, gegen die `target-api` (`apps/p4/docs/target-api.md`).

Subcommands: `p4` (Server im Hintergrund starten, Port ausgeben), `p4 server` (Foreground), `p4 status`, `p4 stop`, `p4 restart`, `p4 apply` (geänderte Plugins rollen), `p4 list`, `p4 paths`. Default-Port **8799**. Varianten: `p4-mac`, `p4-windows`. Node **26.3.1+**; die Page braucht eine Browser mit Navigation API (Chrome 102, Safari 26.2, Firefox 147+).

### 3.2 `p2` — self-hosted Pi Durable UI (experimental)

Eine **self-hosted Pi Durable UI** aus unabhängigen Chord-Plugins. Owner haben volle Agent-/Shell-Kontrolle auf dem Server + seinen Workern (keine serverseitige Filesystem-Isolation). **WARNING im README:** „p2 is a prototype. It will be gone soon." — wird ersetzt, nicht dafür bauen.

### 3.3 `p3` — entfernt

Beim Pin vorhanden, jetzt **entfernt** (Nachfolger ist `p4`).

### 3.4 `chord` + `durable` (Packages, keine Apps)

- **chord** (`packages/chord`, 733 Dateien geändert): das Pluginsystem, auf dem `p2`/`p4` bauen.
- **durable** (`packages/durable`, 162 Dateien geändert): Persistenz/State-Layer für die server-basierten Apps.

## 4. Relevanz für `pi-rust`

- **Relevant:** die Kern-Änderungen in `packages/coding-agent` (116 src-Dateien + 7 neu) — `pi-rust` ist ein Rust-Port genau dieses Kerns. Die CHANGELOG-Punkte (Windows-Shell-Caching, Unicode-Pfade, `ModelRuntime.dispose()`, llama thinking levels) sind die Kandidaten für einen künftigen Abgleich.
- **Nicht relevant:** die neuen Apps `p2`/`p4` + `chord`/`durable` sind server-basierte Konzepte **außerhalb** des Kerns, den `pi-rust` portiert.

## 5. Sicherheits-relevante Änderungen (Upstream seit Pin)

Abgedeckt: CHANGELOG + alle **129** sicherheits-sensitiven Dateien + die Kern-Diffs. **Keine Hinweise darauf, dass der Upstream eine *neue* Schwachstelle eingeschleppt hat** — das Gesehene sind überwiegend *Fixes*. (Ein vollständiger Audit von 5458 Dateien war nicht leistbar.)

### A. Dependency-Sicherheits-Updates (Node-spezifisch)

| Paket | Wechsel | Advisory |
|---|---|---|
| `cross-spawn` | 7.0.6 → **7.1.2** | **GHSA-ghv9-86vm-4v8m** — *Command Injection* beim Spawnen von Batch-Dateien über `cmd.exe` (Windows). MCP-`command` mit eingebetteten Args (`"npx -y foo"`) wird jetzt als *ein* Befehl gequotet und schlägt fehl — Args müssen in `args`. |
| `undici` | → **8.12.4** | 6 GHSA-Advisories (GHSA-mqg3-3v4r-cm32, -7xg3-fphp-28hg, -5rm8-gv32-r954, -9v6h-8rgp-m69f, -3g9m-rv3r-w5w2, -r4pc-4jcp-7pqc). |

### B. Auth / Credential-Handling (Kern)

- **OAuth-Login-Verlust behoben** (#11692): kein Verlust beim Exit während eines Token-Refreshs nach `/new`/`/resume`/`/fork`/RPC `new_session`. `ModelRuntime.dispose()` wartet auf laufende Credential-Writes.
- `auth-storage.ts` (+7), `credential-print.ts` (±2); `/login`-Status für fehlgeschlagene `!command`-Keys (#12164).
- **ssh `BatchMode=yes`** (#8417/#13081): kein Passphrase-Prompt über der TUI beim Startup-Update-Check.

### C. Privilege-Escalation-Prävention (NEU — OSC 7577)

Der neue Program-Resume-Reporter (`program-resume-reporter.ts`, Spec [superlogical.com/rex](https://www.superlogical.com/rex/docs/build/program-resume)):

1. **Pi entfernt `OSC7577_TOKEN` aus der Umgebung jedes gestarteten Prozesses** — ein Kind kann den Resume-Command nicht ersetzen oder (wenn es mit *weniger* Rechten läuft) einen registrieren, der später mit den *vollen* Rechten läuft.
2. Der Resume-Command **wiederholt die Restriktions-/Ressourcen-Flags** (`--tools`, `--no-extensions`, `-e`, `--skill`, `--system-prompt` …), damit ein Terminal nicht mit mehr Zugriff als vorher resumes.
3. Reports werden mit `SHA-256(body‖token)` signiert (bewusst kein HMAC, damit Shell-Skripte mit `sha256sum` reporten können) — fremder Terminal-Output (`cat`/Logs/`ssh`) kann keine Commands registrieren.

### D. Input-Validation / Prozess-Isolation

- **MCP-OAuth-Callback-Server**: antwortet **400** statt zu werfen bei nicht-URL-Request-Targets.
- **git/npm-Ausgabe-Capture** (#11264): git/ssh können in interaktivem Mode nicht mehr prompten; ein Paket das Passwort/Passphrase braucht, scheitert mit Hint.
- **Project-Trust**: Trust-Prompt reportet `kind=permission` (OSC 7501).

### Relevanz für `pi-rust`

- **A:** Node-spezifisch (cross-spawn/undici) — `pi-rust` (Rust) nutzt beides nicht. Übertragbar ist nur das *Muster*: MCP-`command` mit eingebetteten Args unter Windows absichern.
- **B/C/D:** nur relevant, wenn `pi-rust` dieselben Flächen hat (OAuth-Refresh-beim-Exit, Program-Resume, MCP-Callback-Validation) — siehe Parity-Gap-Check.

---
*Assisted-by: qwen4-35b-a3b (low) via pi*
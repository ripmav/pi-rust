// WP-802: protocol-diff harness. Spawns upstream `dist/cli.js --mode rpc`
// and pi-rust `--mode rpc` against IDENTICAL mock OpenAI providers, feeds
// both the identical command script, and compares the normalized line
// streams (event type + recursive key structure).
// WP10/E5S3: extended with the new command surface (the rpc-commands.md
// v1.6.0 list minus the commands whose data is catalog- or id-dependent —
// set_model/cycle_model/fork/switch_session/new_session are covered by the
// RpcClient e2e instead). Documented v0 divergences (exceptions):
// - bash_execution_update: upstream streams the bash output; v0 runs bash
//   inline and the response carries the result (no update events).
// - compaction_start: upstream emits it at the start of a compact run;
//   v0's compact response carries the outcome (the event is not wired).
// - set_auto_retry/abort_retry: upstream sets the flag (success); v0 has
//   no agent-level retry and answers the typed error — command only.
// - get_state.model / get_available_models.models / get_commands: the
//   content is catalog- or environment-dependent (two catalogs; the pinned
//   upstream dist ships built-in extension commands) — the envelopes
//   compare, the payloads are erased.
// - get_messages/get_entries/get_tree: the session payload element shapes
//   are the two session formats (upstream records the system message +
//   model-change entries; pi-rust's v3 tree differs — session-format
//   parity is tracked by the session tests, not here) — the envelope +
//   the data key structure compare.
// - queue_update / compaction_start / compaction_end / bash_execution_update:
//   upstream events v0 does not emit (dropped symmetrically).
import http from "node:http";
import { spawn } from "node:child_process";
import os from "node:os";
import path from "node:path";
import fs from "node:fs";

const tmp = process.env.TMPDIR || os.tmpdir();

// ---------------------------------------------------------------- mock
const turn1 = [
	'data: {"choices":[{"delta":{"role":"assistant","tool_calls":[{"index":0,"id":"tc_1","type":"function","function":{"name":"bash","arguments":"{\\"command\\":\\"echo diff-hi\\"}"}}]}}]}',
	'data: {"choices":[{"delta":{},"finish_reason":"tool_calls"}]}',
	"data: [DONE]",
];
const turn2 = [
	'data: {"choices":[{"delta":{"role":"assistant","content":"done"}}]}',
	'data: {"choices":[{"delta":{},"finish_reason":"stop"}]}',
	"data: [DONE]",
];
// Stateless per request: select the turn from the request body (turn 2's
// conversation carries the tool result). Counting requests would desync
// when the two processes' requests interleave or a client retries.
const server = http.createServer((sreq, sres) => {
	// SSE frames are blank-line separated (the pinned upstream parser is
	// spec-strict; a single trailing newline merges the data lines).
	let body = "";
	sreq.on("data", (d) => (body += d));
	sreq.on("end", () => {
		const frames = /"role":\s*"tool"/.test(body) ? turn2 : turn1;
		sres.writeHead(200, { "content-type": "text/event-stream" });
		sres.end(frames.join("\n\n") + "\n\n");
	});
});
await new Promise((r) => server.listen(0, "127.0.0.1", r));
const base = `http://127.0.0.1:${server.address().port}`;

// ---------------------------------------------------------------- spawn one side
function side(name, bin, binArgs, extraEnv = {}) {
	const agentDir = path.join(tmp, `agent-${name}`);
	fs.mkdirSync(agentDir, { recursive: true });
	if (name === "up") {
		// The pinned upstream CLI has no OPENAI_BASE_URL hook: route its
		// built-in openai models at the mock through models.json.
		fs.writeFileSync(path.join(agentDir, "models.json"), JSON.stringify({
			providers: {
				openai: {
					baseUrl: base,
					apiKey: "e2e-key",
					// the built-in gpt-4o uses the Responses API; pin the
					// model definition to chat/completions (the mock shape)
					models: [{ id: "gpt-4o", api: "openai-completions" }],
				},
			},
		}));
	}
	const p = spawn(bin, binArgs, {
		cwd: tmp,
		env: { ...process.env, OPENAI_API_KEY: "e2e-key", OPENAI_BASE_URL: base, PI_RUST_BIN: process.env.PI_RUST_BIN, ...extraEnv },
		stdio: ["pipe", "pipe", "pipe"],
	});
	const state = { lines: [], stderr: "", done: false };
	let buf = "";
	p.stdout.on("data", (d) => {
		buf += d.toString();
		let i;
		while ((i = buf.indexOf("\n")) >= 0) {
			const line = buf.slice(0, i).replace(/\r$/, "");
			buf = buf.slice(i + 1);
			if (line.trim()) state.lines.push(line);
		}
	});
	p.stderr.on("data", (d) => (state.stderr += d.toString()));
	p.on("exit", () => (state.done = true));
	return { p, state, agentDir };
}

const common = ["--mode", "rpc", "--provider", "openai", "--model", "gpt-4o"];
const S = {
	// upstream: the agent dir is the PI_CODING_AGENT_DIR env (no --agent-dir flag)
	up: side("up", process.execPath, [process.env.UPSTREAM_CLI, ...common], {
		PI_CODING_AGENT_DIR: path.join(tmp, "agent-up"),
	}),
	// pi-rust: native binary, its own --agent-dir flag
	pi: side("pi", process.env.PI_RUST_BIN, [...common, "--agent-dir", path.join(tmp, "agent-pi")]),
};

for (const k of ["up", "pi"]) {
	S[k].p.stdin.write('{"id":"req_1","type":"prompt","message":"run it"}\n');
}

// ---------------------------------------------------------------- collect until agent_settled (or timeout)
async function collect(s, ms = 45000) {
	const t0 = Date.now();
	while (!s.state.lines.some((l) => { try { return JSON.parse(l).type === "agent_settled"; } catch { return false; } }) && Date.now() - t0 < ms) {
		await new Promise((r) => setTimeout(r, 100));
	}
	await new Promise((r) => setTimeout(r, 500)); // let the tail settle
	return s.state.lines;
}
const [upLines, piLines] = await Promise.all([collect(S.up), collect(S.pi)]);

// ---------------------------------------------------------------- WP10/E5S3: the extended command script
// The commands whose response shapes are stable across the two catalogs
// (and whose payloads do not need a dynamic id/path). Sent AFTER the
// prompt run settled; the last one (compact) doubles as the completion
// signal. `set_model`/`cycle_model`/`fork`/`switch_session`/`new_session`
// are catalog- or id-dependent — the RpcClient e2e covers them. `bash` is
// NOT here: upstream processes commands CONCURRENTLY (a slow bash response
// lands after the fast commands queued behind it), so its position in the
// line stream is not comparable — the RpcClient e2e covers its shape.
const EXTENDED = [
	{ type: "get_state" },
	{ type: "set_thinking_level", level: "high" },
	{ type: "cycle_thinking_level" },
	{ type: "get_available_thinking_levels" },
	{ type: "set_steering_mode", mode: "all" },
	{ type: "set_follow_up_mode", mode: "all" },
	{ type: "set_auto_compaction", enabled: false },
	{ type: "set_auto_compaction", enabled: true },
	{ type: "set_auto_retry", enabled: true },
	{ type: "abort_retry" },
	{ type: "get_available_models" },
	{ type: "get_messages" },
	{ type: "get_entries" },
	{ type: "get_tree" },
	{ type: "get_last_assistant_text" },
	{ type: "get_fork_messages" },
	{ type: "get_session_stats" },
	{ type: "export_html" },
	{ type: "get_commands" },
	{ type: "abort_bash" },
	{ type: "clear_queue" },
	{ type: "abort" },
	{ type: "compact" },
];
// One command at a time (each waits for both sides' response — the way a
// real client drives them): upstream processes commands CONCURRENTLY, so a
// bulk send lets slow responses (export_html) land out of order — the
// positional stream comparison needs the deterministic order.
async function sendAndWait(id, cmd) {
	for (const k of ["up", "pi"]) {
		S[k].p.stdin.write(JSON.stringify({ id, ...cmd }) + "\n");
	}
	const t0 = Date.now();
	while (Date.now() - t0 < 30000) {
		const answered = ["up", "pi"].every((k) =>
			S[k].state.lines.some((l) => {
				try {
					const v = JSON.parse(l);
					return v.type === "response" && v.id === id;
				} catch {
					return false;
				}
			}),
		);
		if (answered) break;
		await new Promise((r) => setTimeout(r, 50));
	}
	await new Promise((r) => setTimeout(r, 100)); // let any tail event land
}
for (let i = 0; i < EXTENDED.length; i++) {
	await sendAndWait("x_" + EXTENDED[i].type + "_" + i, EXTENDED[i]);
}

// ---------------------------------------------------------------- normalize
function keyShape(v) {
	if (Array.isArray(v)) {
		return v.length ? ["[", keyShape(v[0])] : ["[]"];
	}
	if (v && typeof v === "object") {
		return Object.keys(v)
			.sort()
			.map((k) => [k, keyShape(v[k])]);
	}
	return null; // value erased
}
function topKeys(v) {
	if (!v || typeof v !== "object" || Array.isArray(v)) return null;
	return JSON.stringify(Object.keys(v).sort());
}
function normalize(line) {
	const v = JSON.parse(line);
	// WP10/E5S3 documented v0 divergences — dropped symmetrically (the
	// lines only ever exist on the upstream side).
	if (v.type === "bash_execution_update") return null; // v0: no bash update events
	if (v.type === "compaction_start") return null; // v0: the response carries the outcome
	if (v.type === "compaction_end") return null; // v0: no compaction lifecycle events
	if (v.type === "queue_update") return null; // v0: no queue-introspection event
	if (v.type === "response") {
		// The retry commands: upstream succeeds, v0 answers the typed error
		// (no agent-level retry) — the capability gap, compared by command.
		if (v.command === "set_auto_retry" || v.command === "abort_retry") {
			return JSON.stringify({ response: { command: v.command } });
		}
		// The model objects are catalog-vintage dependent (see the header);
		// the rest of get_state compares as-is.
		if (v.command === "get_state" && v.data && typeof v.data === "object") {
			const d = { ...v.data };
			delete d.model;
			return JSON.stringify({
				response: { command: v.command, success: v.success, data: keyShape(d) },
			});
		}
		if (v.command === "get_available_models") {
			return JSON.stringify({ response: { command: v.command, success: v.success } });
		}
		// get_commands: the content is environment-dependent (the pinned
		// upstream dist ships built-in extension commands; pi-rust lists the
		// agent dir's extensions/templates/skills) — the envelope compares.
		if (v.command === "get_commands") {
			return JSON.stringify({ response: { command: v.command, success: v.success } });
		}
		// The session payload commands: the element shapes are the two
		// session formats (upstream records the system message + model-change
		// entries; pi-rust's v3 tree differs — session-format parity is
		// tracked by the session tests, not here). The response envelope +
		// the data key structure compare as-is.
		if (
			(v.command === "get_messages" ||
				v.command === "get_entries" ||
				v.command === "get_tree") &&
			v.data &&
			typeof v.data === "object"
		) {
			const d = { ...v.data };
			for (const k of ["messages", "entries", "tree"]) {
				if (k in d) d[k] = ["["];
			}
			return JSON.stringify({
				response: { command: v.command, success: v.success, data: keyShape(d) },
			});
		}
	}
	if (v.type === "message_start" || v.type === "message_end") {
		const m = v.message;
		if (m && m.role === "system") {
			// environment-dependent section keys (skills, docs) are not
			// compared — only the top-level message key structure
			return JSON.stringify({ message: topKeys(m) });
		}
	}
	if (v.type === "agent_end") {
		// The first run message is the environment-dependent system
		// message: compare its top-level keys only.
		const first = v.messages && v.messages[0];
		const firstShape = first && first.role === "system" ? topKeys(first) : keyShape(first);
		return JSON.stringify({
			messages: v.messages && v.messages.length ? ["[", firstShape] : ["[]"],
			willRetry: null,
		});
	}
	return JSON.stringify(keyShape(v));
}

const norm = (lines) =>
	lines
		.map((raw) => ({ raw, norm: normalize(raw) }))
		.filter((x) => x.norm !== null);
const a = norm(upLines);
const b = norm(piLines);

// ---------------------------------------------------------------- compare
const max = Math.max(a.length, b.length);
let diff = 0;
for (let i = 0; i < max; i++) {
	const an = a[i]?.norm ?? "<missing>";
	const bn = b[i]?.norm ?? "<missing>";
	if (an !== bn) {
		diff++;
		console.log(`DIFF @${i}`);
		console.log(`  up: ${(a[i]?.norm ?? "<missing>").slice(0, 220)}`);
		console.log(`  pi: ${(b[i]?.norm ?? "<missing>").slice(0, 220)}`);
	}
}
if (process.env.PRINT_LINES) {
	for (const [name, s] of [["upstream", S.up], ["pi-rust", S.pi]]) {
		console.log(`=== ${name} (${s.state.lines.length} lines) ===`);
		for (const l of s.state.lines) console.log(l.length > 200 ? l.slice(0, 200) + "…" : l);
	}
}
for (const [name, s] of [["upstream", S.up], ["pi-rust", S.pi]]) {
	if (s.state.stderr.trim()) console.log(`--- stderr ${name} ---\n${s.state.stderr}`);
}
S.up.p.kill("SIGTERM");
S.pi.p.kill("SIGTERM");
if (diff > 0) {
	console.log(`\n${diff} line(s) differ`);
	process.exit(1);
}
console.log(`protocol diff empty (${a.length} vs ${b.length} normalized lines)`);
process.exit(0);
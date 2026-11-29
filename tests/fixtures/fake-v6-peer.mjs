/**
 * WP-1207 test fixture: a fake v6 bridge peer (the protocol shape of a Rust
 * extension subprocess — NDJSON over stdio, ADR 0001). It is NOT an extension
 * (no loader, no discovery): it exists so the core's N-peer runtime can be
 * tested with subprocess peers without real extension discovery (WP-1208).
 *
 * Usage:
 *   node fake-v6-peer.mjs --name <id> [--tool <name>] [--tool-output <text>]
 *     [--events <csv>] [--block] [--touch] [--flag <name:type:default>]
 *     [--die-after-init <code>]
 *
 * --tool             register one tool in `ready.tools` (repeated flag = more)
 * --tool-output      the text result of `extension_tool_call` for our tools
 * --events           subscribed events (default: the decision events)
 * --block            answer `tool_call` with { result: { block: true } }
 * --touch            answer `tool_call` with input + `<name>-touched: true`
 * --flag             register a flag in `ready.flags` (repeated flag = more)
 * --die-after-init   answer `init`, then exit <code> before `ready` (a
 *                    mid-handshake death — the pre-Running exit-code edge)
 *
 * `session_shutdown` (or stdin EOF) exits 0. All logs go to stderr.
 */
import readline from "node:readline";

const args = process.argv.slice(2);
const opt = (flag) => {
	const i = args.indexOf(flag);
	return i >= 0 ? args[i + 1] : undefined;
};
const flag = (f) => args.includes(f);
const name = opt("--name") ?? "peer";
const tools = [];
for (let i = 0; i < args.length; i++) {
	if (args[i] === "--tool") {
		const t = args[++i];
		if (t) tools.push(t);
	}
}
const toolOutput = opt("--tool-output") ?? `${name} says hi`;
const events = (opt("--events") ??
	"tool_call,tool_result,context_with_system,input,before_agent_start")
	.split(",")
	.map((s) => s.trim())
	.filter(Boolean);
const block = flag("--block");
const touch = flag("--touch");
const dieAfterInit =
opt("--die-after-init") !== undefined ? Number(opt("--die-after-init")) : null;
const flags = [];
for (let i = 0; i < args.length; i++) {
	if (args[i] === "--flag") {
		const f = args[++i];
		if (!f) continue;
		const [fn, type, raw] = f.split(":");
		const def =
			type === "boolean" ? raw === "true" : type === "number" ? Number(raw) : raw;
		flags.push({ name: fn, type, default: def, extensionPath: name });
	}
}

const send = (obj) => process.stdout.write(`${JSON.stringify(obj)}\n`);

let shutdown = false;
for await (const raw of readline.createInterface({ input: process.stdin })) {
	const line = raw.trim();
	if (!line) continue;
	let msg;
	try {
		msg = JSON.parse(line);
	} catch {
		console.error(`[fake-v6-peer ${name}] unreadable line: ${line.slice(0, 80)}`);
		continue;
	}
	const id = msg.id;
	const type = msg.type;
	console.error(`[fake-v6-peer ${name}] <- ${type}${id ? ` (${id})` : ""}`);
	const respond = (command, data, error) =>
		error === undefined
			? send({ id, type: "response", command, success: true, ...(data === null ? {} : { data }) })
			: send({ id, type: "response", command, success: false, error });

	switch (type) {
		case "init": {
			respond("init", { apiVersion: 0 });
			if (dieAfterInit !== null) {
				// Flush the init response, then exit <code> before `ready`
				// (a direct process.exit would truncate the unflushed pipe
				// write and the core would see a silent death, not a
				// mid-handshake one).
				process.stdout.write("", () => {
					console.error(
						`[fake-v6-peer ${name}] --die-after-init; exiting ${dieAfterInit} before ready`
					);
					process.exit(dieAfterInit);
				});
				break;
			}
			send({
				type: "ready",
				protocolVersion: 6,
				apiVersion: 0,
				extensions: [{ path: name }],
				errors: [],
				tools: tools.map((t) => ({
					name: t,
					description: `fake v6 peer tool ${t}`,
					parameters: { type: "object", properties: {} },
				})),
				activeTools: [...tools],
				commands: [],
				shortcuts: [],
				flags,
				providers: [],
				events,
			});
			break;
		}
		case "tool_call": {
			const input = msg.event?.input ?? {};
			if (block) {
				respond("tool_call", { result: { block: true, reason: `blocked by ${name}` } });
			} else if (touch) {
				respond("tool_call", { result: null, input: { ...input, [`${name}-touched`]: true } });
			} else {
				respond("tool_call", { result: null, input });
			}
			break;
		}
		case "tool_result":
			respond("tool_result", null);
			break;
		case "context_with_system":
			// identity: the conversation threads through unchanged
			respond("context_with_system", msg.event?.messages ?? null);
			break;
		case "input":
			respond("input", { action: "continue" });
			break;
		case "before_agent_start":
			respond("before_agent_start", null);
			break;
		case "user_bash":
		case "session_before_compact":
			respond(type, null);
			break;
		case "command":
			respond("command", null);
			break;
		case "shortcut":
			respond("shortcut", null);
			break;
		case "extension_tool_call": {
			if (tools.includes(msg.toolName)) {
				respond("extension_tool_call", {
					content: [{ type: "text", text: toolOutput }],
					details: {},
				});
			} else {
				respond("extension_tool_call", undefined, `Unknown extension tool: ${msg.toolName}`);
			}
			break;
		}
		case "provider_stream":
			respond("provider_stream", undefined, "no provider registered");
			break;
		case "session_shutdown":
			shutdown = true;
			break;
		default:
			// F&F events: subscribed or not, a healthy peer just ignores them.
			break;
	}
	if (shutdown) {
		console.error(`[fake-v6-peer ${name}] session_shutdown; exiting 0`);
		process.exit(0);
	}
}
console.error(`[fake-v6-peer ${name}] stdin closed; exiting 0`);
process.exit(0);

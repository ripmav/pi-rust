#!/usr/bin/env node
/**
 * WP-702 e2e fixture: a minimal MCP server (protocol 2025-03-26) over stdio —
 * NDJSON JSON-RPC 2.0, just enough of the surface for the upstream
 * @earendil-works/pi-mcp client (initialize, tools/list, tools/call, ping).
 *
 * Tools: `echo` (returns its input) and `counter` (process-local counter).
 *
 * `--die-after-first-call`: exit(0) right after the first successful
 * tools/call — pins the upstream crash semantics (no auto-restart; the next
 * call reconnects lazily and gets a fresh process).
 *
 * `--spawn-log <path>`: append one line per process start — the e2e counts
 * spawns to pin that a configured server is connected exactly once (E3S3:
 * the core owns the connection; a live sidecar must not double-connect).
 *
 * Bug round 1 (WP6): `--tools-only` — advertise no `resources` capability
 * (the tools-only half of the list_mcp_resources deadlock repro); `--id-log
 * <path>` — append `<method> <id>` for every JSON-RPC request received (the
 * serve-loop id-continuation test reads the sequence).
 *
 * Bug round 2 (WP6): `--paginate-resources` — answer `resources/list` with
 * three spec-compliant pages via `nextCursor` (the paginated-handshake half
 * of the id-continuation test: the counter must advance per page spent).
 *
 * E5S9: the server advertises the `resources` capability (two resources +
 * one template + `resources/read`) and sends `notifications/message` at the
 * initialize and tools/call lifecycle points — the core appends them to the
 * agent dir's mcp.log (upstream extensions/mcp/log.ts).
 */
import process from "node:process";
import { appendFileSync } from "node:fs";

const dieAfterFirstCall = process.argv.includes("--die-after-first-call");
const spawnLogIdx = process.argv.indexOf("--spawn-log");
if (spawnLogIdx !== -1) appendFileSync(process.argv[spawnLogIdx + 1], `spawn ${process.pid}\n`);
const toolsOnly = process.argv.includes("--tools-only");
const paginateResources = process.argv.includes("--paginate-resources");
const idLogIdx = process.argv.indexOf("--id-log");
const idLogPath = idLogIdx !== -1 ? process.argv[idLogIdx + 1] : null;
let counter = 0;
let calls = 0;

const TOOLS = [
	{
		name: "echo",
		description: "Returns the input text prefixed with echo:",
		inputSchema: { type: "object", properties: { text: { type: "string" } }, required: ["text"] },
	},
	{
		name: "counter",
		description: "Increments and returns the process-local counter",
		inputSchema: { type: "object", properties: {} },
	},
];

// E5S9: the resource surface (two resources + one template; read returns
// text contents — the fixture has no binary resource to serve).
const RESOURCES = [
	{
		uri: "file://notes/readme.md",
		name: "readme",
		title: "Fixture readme",
		description: "The fixture server's readme",
		mimeType: "text/markdown",
		_meta: { "internal": true },
	},
	{
		uri: "file://notes/todo.txt",
		name: "todo",
		mimeType: "text/plain",
	},
];
const RESOURCE_TEMPLATES = [
	{
		uriTemplate: "file://notes/{path}",
		name: "note",
		title: "Fixture note",
		description: "A fixture note by path",
		mimeType: "text/plain",
	},
];
const RESOURCE_TEXT = {
	"file://notes/readme.md": "# Fixture notes\n\nE5S9 resource fixture text.",
	"file://notes/todo.txt": "- buy milk",
};

function send(obj) {
	process.stdout.write(JSON.stringify(obj) + "\n");
}

function handleMessage(msg) {
	if (idLogPath !== null && msg.id !== undefined) {
		appendFileSync(idLogPath, `${msg.method} ${msg.id}\n`);
	}
	if (msg.method === "initialize") {
		send({
			jsonrpc: "2.0",
			id: msg.id,
			result: {
				protocolVersion: "2025-03-26",
				capabilities: toolsOnly
					? { tools: { listChanged: false } }
					: { tools: { listChanged: false }, resources: { listChanged: false } },
				serverInfo: { name: "pi-rust-mcp-fixture", version: "1.0.0" },
				instructions: "Fixture MCP server for pi-rust e2e tests",
			},
		});
		// E5S9: the initialize lifecycle log line (the core appends server
		// notifications/message lines to the agent dir's mcp.log).
		send({ jsonrpc: "2.0", method: "notifications/message", params: { level: "info", logger: "fixture", data: "initialized" } });
		return;
	}
	if (msg.method === "resources/list") {
		const cursor = msg.params?.cursor;
		if (paginateResources) {
			// Bug round 2: three pages (ids spent: 3, 4, 5 in the id-seam test).
			if (cursor === undefined) {
				send({ jsonrpc: "2.0", id: msg.id, result: { resources: RESOURCES.slice(0, 1), nextCursor: "p2" } });
				return;
			}
			if (cursor === "p2") {
				send({ jsonrpc: "2.0", id: msg.id, result: { resources: RESOURCES.slice(1), nextCursor: "p3" } });
				return;
			}
			send({ jsonrpc: "2.0", id: msg.id, result: { resources: [] } });
			return;
		}
		send({ jsonrpc: "2.0", id: msg.id, result: { resources: RESOURCES } });
		return;
	}
	if (msg.method === "resources/templates/list") {
		send({ jsonrpc: "2.0", id: msg.id, result: { resourceTemplates: RESOURCE_TEMPLATES } });
		return;
	}
	if (msg.method === "resources/read") {
		const uri = msg.params?.uri;
		const text = RESOURCE_TEXT[uri];
		if (text === undefined) {
			send({ jsonrpc: "2.0", id: msg.id, error: { code: -32602, message: `Unknown resource: ${uri}` } });
			return;
		}
		send({ jsonrpc: "2.0", id: msg.id, result: { contents: [{ uri, mimeType: "text/plain", text }] } });
		send({ jsonrpc: "2.0", method: "notifications/message", params: { level: "info", data: `read ${uri}` } });
		return;
	}
	if (msg.method === "notifications/initialized") return; // notification: no response
	if (msg.id === undefined) return; // any other notification
	if (msg.method === "ping") {
		send({ jsonrpc: "2.0", id: msg.id, result: {} });
		return;
	}
	if (msg.method === "tools/list") {
		send({ jsonrpc: "2.0", id: msg.id, result: { tools: TOOLS } });
		return;
	}
	if (msg.method === "tools/call") {
		const { name, arguments: args = {} } = msg.params ?? {};
		if (name === "echo") {
			const text = typeof args.text === "string" ? args.text : "";
			send({ jsonrpc: "2.0", id: msg.id, result: { content: [{ type: "text", text: `echo:${text}` }], structuredContent: { echo: text }, isError: false } });
		} else if (name === "counter") {
			counter += 1;
			send({ jsonrpc: "2.0", id: msg.id, result: { content: [{ type: "text", text: `count:${counter}` }], structuredContent: { count: counter }, isError: false } });
		} else {
			send({ jsonrpc: "2.0", id: msg.id, error: { code: -32602, message: `Unknown tool: ${name}` } });
			return;
		}
		// E5S9: the tools/call lifecycle log line.
		send({ jsonrpc: "2.0", method: "notifications/message", params: { level: "info", data: `handled call ${name}` } });
		calls += 1;
		if (dieAfterFirstCall && calls >= 1) {
			// Flush the answer, then die: the client observes the transport drop.
			process.stdout.write("", () => process.exit(0));
		}
		return;
	}
	send({ jsonrpc: "2.0", id: msg.id, error: { code: -32601, message: `Method not found: ${msg.method}` } });
}

let buf = "";
process.stdin.setEncoding("utf8");
process.stdin.on("data", (chunk) => {
	buf += chunk;
	let i;
	while ((i = buf.indexOf("\n")) !== -1) {
		const line = buf.slice(0, i).replace(/\r$/, "");
		buf = buf.slice(i + 1);
		if (!line.trim()) continue;
		let msg;
		try {
			msg = JSON.parse(line);
		} catch {
			continue;
		}
		handleMessage(msg);
	}
});
process.stdin.on("end", () => process.exit(0));

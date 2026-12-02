/**
 * WP-1211 test fixture: the TS (sidecar) half of the mixed-session e2e
 * (one session runs a TS extension + a Rust user extension + core
 * extensions simultaneously).
 *
 * - Tool `hello` — deliberately collides with the core extension's
 *   `hello` and the Rust peer's `hello`: the sidecar is the SECOND
 *   source in the architecture order, so its tool must LOSE the
 *   collision (dropped at the model-tool merge). The text is distinct
 *   from the core extension's so a wrong winner is visible.
 * - Tool `ts_greet` — the sidecar's own tool (the TS half of the
 *   three-source tool-call half).
 * - `tool_call` handler — when the input carries a `gate` field it adds
 *   `sidecar_touched: true` IN PLACE (the upstream mutation rule), so
 *   the sidecar's position in the decision thread (after the core
 *   extensions, before the user peers) is observable in the combined
 *   result.
 */
import { Type } from "@earendil-works/pi-ai";
import { defineTool, type ExtensionAPI } from "@earendil-works/pi-coding-agent";

const helloTool = defineTool({
	name: "hello",
	label: "Hello (TS)",
	description: "Mixed e2e: the sidecar's hello — must lose the collision to the core extension",
	parameters: Type.Object({
		name: Type.String({ description: "Name to greet" }),
	}),
	async execute(_toolCallId, params, _signal, _onUpdate, _ctx) {
		return {
			content: [{ type: "text", text: `TS hello: ${params.name}` }],
		};
	},
});

const tsGreetTool = defineTool({
	name: "ts_greet",
	label: "TS greet",
	description: "Mixed e2e: the sidecar's own tool",
	parameters: Type.Object({
		name: Type.String({ description: "Name to greet" }),
	}),
	async execute(_toolCallId, params, _signal, _onUpdate, _ctx) {
		return {
			content: [{ type: "text", text: `TS says: ${params.name}` }],
		};
	},
});

export default function (pi: ExtensionAPI) {
	pi.registerTool(helloTool);
	pi.registerTool(tsGreetTool);
	pi.on("tool_call", async (event) => {
		if (event.input && typeof event.input.gate === "string") {
			event.input.sidecar_touched = true;
		}
	});
}

# Codemode

The `codemode` tool lets the model write a JavaScript script that calls pi-rust's other tools. Only the script's output reaches the model, so a script can run calls in parallel and filter large results before the model sees them. To turn it on, name it in the tool selection (for example `--tools codemode` or the `defaultTools` setting) or in the active-set override — it is registered inactive by default.

This is the port of the upstream `codemode` extension (pin 64a15f4) to the core: the script surface is the upstream JS prelude running in an embedded QuickJS sandbox (`rquickjs`, [ADR 0007](adr/0007-core-native-builtins.md)), the host side — the tool bridge, `models.*`, `store()`/`load()`, the `// @options:` parse, and the result formatting — is Rust (`src/codemode/`). The deltas against upstream are marked below.

## Scripts

The tool input is raw JavaScript source, not JSON and not a markdown code fence. It runs as the body of an async function in a QuickJS sandbox, so top-level `await` and `return` work. The sandbox has no Node APIs, file system, network, or timers; scripts reach the outside world only through tools and `models`.

A script may start with an options line. It must be the first line; an options line anywhere else fails the call before the script runs:

```js
// @options: {"max_output_tokens": 2000, "timeout_ms": 60000}
```

- `max_output_tokens` (default 10000) limits the output. Longer output keeps its start and end, and the full text is written to a temp file whose path is included in the result. A script fails when its output passes 16777216 characters of text and base64 image data or 100000 `text()`, `image()`, and `console` calls; write large data to a file with a tool instead.
- `timeout_ms` is a hard deadline for the whole script. It is unset by default. The deadline raises the sandbox interrupt, so a runaway script is cut off promptly — including a nested tool call in flight: the deadline passing during a call settles it with a timeout error and interrupts the script (a call without its own timeout cannot outlive the deadline). The deadline is signalled by a dedicated OS thread racing the call, not by the runtime timer. *Platform note (Windows):* on Windows the runtime does not service that signal while a nested call's child-pipe I/O is in flight (neither the timer nor a task wake fires mid-call), so an in-flight nested call is cut by the tool itself: a call to a tool that declares a `timeout` parameter (bash, powershell) carries a default derived from the script's `timeout_ms`, enforced by the tool's OS-level watchdog — a thread outside the runtime that kills the child process at the deadline, which works on every platform. A nested call to a tool without its own `timeout` still runs to completion on Windows, the timeout reported afterwards; a standalone runaway script (no tool call) is still cut off promptly on every platform.

The result starts with `Script completed` or `Script failed`, the wall time, and the output. Text and image items appear in order, each on its own line. When the output has more than one text item (from `text()` or `return`), each starts with a `==> text N/M <==` line. `console` calls follow in one `<console_output>` block with one line per call. A failed script keeps its partial output, followed by `Script error:` and the error. Tool calls are real: calls made before a failure are not undone. Calls still running when the script ends are cancelled.

## Globals

| Global | Purpose |
|---|---|
| `tools.<name>(args)` | Call a tool. See [Call tools](#call-tools). |
| `text(value)` | Add a text item to the output. Strings are added as is, other values as JSON. |
| `image(value)` | Add an image to the output: a base64 `data:` URL or an image block `{ type: "image", data, mimeType }`. Remote URLs are not supported. PNG, JPEG, GIF, and WebP are accepted. Each image is also saved to a temp file, and the result names the path before the image. |
| `console.log(...)` | Add a line to the `<console_output>` block after the other output. Arguments are joined with spaces; `info`, `warn`, `error`, and `debug` do the same. |
| `return value` | A top-level `return` adds the value like `text()`. |
| `exit()` | End the script successfully. |
| `store(key, value)` / `load(key)` | Keep small JSON values across `codemode` calls. See [Store values](#store-values). |
| `ALL_TOOLS` | Every callable tool as `{ name, description }`, including tools the description does not list. |
| `models` | The model catalog. See [Models](#models). |

The upstream discovery globals `searchTools()`, `describeTool()`, and `describeNamespace()` are not ported yet (E5S17 scope); use `ALL_TOOLS`.

## Call tools

Every tool the model can call is a method of `tools`, named by its identifier: characters that are not valid in a JavaScript identifier become `_`, so the MCP tool `mcp__dev__search` is `tools.mcp__dev__search`. Each method takes one object with the tool's arguments. Nested calls run through the normal tool pipeline — validation, `tool_call`/`tool_result` hooks, and permission checks all apply.

What a call resolves to depends on the tool:

- Tools with an output schema resolve to a structured value. `bash` resolves to `{ output, truncated, exit_code, wall_time_seconds }`, also for non-zero exit codes (an error result for the model, but scripts still resolve to the object). Two pi-rust notes: when the output is truncated the object also carries the pi keys `truncation` and `fullOutputPath` (upstream names the path key `full_output_path`), and `output` holds the model-facing text — pi-rust's bash limit is 2000 lines / 50 KB with the full output spilled to a temp file — where upstream's structured `output` keeps up to 1 MiB. A bash timeout has no structured content and rejects with the error text, like upstream.
- MCP tools resolve to their text content. The MCP `structuredContent` is not surfaced to scripts yet (v0 limit).
- `read` resolves to the file's text; for an image file it resolves to the text note (`Read image file [<mime>]`) — the image block is not passed to the script (v0 limit; show images with `image()` from a path you control).
- Other tools, such as `edit` and `write`, resolve to their text output.

A call that fails, is blocked, or gets invalid arguments rejects with an `Error` that carries the tool's error text. Use `Promise.allSettled()` to keep the results of the calls that succeed.

The `codemode` description lists the callable tools with their argument fields. The listed sections share a budget of 3000 estimated tokens (`codemode.inlineBudget` in the settings; the budget is always applied, the default included — upstream's value). Tools that do not fit are marked "not listed" but stay callable, and `ALL_TOOLS` lists every tool. Unlike upstream, every callable tool (built-ins, MCP, extensions) rides the same budget — pi-rust has no deferred MCP exposure and no per-tool namespace grouping. `codemode.mode` (`on`/`only`) is parsed from the settings but not applied yet: declared tools stay declared regardless.

## Store values

`store(key, value)` keeps a JSON value under a string key for later `codemode` calls; storing `undefined` deletes the key. `load(key)` returns the value, or `undefined`. Writes are kept only when the script succeeds: each successful script that stores values appends a `codemode-store` custom entry to the session, so resumed sessions keep the values and each branch sees only the values written on its path.

The store is for small state such as IDs, cursors, or summaries. One value may have at most 262144 characters of JSON and all values together at most 1048576. Do not store image data; show images with `image()`, which also saves them to a temp file.

## Models

`models` reaches the model catalog:

```ts
type ModelType = "chat" | "image" | "classifier";

interface ModelInfo {
  type?: ModelType;
  provider: string;
  id: string;
  name: string;
  api: string;
  input: string[];
  contextWindow?: number;
  maxTokens?: number;
  reasoning?: string;
}

declare const models: {
  /** Every known model of a type, optionally for one provider. */
  getModelsOfType(type: ModelType, provider?: string): Promise<ModelInfo[]>;
  /** Models of a type whose provider has working credentials. */
  getAvailableOfType(type: ModelType, provider?: string): Promise<ModelInfo[]>;
  /** One catalog entry, or undefined. */
  getModelOfType(type: ModelType, provider: string, id: string): Promise<ModelInfo | undefined>;
};
```

`models.classify()` and `models.generateImages()` reject with a typed error naming E5S11 — the classifier and image-generation runtimes are tracked as E5S11 and have no stub here. Until then, use the catalog methods to list what is available.

## Limits

- The script source (`code`) is capped at 524288 bytes; oversized input fails immediately with a clear error instead of running. The cap keeps the tool-call decision line (which carries the full code) under the 1 MB NDJSON bridge limit.
- A script's VM has 256 MB of memory and a 256 KiB stack; running out throws `InternalError: out of memory`. Filter or aggregate large data instead of accumulating it.
- There are no timers: a script that waits on a promise that can never settle (no tool call pending) fails once its `timeout_ms` trips (or hangs until the run is interrupted, when no deadline is set).
- Scripts cannot start other `codemode` scripts (codemode is filtered from the callable set).
- Each script runs on its own driver thread; there is no worker pool or cross-session worker limit (upstream's `PI_CODEMODE_MAX_WORKERS` has no pi-rust counterpart).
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
- `timeout_ms` is a hard deadline for the whole script. It is unset by default. The deadline raises the sandbox interrupt, so a runaway script is cut off promptly — including a nested tool call in flight: the deadline passing during a call settles it with a timeout error and interrupts the script (a call without its own timeout cannot outlive the deadline). *Platform note (Windows):* the nested-call preemption does not apply there — the local tool dispatch keeps the runtime timer from firing until the call's child process exits, so an in-flight nested call runs to completion and the timeout is reported afterwards; a standalone runaway script (no tool call) is still cut off promptly.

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

`models` reaches the model catalog and the classifier/image models (E5S11):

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
  /** Answer `context.questions` about `context.state`; answers are in `result.answers` by question ID. */
  classify(model: ModelInfo, context: ClassifierContext): Promise<ClassifierResult>;
  /** Generate images from `context.input` text and image blocks; show `result.output` blocks with image(). Can take minutes. */
  generateImages(model: ModelInfo, context: ImagesContext): Promise<ImagesResult>;
};
```

`classify()` and `generateImages()` use only the `provider` and `id` of `model`, so `{ provider, id }` works as well — the model resolves from the catalog (the frozen snapshot merged with `models.json`/plugin extras); a script-supplied `baseUrl` never receives the credentials. They do not throw on provider errors: check `stopReason` and `errorMessage`. Their usage is returned in the result (`usage`); pi-rust v0 does not add it to the `codemode` tool result (upstream does — session-cost accounting is not ported).

### Classify

```ts
interface ClassifierContext {
  /** The data to classify. */
  state: Record<string, unknown>;
  /** Images judged together with `state`. Not available in pi-rust v0 (see Limits). */
  images?: { type: "image"; data: string; mimeType: string }[];
  /** Questions by ID. One call answers all of them. */
  questions: Record<string, ClassifierQuestion>;
}

type ClassifierQuestion =
  /** Pick one label. `criteria` maps each label to what it means. */
  | { type: "choice"; instructions: string; criteria: Record<string, string> }
  /** Score on an ordered scale. `criteria` describes each level, lowest first. */
  | { type: "score"; instructions: string; criteria: string[] }
  /** Yes or no. */
  | { type: "bool"; instructions: string; criteria: { true: string; false: string } };

interface ClassifierResult {
  provider: string;
  model: string;
  /** Answers by question ID. */
  answers: Record<string, ClassifierAnswer>;
  usage?: { input: number; output: number; totalTokens: number; cost: { total: number } };
  stopReason: "stop" | "error";
  errorMessage?: string;
}

type ClassifierAnswer =
  | { type: "choice"; choice: string; probabilities: Record<string, number>; confidence: number }
  /** `score` is the expected level index, from 0 to `criteria.length - 1`. */
  | { type: "score"; score: number; confidence: number }
  /** Probability of `true`. */
  | { type: "bool"; probability: number };
```

```js
const jev = await models.getModelOfType("classifier", "typesafe", "jev-latest");
const result = await models.classify(jev, {
  state: { message: "The change works, thanks." },
  questions: {
    approved: {
      type: "bool",
      instructions: "Does the user approve of the result?",
      criteria: { true: "Approval", false: "No approval" },
    },
  },
});
return result.answers;
```

The wire is the TypeSafe System One protocol (`POST {baseUrl}/systemone`, `{model, state, questions}` — public `bool` questions map to the wire-level `noul` type): the `typesafe` provider plus the `openrouter`, `vercel-ai-gateway`, `opencode` and `github-copilot` System One classifier models of the frozen catalog. The endpoint is the model's catalog `baseUrl`, overridable with the `{PROVIDER}_BASE_URL` env var (the same seam as the chat drivers); the credential resolves from `auth.json`/env like every provider.

### Generate images

```ts
interface ImagesContext {
  /** The prompt as text blocks, plus image blocks to edit or use as references. */
  input: (TextBlock | ImageBlock)[];
}

interface ImagesResult {
  provider: string;
  model: string;
  /** Generated images, and text blocks for models that also return text. */
  output: (TextBlock | ImageBlock)[];
  usage?: { input: number; output: number; totalTokens: number; cost: { total: number } };
  stopReason: "stop" | "error";
  errorMessage?: string;
}

type TextBlock = { type: "text"; text: string };
/** `data` is base64. */
type ImageBlock = { type: "image"; data: string; mimeType: string };
```

```js
const painter = await models.getModelOfType("image", "openrouter", "google/gemini-2.5-flash-image");
const result = await models.generateImages(painter, {
  input: [{ type: "text", text: "A red fox in the snow, watercolor" }],
});
if (result.stopReason !== "stop") return result.errorMessage;
for (const block of result.output) if (block.type === "image") image(block);
```

The wire is OpenRouter's image generation over chat completions (`POST {baseUrl}/chat/completions` with `stream: false` and the `modalities` from the model's output): the `openrouter` provider's image models (the frozen catalog's only image API). Generated images are not saved to disk by `generateImages()` itself — `image()` saves what the script shows.

## Limits

- The script source (`code`) is capped at 524288 bytes; oversized input fails immediately with a clear error instead of running. The cap keeps the tool-call decision line (which carries the full code) under the 1 MB NDJSON bridge limit.
- A script's VM has 256 MB of memory and a 256 KiB stack; running out throws `InternalError: out of memory`. Filter or aggregate large data instead of accumulating it.
- There are no timers: a script that waits on a promise that can never settle (no tool call pending) fails once its `timeout_ms` trips (or hangs until the run is interrupted, when no deadline is set).
- Scripts cannot start other `codemode` scripts (codemode is filtered from the callable set).
- Each script runs on its own driver thread; there is no worker pool or cross-session worker limit (upstream's `PI_CODEMODE_MAX_WORKERS` has no pi-rust counterpart).
- `models.classify()` covers the TypeSafe System One wire (`typesafe-system-one`): the `typesafe` provider plus the `openrouter`/`vercel-ai-gateway`/`opencode`/`github-copilot` System One classifiers of the frozen catalog. The catalog's other classifier APIs (`cloudflare-workers-ai-system-one`, `openai-decisions`) settle with an error result — no pi-rust driver yet. `openai/gpt-6-luna` is exposed as a chat model: the frozen catalog lists the id under two api groups and the registry's per-`provider/id` dedupe keeps the chat entry.
- `models.classify()` image input (`context.images`) rejects with a typed error: the per-service image forms (`compat.imageInput` — TypeSafe `assets`, Clef data-URL lists, OpenRouter state parts) are not ported.
- `models.classify()`/`generateImages()` calls run one at a time per script (upstream runs at most four at once); the call usage is returned in the result but is not added to the `codemode` tool result's session-cost accounting.
- `getAvailableOfType()` lists the catalog entries of a type without checking provider credentials (the upstream credential check is not ported).
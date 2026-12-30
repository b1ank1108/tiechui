# Programmatic tool calls

The module adds `run_code` and is enabled by default; set `[modules] ptc = false` to remove it. It leaves the other tool definitions visible and appends TypeScript call signatures (`ALL_TOOLS`) for visible programmatic tools to the `run_code` description. Deferred tools stay hidden from the signature block until discovered through `tool_search`.

`code` is an async JavaScript function body (up to 64 KiB UTF-8). `description` optionally supplies the activity title. `timeout` optionally limits wall-clock time to 1–3600 seconds. Return a string or JSON value; `console.log` captures additional text.

```javascript
const paths = ["src/a.rs", "src/b.rs"];
return await Promise.all(paths.map(async path => {
  const text = await tools.read({path});
  return {path, todos: text.split("\n").filter(line => line.includes("TODO"))};
}));
```

File, search, shell, and MCP tools are callable by their real names, including deferred MCP tools. Each call uses the host's validation, permissions, hooks, scheduler, and settlement. Non-MCP tools and plain-text MCP responses resolve to strings. Successful MCP responses that include `structuredContent` (including explicit `null`) resolve directly to JavaScript values; when `content` contains only a single text block whose raw JSON matches `structuredContent` under exact decimal comparison, the duplicate text copy is omitted, while non-equivalent `content` and any `PostToolUse` hook context blocks are preserved alongside `structuredContent`. Structured MCP results containing integers outside JavaScript's safe integer range (`-(2^53 - 1)` to `2^53 - 1`) reject explicitly rather than losing precision. Errors reject with an `Error` carrying a `tool` property; caught failures still appear in the final summary. Control tools and other tools without programmatic support are rejected.

Each run uses a fresh QuickJS runtime on a dedicated thread, with a 64 MiB heap, 1 MiB JS stack and 30 seconds of JavaScript execution time. Waiting for tools or approval does not consume that time budget. There is no filesystem, network, module loader, `require`, or timer API. `rquickjs` embeds the engine without an external runtime; building its C sources requires a C compiler.

Programs can persist JSON values across `run_code` calls in the same session with `store(key, value)`, `load(key)`, `storeKeys()`, and `storeDelete(key)`. Entries live in `$TIECHUI_HOME/state/ptc/<session_id>/store.jsonl` (directories `0700`, files `0600`, serialized across processes by `state/ptc/.lock`, and bound to the host-confirmed session file path via a leading `owner` record) with caps of 256 bytes per key, 2 MiB per value, and 8 MiB per session. Writes flush the data file (`sync_data` on append, `sync_all` on compaction); Unix also syncs the session directory when creating or replacing `store.jsonl`, while Windows syncs data files only. Sessions are isolated from one another, and trashing a session validates ownership and removes only claimed store files (skipping symlinked session paths).

After a compaction checkpoint, `PtcModule` implements `Compactor::restore` to persist a budgeted summary of the current session's live stored keys (key names, JSON value types, entry count, and total byte size—never value bodies) as a single `RestoredContext` entry (`source: "ptc"`, `key: "session_store"`). Restore reads the store read-only without creating directories or `.lock`, enforces session ownership and private-filesystem checks, and emits nothing when the store is absent or empty or when PTC is disabled.

At most 200 child calls are accepted, with four in flight; the host serializes writes and other exclusive calls. Child text is limited to 1 MiB, including image placeholders; an oversized result reports that execution already happened. Within a single `run_code` invocation, consecutive `shell_output` reads for the same active shell task whose state and cursor do not advance trip on the third no-progress read with a `TASK_POLLING_NO_PROGRESS` error (recorded as a failed child call in `ProgramRun`) instructing the program to exit and wait for the completion notification; progress, terminal states, and distinct task IDs are tracked independently. Console capture is limited to 16 KiB. Final output uses the shared output truncation and full-output file mechanism. `ProgramRun` details retain child identities, bounded argument strings, states and errors for live display and replay.

Cancellation, timeout, resource exhaustion and program completion cancel remaining calls and wait for settlement. Completed side effects remain in place, and persisted programs are never rerun on recovery.

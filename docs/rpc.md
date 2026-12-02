# `rpi` JSON-RPC 2.0 Protocol (`--mode rpc`)

`rpi --mode rpc` runs a machine-facing JSON-RPC 2.0 server over newline-delimited JSON (JSONL) on `stdin` and `stdout`, designed for editor extensions, IDE sidecars, and multi-agent orchestrators.

Each request, response, or notification is a single JSON object terminated by `\n`.

---

## Lifecycle

```text
Client                          rpi --mode rpc
  │ ── initialize ───────────────▶ │
  │ ◀─ result (capabilities) ───── │
  │ ── session/start ────────────▶ │
  │ ◀─ result (sessionId) ──────── │
  │ ── turn/start ───────────────▶ │
  │ ◀─ result (turnId) ─────────── │
  │ ◀─ event: turn.started ─────── │
  │ ◀─ event: text.delta ───────── │
  │ ◀─ event: tool.started ─────── │
  │ ◀─ event: tool.approvalReq ─── │ (only in `ask` mode)
  │ ── approval/respond ─────────▶ │
  │ ◀─ event: tool.completed ───── │
  │ ◀─ event: turn.completed ───── │
  │ ── session/stop ─────────────▶ │
  │ ── shutdown ─────────────────▶ │
  │ ── notifications/exit ───────▶ │ (or close stdin)
```

One RPC process owns at most one active session at a time. Cancelling a turn stops event delivery promptly. If its blocking provider request is still winding down, the next turn waits for it to finish or hit the configured HTTP timeout. This wait can also be cancelled.

---

## Methods

### `initialize`

Returns protocol version, server metadata, capabilities, and startup configuration summary.

- **Params**: `{}`
- **Result**:
  ```json
  {
    "protocolVersion": 1,
    "serverInfo": { "name": "rpi", "version": "0.3.0" },
    "capabilities": {
      "sessions": true,
      "streaming": true,
      "toolApproval": true,
      "modelSwitch": true,
      "sessionHistory": true,
      "sessionUpdate": true,
      "compaction": true,
      "undo": true
    },
    "provider": "openai",
    "model": "gpt-4o-mini",
    "baseUrl": "https://api.openai.com/v1",
    "hasApiKey": true,
    "allowShell": true
  }
  ```

### `session/list`

Lists saved JSONL sessions for the server's current working directory, newest first.

- **Params**: `{}`
- **Result**: `{ "sessions": [ { "id", "model", "createdAt", "messageCount", "preview", "path" } ] }`

### `session/start`

Creates a new session or resumes an existing session from disk.

- **Params** (all optional):
  - `provider`: `"openai" | "anthropic" | "mimo" | "deepseek"`
  - `model`: model identifier
  - `approvalMode`: `"auto" | "ask" | "read-only"` (inherits server configuration, default `ask`)
  - `allowShell`: boolean
  - `loadConventions`: boolean
  - `resumeSessionId`: existing session ID or unique prefix
  - `systemInstructions`: extra instructions appended to the active system prompt
- **Result**:
  ```json
  {
    "sessionId": "1796040835575",
    "provider": "openai",
    "model": "gpt-4o-mini",
    "approvalMode": "ask",
    "messageCount": 0,
    "resumeCursor": { "schemaVersion": 1, "sessionId": "1796040835575" }
  }
  ```

### `session/history`

Returns the transcript messages for either the active session or any saved session on disk.
An active session with a running turn returns error `-32005`. Retry after `turn.completed`.

- **Params**: `{ "sessionId": "<id>" }`
- **Result**:
  - Always includes `sessionId`, `messages`, `messageCount`.
  - For the active session, also includes `usage` and `context` (`contextWindow`, `effectiveTokens`, `utilizationPct`).

### `session/update`

Dynamically updates the active session's `provider`, `model`, and/or `approvalMode` while idle (no active turn).

- **Params**: `{ "sessionId": "<id>", "provider"?: "...", "model"?: "...", "approvalMode"?: "..." }`
- **Result**: `{ "sessionId", "provider", "model", "approvalMode", "contextWindow" }`

### `session/compact`

Runs context compaction (LLM summary with deterministic fallback, or stale tool output pruning) on the active idle session and persists a compaction checkpoint.

- **Params**: `{ "sessionId": "<id>", "focus"?: "..." }`
- **Result**:
  - When compacted: `{ "compacted": true, "beforeMessages", "afterMessages", "beforeTokens", "afterTokens", "prunedToolResults", "usedLlmSummary" }`
  - When nothing to compact: `{ "compacted": false }`

### `session/undo`

Reverts recent `write`/`edit` file mutations made in the active idle session (with FNV-1a external-modification guards).

- **Params**: `{ "sessionId": "<id>", "count"?: 1, "force"?: false, "drop"?: false }`
- **Result**: `{ "reverted": ["..."], "remaining": 0 }`

### `turn/start`

Starts an asynchronous agent turn on a worker thread and streams events as `event` notifications.

- **Params**:
  - `sessionId` (required)
  - `input` (required, non-empty)
  - `turnId` (optional; generated if omitted)
  - `model` (optional per-turn model override)
- **Result**: `{ "sessionId", "turnId", "resumeCursor" }`

### `turn/interrupt`

Cooperatively cancels the active turn (and any pending approval prompt or running shell process group).

- **Params**: `{ "sessionId": "<id>", "turnId"?: "<turnId>" }`
- **Result**: `{}`

### `approval/respond`

Responds to a `tool.approvalRequested` event.

- **Params**:
  - `requestId` (required)
  - `decision`: `"accept" | "acceptForSession" | "acceptAlways" | "decline" | "cancel"`
- **Result**: `{}`

### `session/stop`

Interrupts any active turn and releases the active session so a new `session/start` can be called.

- **Params**: `{ "sessionId": "<id>" }`
- **Result**: `{}`

### `shutdown` & `notifications/exit`

- `shutdown` interrupts any active turn and replies `{}`.
- `notifications/exit` (JSON-RPC notification without `id`) exits the server loop cleanly.

---

## Streaming Notifications (`method: "event"`)

All streaming notifications share the envelope:

```json
{
  "jsonrpc": "2.0",
  "method": "event",
  "params": {
    "sessionId": "...",
    "turnId": "...",
    "type": "<event-type>",
    "payload": {}
  }
}
```

| `type` | `payload` fields |
|---|---|
| `turn.started` | `{}` |
| `text.delta` | `{ "delta": "..." }` |
| `reasoning.delta` | `{ "delta": "..." }` |
| `assistant.messageEnded` | `{}` |
| `tool.started` | `{ "callId", "name", "input" }` |
| `tool.approvalRequested` | `{ "requestId", "callId"?, "tool", "summary", "diff", "warnings", "highRisk" }` |
| `tool.completed` | `{ "callId", "name", "output", "isError", "diff", "elapsedMs" }` |
| `notice` | `{ "message": "..." }` |
| `turn.completed` | Completed: `{ "state": "completed", "steps", "toolCalls", "usage", "contextWindow" }`<br>Interrupted: `{ "state": "interrupted" }`<br>Failed: `{ "state": "failed", "reason" }` |

---

## Error Codes

| Code | Meaning |
|---|---|
| `-32700` | Invalid JSON on stdin |
| `-32601` | Method not found |
| `-32602` | Invalid params / configuration error |
| `-32000` | Internal / runtime / tool error |
| `-32002` | Session already active on this RPC process |
| `-32004` | Session or approval request not found |
| `-32005` | A turn is already running |

# Architecture: browser LSP client with a pre-initialized Lean

Written 2026-11-21. Related notes: [design-notes.md](design-notes.md) covers prior art and performance.

Claims marked **unverified** are reasoning that has not been tested yet.

## Overview

- Messages travel browser → websocket → orchestrator → vsock → lean-agent → stdio → `lean --server`.
- Each client gets its own Firecracker VM. Untrusted Lean code can run arbitrary IO through `#eval`, so clients are isolated from each other at the VM boundary.
- The browser is the LSP client. It is a custom client written for this project.
- `initialize` happens inside the VM before the snapshot is taken. The browser receives the saved `InitializeResult` and skips the handshake. This works like resuming a session: the state lives in the snapshotted Lean process, and the browser only gets a description of it.

## Components

| Component | Runs on | Responsibility | LSP knowledge |
|---|---|---|---|
| browser | client | Editor plus its own LSP client. Skips `initialize`/`initialized` and uses the `InitializeResult` the agent sends it. | full client |
| orchestrator | host | Runs one VM per client, decides when to snapshot and restore, and relays bytes between the websocket and vsock. | none (it may need `Content-Length` framing for websocket frames, which is still open) |
| lean-agent | guest | Runs the startup handshake, sends the saved `InitializeResult` to each new connection, and otherwise copies bytes. Keeps Lean alive across disconnects. | `initialize` request and response, plus framing |
| `lean --server` | guest | LSP server: the watchdog plus one worker per open file. | server |

## Lifecycle

### 1. Build the base snapshot (no client yet)

1. The orchestrator boots the VM.
2. lean-agent spawns `lean --server` with piped stdin and stdout.
3. The agent sends `initialize` with **the same client capabilities the browser client will use**. Sending `{}` is not enough, because Lean adapts its behaviour to the capabilities it is given.
4. The agent reads Lean's output until the response with the matching `id`, sends `initialized`, and stores the `InitializeResult`.
5. The agent signals that it is ready.
6. The orchestrator pauses the VM and creates the snapshot.

### 2. A client connects

1. The orchestrator restores the snapshot and connects the client's websocket to the VM's vsock.
2. The agent sends the saved `InitializeResult` as the first message on the new connection.
3. The browser skips `initialize`/`initialized`.
4. The browser then acts as a normal LSP client:
   - `didOpen` on the first edit, then `didChange` with an increasing `version`.
   - Requests such as `textDocument/hover`, `$/lean/plainGoal` and completion.
5. The agent copies bytes in both directions without interpreting them.

### 3. Disconnect, reconnect or eviction

- When the connection drops, the agent does **not** close Lean's stdin. The Lean session survives.
- vsock connections are reset when a snapshot is restored (Firecracker `docs/snapshotting/snapshot-support.md`; still to be checked against v1.18.0). For the same reason, the agent must accept new connections and keep Lean alive.
- To evict an idle client, the orchestrator pauses the VM, creates a snapshot and kills Firecracker. When the client comes back, the orchestrator restores the VM and the browser reconnects with the handshake skipped.

## Constraints

1. **The agent sends no requests after startup.** Its request `id`s would collide with the browser's.
2. **Lean serves one client session at a time.** This follows from one VM per client.
3. **The `InitializeResult` is sent per connection.** It is not cached long-term in the browser. A newer snapshot with a different Lean version would produce a different result.
4. **The agent's `initialize` capabilities must match the browser client.** How much Lean 4 changes its behaviour based on client capabilities is **unverified**. Check the server's `initialize` handling in the Lean source, or test it.

## What this design keeps and what it gives up

| Keeps | Gives up |
|---|---|
| Every LSP feature Lean offers: hover, goals, completion, widgets | Imports are not warm in the base snapshot. They load in the worker that the browser's `didOpen` creates after restore (**unverified** whether an agent-opened document could be reused) |
| LSP is spoken in one place (the browser). The agent knows only the startup handshake. | A custom LSP client in the browser, which has to support starting without the handshake |
| Lean survives reconnects and snapshot restores | Untrusted Lean output reaches the browser as rich LSP (a UI-robustness concern; the browser is sandboxed) |
| No parsing of Lean's output on the host | |

## Alternatives considered

- **A, the agent is the only LSP speaker** (lean4game's model): the browser sends a raw file and gets back the project's own result format. Rejected because each new feature needs a new command.
- **Split**: the browser sends a raw file, and the agent forwards Lean's raw LSP output. Rejected because LSP knowledge would be split between the agent and the browser.
- **Pure B, transparent pipe**: the browser sends `initialize` itself. Rejected because a pre-initialized snapshot becomes impossible and every reconnect needs a fresh Lean.
- **B with the agent intercepting `initialize`**: the agent answers the browser's `initialize` from the saved result. Not needed, because the custom client can skip the handshake.

## Open questions

- Websocket framing: raw `Content-Length` bytes, or one LSP message per websocket frame.
- How the agent signals ready to the orchestrator: a vsock message, the serial console, or something else.
- Whether a warm-imports snapshot is possible, for example by having the agent pre-open the document the browser will use.
- `shutdown`/`exit` handling when the VM is torn down.

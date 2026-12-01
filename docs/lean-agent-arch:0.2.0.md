# NOTES

To avoid premature optimization, we will avoid any proprietary server side or client side .lean file caching.

# Architecture: standard LSP over Firecracker with a pre-started Lean

Written 2026-11-23. Supersedes the 2026-11-21 design in which the browser skipped the `initialize` handshake. Related notes: [design-notes.md](design-notes.md) covers prior art and performance.

Claims marked **unverified** are reasoning that has not been tested yet.

## Overview

- Messages travel browser → websocket → orchestrator → vsock → lean-agent → stdio → `lean --server`.
- The protocol is **plain LSP 3.17 end to end**. The browser is a standard LSP client and performs the normal `initialize`/`initialized` handshake itself.
- Each websocket connection gets its own Firecracker VM, restored from a shared base snapshot. Untrusted Lean code can run arbitrary IO through `#eval`, so clients are isolated from each other at the VM boundary.
- The base snapshot contains a VM in which `lean --server` has been **started but not initialised**. It is built ahead of time by a separate build step, not by the orchestrator.
- One websocket is one session. When the websocket closes, the VM is destroyed. There are no client reconnects.
- While the websocket stays open, idle VMs are snapshotted and stopped to save host resources, and restored when traffic resumes. The browser does not notice this.

## Components

| Component | Runs on | Responsibility | LSP knowledge |
|---|---|---|---|
| browser | client | Editor plus a standard LSP client (an existing library can be used). | full client |
| orchestrator | host | Restores one VM per websocket from the base snapshot, relays bytes between websocket and vsock, snapshots idle VMs and restores them on new traffic, destroys the VM when the websocket closes. | none (websocket framing still open) |
| lean-agent | guest | Spawns `lean --server`, signals ready during the snapshot build, accepts vsock connections and copies bytes both ways. Keeps Lean alive across vsock resets. | none |
| `lean --server` | guest | LSP server: the watchdog plus one worker per open file. | server |
| snapshot build | build host | Boots a VM, waits for the agent's ready signal, pauses the VM and writes the base snapshot files. | none |

## Lifecycle

### 1. Build the base snapshot (build step, no client)

1. A build script boots a VM through the Firecracker API.
2. lean-agent spawns `lean --server` with piped stdin and stdout. It sends nothing to Lean.
3. The agent signals ready (mechanism still open: a vsock message, the serial console, or something else).
4. The build script pauses the VM and creates the snapshot: a VM state file and a memory file.
5. The files are published to a versioned directory, for example `snapshots/lean-4.36.0/`.

Rebuild the snapshot whenever any of these change: the Firecracker version, the guest kernel or root filesystem, the agent, or Lean.

### 2. A client connects

1. The browser opens a websocket to the orchestrator.
2. The orchestrator prepares a jailer chroot, hard-links or bind-mounts the snapshot files and the root filesystem image into it at the paths used during the build, and restores the snapshot through Firecracker's snapshot load endpoint.
3. The orchestrator dials the VM's vsock and relays bytes.
4. The browser sends `initialize`, receives the `InitializeResult` from Lean, and sends `initialized`.
5. The browser sends `didOpen` straight away (not on the first edit), so the worker loads Lean's core library while the user starts typing.
6. Normal LSP follows: `didChange` with an increasing `version`, and requests such as `textDocument/hover`, `$/lean/plainGoal` and completion.

### 3. Idle eviction (websocket still open)

1. The orchestrator sees no traffic **in either direction** for an idle period (for example 1 minute). Server-to-client traffic counts, because Lean can elaborate for a long time without client requests.
2. It pauses the VM, writes a per-client snapshot, and stops Firecracker. The websocket stays open.
3. When the browser sends a message, the orchestrator holds it, restores the per-client snapshot, dials vsock again, then forwards the held message and any that follow.
4. vsock connections are reset on restore (Firecracker `docs/snapshotting/snapshot-support.md`; to be checked against v1.18.0). The agent accepts the new connection and keeps copying bytes to the same Lean. Lean's session state (initialisation, open documents, versions) is preserved inside the snapshot.

### 4. Disconnect

- When the websocket closes, the orchestrator destroys the VM and deletes any per-client snapshot.
- A page refresh or network drop starts a new session from the base snapshot.

## Constraints

1. **The agent never sends LSP messages of its own.** Its request ids would collide with the browser's, and it would break the plain-LSP model.
2. **The agent must accept new vsock connections after a restore without restarting Lean.** Closing Lean's stdin makes `lean --server` exit.
3. **Lean serves one client session at a time.** LSP allows `initialize` only once per session.
4. **Snapshots are tied to their environment.** Restore with the same Firecracker version, on a compatible host CPU, with the same drive and socket paths inside the chroot as at build time.
5. **Each restored clone must get its own vsock socket path.** The per-VM jailer chroot is expected to provide this.

## What this design keeps and what it gives up

| Keeps | Gives up |
|---|---|
| Plain LSP everywhere: any standard client, editor plugin, or LSP testing tool works | The `initialize` handshake is not done in advance (it is cheap) |
| Every LSP feature Lean offers: hover, goals, completion, widgets | Imports are not warm in the base snapshot; they load in the worker after `didOpen` |
| The agent and orchestrator know nothing about LSP | Untrusted Lean output reaches the browser as rich LSP (a UI-robustness concern; the browser is sandboxed) |
| Idle VMs free host CPU and RAM without losing the session | The first message after idling pays the restore delay |
| No parsing of Lean's output on the host | |

## Startup cost

- Snapshot load and resume are expected to take tens of milliseconds, because guest memory loads lazily (**unverified** on this setup).
- After resuming, pages Lean touches are faulted in from the memory file. This is fast if the file is in the host page cache and slower from disk.
- Time to first diagnostics also includes the handshake and the worker loading Lean's core library. Without Mathlib this is expected to be short and mostly hidden while the user types (**unverified**).
- Measure against `lean --server` cold on the host (design-notes.md, measurements 1 and 3).

## Future options for warm imports

- **Page-cache warming:** before the snapshot, the agent reads the `.olean` files (or compiles a file with the same imports) so they sit in the guest page cache inside the snapshot. Works with a standard client. Saves disk reads, not the worker's own loading (**unverified**).
- **virtio-pmem with DAX:** one host copy of the `.olean` files backs every VM. More setup; pays off with large libraries such as Mathlib.
- **Pre-opened document:** needs an initialised Lean in the snapshot, so it requires the agent to intercept the browser's `initialize`. Only worth it if imports become heavy.

## Superseded design

The 2026-11-21 design initialised Lean inside the VM before the snapshot and had a custom browser client skip the handshake, receiving the saved `InitializeResult` as the first message. It was dropped because:

- It made the browser protocol non-standard, so existing LSP clients and tools could not be used.
- Its main justification was reconnects and a pre-initialised snapshot. Reconnects are no longer supported, and `initialize` itself is cheap.
- It did not warm imports either, so it saved little over this design.

## Open questions

- Does `lean --server` sit fully idle before `initialize`, with no background setup a snapshot could catch halfway? Test: start it, wait, then send `init.lsp` by hand.
- How does the agent know Lean has finished starting, now that it no longer waits for an `initialize` response?
- How the agent signals ready to the build script.
- Websocket framing: raw `Content-Length` bytes, or one LSP message per websocket frame. (Decided 2026-11-29: one message per websocket text message, see D30 in the decisions doc.)
- The exact idle threshold and how traffic is measured.
- `shutdown`/`exit` handling when the VM is destroyed.

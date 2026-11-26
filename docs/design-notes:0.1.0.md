# Design notes: prior art and performance

Each claim is labelled with how far it has been checked:

- **verified**: confirmed in a source or by a test.
- **reported**: read from source by a research agent and not re-checked by hand.
- **unverified**: reasoning or a hypothesis that still has to be measured.

Collected 2026-11-21.

## Prior art: lean4game

Source: https://github.com/leanprover-community/lean4game (main branch). Files read:
`doc/development.md`, `doc/server/{server,setup,api}.md`, `server/scripts/bubblewrap.sh`,
`server/src/lean/{lspClient,sandbox,leanInstances,proofCheck,openDocuments}.ts`,
`server/src/api.ts`, `client/package.json`. Status: **reported**.

### Who speaks LSP

- The Node server is the only LSP client. `lspClient.ts` uses `vscode-jsonrpc` on the child process's stdio.
- `leanInstances.ts` sends `initialize` (`{processId, rootUri: null, capabilities: {}}`) and then `initialized`.
- The browser does not speak LSP. `client/package.json` has no LSP or JSON-RPC dependency.
- The browser calls HTTP endpoints: `POST /api/lean/start/:owner/:game` and `POST /api/lean/instances/:id/check`.
- A check request carries `tactics: string[]` plus world, level, difficulty and inventory, not a `.lean` file.
- The server builds the `.lean` text itself:
  - It reads the level's source file and prepends `import GameServer`.
  - It appends a generated `Runner ... := by` block containing the tactics.
- In terms of our options, this is option A: one component owns LSP, and the browser only sees app-level data.
- There is no `relay/` directory on main.

### Lean processes

- Each game instance runs one `lake serve`, which is reused across checks.
- Each instance has one active check and at most one queued check.
- An instance is stopped after `LEAN_IDLE_MINUTES` of inactivity (default 5). There is no pool of pre-started instances.
- Document flow:
  - `didOpen` once, with `dependencyBuildMode: 'never'`.
  - After that, `didChange` with the **full text** (`contentChanges: [{ text }]`). The version is bumped only when the text differs.
  - `didClose` on eviction or timeout.
- `LEAN_MAX_OPEN_DOCS` defaults to 1. `LEAN_CHECK_TIMEOUT_MS` defaults to 120000.

### LSP extensions used

- `$/lean/fileProgress`: a notification from Lean, used to track progress.
- `textDocument/waitForDiagnostics {uri, version}`: a Lean-specific request that tells you when Lean has finished processing a version.
- `$/lean/rpc/connect {uri}` returns a `sessionId`.
- `$/lean/rpc/call` with method `Game.checkProof`. This is a custom RPC defined in their Lean `GameServer`.

### Sandbox

- The sandbox is bubblewrap (`server/scripts/bubblewrap.sh`):
  - The game dir and the toolchain are bound read-only, and `/usr` is read-only.
  - `/tmp` is a tmpfs.
  - It runs with `--clearenv`, `--unshare-user`, `--unshare-net`, `--unshare-uts`, `--unshare-cgroup`, `--die-with-parent`, and a PID namespace by default.
  - CPU time is capped with `ulimit -t 3600`.
- There is **no memory limit**. A script comment says an RSS limit is not supported.
- Bubblewrap is disabled when `NO_BWRAP=true` or in dev mode.
- Not checked: whether production sets `NO_BWRAP`.

### Not confirmed

`client/src`, `server/src/index.ts` (route wiring), `ecosystem.config.cjs`, `utils/devMode.ts`, the Lean-side `GameServer` source, and the `vscode-jsonrpc` framing internals.

## Performance and density

### Cold start: bubblewrap vs Firecracker (**unverified**)

- **bubblewrap:**
  - It creates namespaces and bind mounts, then `exec`s Lean on the host kernel that is already running. Expected cost: milliseconds.
  - `.olean` files are read through the host page cache, which all sandboxes share. Imports loaded recently are likely already in RAM.
- **Firecracker, cold boot:**
  - Startup goes through jailer setup, a guest kernel boot, systemd in the guest, the agent, and only then Lean.
  - `.olean` files are read through virtio-block into the guest's own page cache, which starts empty and is not shared between VMs.
  - Firecracker advertises about 125 ms to guest userspace with a minimal guest. An Ubuntu guest with full systemd will be slower.
- **Prediction:** without snapshots, Firecracker gives no load-time win and is likely slower than bubblewrap. Any win has to come from snapshots of an already-warm Lean.

### Snapshots (**unverified**, except where marked)

- **Warm start:**
  - Take the snapshot after the agent has sent `initialize` and opened a document with the real imports.
  - A VM restored from it skips the guest boot and the import loading.
  - The expensive part of a Lean cold start is usually the worker loading its imports, not `initialize`.
- **Evicting idle sessions:** pause the VM, snapshot it to disk, and kill Firecracker. This frees host RAM and CPU, and the session comes back warm. bubblewrap can't do this: to free an idle Lean's RAM you have to kill it, which loses the warm state. CRIU exists for process checkpointing, but it is a separate tool with its own limits.
- **Shared base snapshot:** VMs restored from one snapshot map its memory file copy-on-write. Pages a VM has not written can be shared through the host page cache. The real saving depends on how much Lean writes after restore.
- **Costs:**
  - Writing a snapshot takes time and disk space roughly in proportion to guest memory.
  - Restored memory is loaded lazily, so the first accesses page-fault.
  - Every VM carries its own kernel and guest overhead.
- **vsock is reset on restore** (Firecracker snapshot docs, `docs/snapshotting/snapshot-support.md`; check this against v1.18.0). The agent must handle reconnects and keep Lean alive across them.
- lean4game already avoids cold starts for returning players by keeping instances warm for 5 minutes. A snapshot design mainly helps **new** clients and evicted sessions.

### Sharing Mathlib across VMs

- **Read-only block drive** (`PUT /drives/{id}`, `"is_read_only": true`). The API field is **verified** at v1.18.0.
  - All VMs attach one image, so disk is shared.
  - RAM is **not** shared: each guest copies the `.olean` files into its own page cache (**unverified** reasoning).
- **virtio-pmem** (`PUT /pmem/{id}` with `path_on_host`, `read_only`, optional `root_device`). The API is **verified** at v1.18.0, and `docs/pmem.md` exists at that tag.
  - With a DAX-capable guest filesystem, reads and `mmap`s skip the guest page cache and go directly to the host-backed mapping. One host copy could then back every VM (**unverified**).
  - Requirements not yet checked: DAX support in the guest kernel (`vmlinux-6.18.62`) and a DAX mount option for the filesystem.
  - Lean is believed to load `.olean` files via `mmap` (**unverified**; check the Lean source).
- Reference: https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/pmem.md

### Measurements still to take

Use the same `.lean` file with the real imports for every timing. Each timing runs from start until diagnostics are received.

1. `lean --server` cold on the host (the baseline).
2. Cold Firecracker boot, then the agent, then Lean.
3. Snapshot restore, then diagnostics.
4. RSS of an idle warm Lean with the real imports.
5. Snapshot size and the time to write it.
6. Host RAM per VM with a read-only drive vs. pmem plus DAX.

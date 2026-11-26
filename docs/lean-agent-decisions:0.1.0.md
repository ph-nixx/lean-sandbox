# lean-agent: decisions, assumptions and rationale

Version 0.1.0, written 2026-11-25. It covers the lean-agent implementation work under [lean-agent-arch:0.2.0.md](lean-agent-arch:0.2.0.md). Prior art and performance notes are in [design-notes:0.1.0.md](design-notes:0.1.0.md).

Every decision lists the approaches considered and why the chosen one won. Claims are labelled:

- **verified**: confirmed by a deterministic test or a direct observation.
- **docs**: confirmed in official documentation.
- **unverified**: reasoning that has not been tested yet.

---

## 1. Agent role and interface

### D1. The agent is a pure byte pipe with no LSP logic

- **Decision:**
  - The agent copies bytes between the client connection and `lean --server` unchanged.
  - It never parses frames or looks for `Content-Length`.
  - It never sends LSP messages of its own.
- **Rationale:**
  - Arch 0.2.0 puts all LSP knowledge in the browser.
  - The host never parses Lean's output.
  - Byte streams preserve framing as long as bytes are neither dropped nor reordered.
- **Approaches considered** (details in the arch documents):
  - **Agent as the only LSP speaker** (lean4game's model): rejected because every new feature would need a new command.
  - **Split**: the browser sends a raw file and the agent forwards Lean's LSP. Rejected because LSP knowledge would sit in two places.
  - **Agent sends `initialize` before the snapshot; the browser skips the handshake**: used in arch 0.1.0. Superseded because it made the browser protocol non-standard.
  - **Agent intercepts the browser's `initialize`**: not needed.
  - **Pure pipe with plain LSP end to end**: chosen in arch 0.2.0.

### D2. Interface: `lean-agent <socket-path>` during development, now `lean-agent <port>` over vsock

- **Decision:**
  - The agent listened on a Unix stream socket for local development.
  - It has since moved to vsock: it listens on a port and accepts connections from any CID (`VMADDR_CID_ANY`).
  - The path, and now the port, is assumed to be valid. Invalid or missing values are out of scope and not tested.
- **Rationale:** develop and test on the host first, without a VM.
- **Approach considered:** going straight to vsock, which can also be tested on the host over `vsock_loopback`, CID 1. Unix sockets were chosen first for simplicity.

### D3. Lean's stderr is inherited and never sent to the client

- **Rationale:** stderr carries process-level messages such as `Watchdog error: …`. It is not framed with `Content-Length`, so mixing it into the client stream would corrupt LSP (**verified**: Lean writes its watchdog errors to stderr).
- **Note:** LSP-level errors, meaning JSON-RPC error responses and diagnostics, travel on stdout as normal messages.

---

## 2. Lean process lifecycle

### D4. Lean is spawned once at agent startup, with piped stdin and stdout

- **Decision:**
  - The agent holds the write end of Lean's stdin pipe and the read end of Lean's stdout pipe for its whole life.
  - Both pipes outlive every client connection.
- **Approaches considered:**
  - **A new `lean --server` per connection:** rejected. A connection is not a session; connections are replaced on every idle snapshot restore. LSP also allows `initialize` only once per session (**docs**: LSP 3.17, Lifecycle).
  - **One shared Lean for several clients:** rejected for several reasons:
    - `initialize` would be sent twice.
    - Request ids from different clients would collide.
    - Frames could interleave on a shared stream.
    - One client closing would affect the others.
  - **One Lean per session, one VM per client:** chosen.

### D5. The agent never closes Lean's stdin

- **Rationale:** `lean --server` exits when its stdin reaches EOF (**verified**: `Watchdog error: Cannot read LSP notification: Stream was closed`, after which the process ended). A restarted Lean would have lost the session:
  - The browser's `initialize` has already happened and will not be repeated.
  - The new Lean has no open documents.
- **Consequence:** client disconnects must never propagate to Lean's stdin.
- **Approach considered:** restart Lean on disconnect. Rejected because the session state would be lost.

### D6. If Lean exits for any reason, the agent exits non-zero with a message on stderr

- **Rationale:**
  - The agent never exits while Lean is healthy, so any Lean exit, even with code 0, is a failure.
  - There is no recovery inside the VM. Failing loudly lets the orchestrator act.
  - Lean prints nothing when killed by `SIGKILL`, so the message has to come from the agent.
- **Details:**
  - `Child::wait()` returns `Ok(ExitStatus)` when Lean exits, including when it was killed by a signal. That is not a success signal.
  - `Err` only means the wait itself failed. Both cases mean the agent should exit non-zero.
- **Approaches considered for noticing that Lean exited:**
  - **A dedicated thread blocking in `wait()`:** chosen. The main thread is busy accepting connections.
  - **Polling with `try_wait()`:** rejected. Nothing in the design runs on a timer.
  - **EOF on Lean's stdout pipe:** possible, but it does not give the reason, and it only works if no process still holds a write end.
  - **`PR_SET_PDEATHSIG`:** this solves the reverse problem, killing Lean when the agent dies. It is noted for later.
- **Status:** **verified** by the step 1 tests.

---

## 3. Data path

### D7. One thread per direction

- **Decision:**
  - Client → Lean stdin runs on the main thread, per connection.
  - Lean stdout → client runs on one long-lived thread (see D11).
- **Rationale:**
  - Every `read` blocks on one source: `accept`, socket `read`, pipe `read` and `wait()` all block (**docs**).
  - One thread cannot wait on the client and on Lean at the same time.
- **Approaches considered:**
  - **Sequential on one thread:** read the request until EOF, then read one response. This deadlocked (**verified**). `read` returns 0 only at EOF, the client never closes during a session, and each side waits for the other.
  - **`read_to_end`:** deadlocked for the same reason (**verified**).
  - **Non-blocking I/O or `poll`/`epoll` on one thread:** possible, but more work. Not chosen.

### D8. Client → Lean uses a manual loop, not `std::io::copy`

- **Decision:** read into a fixed buffer, stop when `n == 0` or on an error, and otherwise `write_all(&buf[..n])`.
- **Rationale:**
  - On Linux, `io::copy` from a Unix socket into a pipe uses `splice()` (**verified** with a gdb backtrace).
  - When the bytes arrive through `splice`, `lean --server` never acts on them (**verified**): the same `initialize` frame got a response when delivered with `write`, and no response when delivered with `splice`.
  - The root cause is unknown. It is probably how Lean reads stdin (it has an io_uring thread) interacting with spliced pipe data on kernel 7.3.4. In isolation, `splice` from a socket to a pipe worked.
- **Approach considered:** `io::copy`, which is simpler and the standard choice. Rejected because of the behaviour above.
- **Note:** `io::copy` loops internally until EOF, so a single call is enough. The problem is only the `splice` shortcut.

### D9. Forward exactly the `n` bytes that were read

- **Rationale:** writing the whole buffer sent `\x00` bytes to Lean (**verified**: `No Content-Length field in header: [(\x00\x00…`). Lean then exited, and the agent exited with it.
- **Related facts:**
  - A stream socket and a pipe have no message boundaries. One `write` may arrive in several `read`s, and several writes may arrive in one `read`.
  - `read` returns how many bytes were available at that moment, not a message.
  - `write` may write fewer bytes than given, while `write_all` loops until everything is written.
  - The LSP content is always UTF-8, `Content-Length` counts bytes, and a chunk can split a multi-byte character. So the agent never converts the bytes to `String`.

### D10. No `BufReader`

- **Rationale:**
  - `BufReader` helps when the code makes many small, delimiter-driven reads, such as `read_line`.
  - The agent reads in 8 KiB chunks into its own buffer, so a `BufReader` adds nothing. Its docs say it bypasses its own buffer when the caller's buffer is at least as large.

---

## 4. Reconnects

### D11. One long-lived Lean stdout reader plus a shared connection slot

- **Decision:**
  - One thread reads Lean's stdout for the agent's whole life.
  - For each chunk, it takes the current connection out of a shared slot, writes the chunk, and loops.
  - The slot type was `Arc<Mutex<Option<Arc<UnixStream>>>>` during development on Unix sockets, and is now `Arc<Mutex<Option<Arc<VsockStream>>>>`.
- **What each layer is for:**
  - The outer `Arc` shares the slot between the accept loop and the reader thread.
  - The `Mutex` guards only *which* connection is current, not the stream itself.
  - The `Option` is `None` before the first client.
  - The inner `Arc` lets the reader clone the connection out of the slot and write **after releasing the lock**.
  - The main loop reads through its own `Arc`, so reads and writes happen in parallel without locking.
- **Docs:**
  - `impl Read for &UnixStream` exists on Unix (**docs**, checked via Context7). `impl Write for &UnixStream` has not been re-checked in this session.
  - The `vsock` crate 0.5.5 implements `Read for &VsockStream` and `Write for &VsockStream` (**verified** in the crate source, `src/lib.rs` lines 545 and 551).
- **`VsockStream`, not `VsockSocket`:** in that crate, `VsockSocket` is a `SOCK_DGRAM` datagram socket, the equivalent of `UdpSocket`, with no `accept`. LSP needs an ordered byte stream (`SOCK_STREAM`).
- **Approaches considered:**
  - **A per-connection Lean → client thread (`io::copy` per connection):** rejected.
    - The old thread stays blocked in `read` after its client leaves, and the new connection's thread reads the same pipe, so two readers race for each chunk.
    - A chunk read by the old thread is written to a dead socket and lost, and a message split between the two readers is torn.
    - A blocked thread cannot be cancelled in Rust.
  - **"Nobody reads while disconnected; the pipe is the buffer" (option A):** rejected.
    - The pipe holds output only until it is full (64 KiB by default, **docs** pipe(7)), after which Lean's writes block.
    - Guaranteeing that no reader takes a chunk it cannot deliver would need `poll(2)` on both file descriptors.
    - There is still a gap between reading a chunk and the client disconnecting.
  - **Handing connections over through a channel (`mpsc`):** rejected. The reader is blocked in `read` and would only notice a new connection at Lean's next write, so pending bytes would be delayed.
  - **Holding one chunk and waiting for a connection with a `Condvar`:** possible as a minimal pending mechanism (the pipe buffers the rest). Not needed under A1 (section 5).
  - **Cloning the connection per chunk (`try_clone` under the lock):** correct, but it costs a `dup` and a `close` per chunk.
  - **Holding the lock during `write_all`:** acceptable with one connection at a time. Replaced by the inner `Arc`, which costs no system call and needs no lock during I/O.
  - **A per-connection `try_clone` instead of an inner `Arc`:** works, at the cost of one `dup` per connection. Superseded by the `Arc`.

### D12. Put the new connection in the slot before forwarding any of its bytes to Lean

- **Rationale:**
  - After a restore, the orchestrator sends the held client message immediately.
  - If Lean answers before the slot is updated, the reply goes to the old, dead connection.
- **Status:** the order was confirmed by reading the code, and the step 3 tests pass.

### D13. Ignore write errors in the reader thread

- **Rationale:**
  - A broken pipe after a disconnect is expected.
  - Calling `unwrap()` there would kill the thread, and every later client would receive nothing.
  - Ignoring the error drops that chunk, which A1 accepts.
- **Approach considered:** on an error, set the slot to `None` and keep the chunk pending. Not needed under A1.

### D14. One connection at a time

- **Decision:** the client → Lean loop runs on the main thread, so the next connection is accepted only after the current one reaches EOF.
- **Rationale:** there is one VM per client and one orchestrator connection per VM.
- **Not tested:** a second client connecting while the first is still open.

### D15. Cloned file descriptors

- **Facts:** `try_clone` is `dup(2)`, and the socket closes only when the last handle is dropped.
- **Consequence:** while a dead connection is still in the slot, the agent's side of the socket stays open until the next connection replaces it.
- **Why it is acceptable:** this is harmless in this design. If a forced close is ever needed, `shutdown(Shutdown::Both)` affects every clone.

## 4b. Running Lean inside the guest

### D16. The Lean toolchain comes from the official release tarball, pinned and checksum-verified

- **Decision:** download `lean-4.36.0-linux.tar.zst` from https://github.com/leanprover/lean4/releases/tag/v4.36.0 and verify its SHA-256 `2b7ab1ed8b92d2e6abfaf41344823b510064dbc9c0260cac73eb496ab2dea6eb`.
- **Rationale:**
  - It is the same pattern `setup-dev-vm.sh` uses for Firecracker.
  - The build is reproducible and does not depend on what elan has installed on the host.
- **Facts** (from the toolchain elan installed on the host):
  - `bin/lean` is a 12 KB launcher. The server code lives in `lib/lean/libleanshared*.so`, found via `bin/../lib/lean`. The tree has to be copied with `bin/` and `lib/lean/` side by side.
  - The extracted toolchain is about 3.1 GB, which does not fit in the 1 GiB rootfs.
  - The binary requires only `GLIBC_2.2.5`. That it runs on the Ubuntu 24.04 guest is **unverified**.
- **Approaches considered:** copying `~/.elan/toolchains/…` from the host. Rejected because it is not reproducible.
- **Delivery:** see D18.

### D18. The toolchain ships on its own read-only disk image, using the same pattern as the agent binary

- **Decision:**
  - The extracted release tree goes into its own ext4 image.
  - The image is attached to the VM as a read-only drive (`is_read_only: true`).
  - The guest mounts it read-only through `/etc/fstab`, for example at `/opt/lean`.
  - The agent binary arrives the same way, on the `app` disk at `/opt/app`.
  - Both images live as separate files in one shared folder, `/srv/jailer/shared/`:
    - `lean-<ver>.ext4` is built by `setup-dev-vm.sh`.
    - `app.ext4` is installed by hand, root-owned `0444`.
  - `boot-dev-vm.sh` hard-links both into each chroot as `/lean.ext4` and `/app.ext4`. It needs no copy, because `/srv/jailer/shared` is on the same filesystem as the chroots, and `.dev/` (on `/home`) is not.
  - Both are attached read-only with `PUT /drives/{lean,app}`.
  - **Update (E9):** the Lean image can instead be attached as a read-only virtio-pmem device (`LEAN_DEV=pmem` in `boot-dev-vm.sh`, `PUT /pmem/lean`).
    - `/opt/lean` is now mounted from the kernel command line (`systemd.mount-extra`) rather than `fstab`.
    - `block` mode mounts `LABEL=lean` with `ro,nofail`, the same as before.
    - `pmem` mode mounts `/dev/pmem0` with `ro,dax=always,nofail`.
- **Rationale:**
  - The rootfs stays small, because it is copied for every VM.
  - One image can be shared read-only by every VM.
  - It can later become the virtio-pmem device from design-notes to share RAM across VMs.
- **Approaches considered:**
  - **Grow the rootfs to about 4–5 GB:** rejected, because 3 GB more is copied for every VM.
  - **Strip the toolchain:** deferred. Which files `lean --server` needs is **unverified**. It can be combined with this image later.
- **Note:**
  - The agent's debug build is dynamically linked and requires up to `GLIBC_2.39`, which Ubuntu 24.04 provides.
  - A newer host toolchain could raise that requirement. A static build (as `vsock-echo` was) avoids the issue.

### D17. The agent finds Lean through `PATH`, set in the systemd unit

- **Decision:** the agent keeps `Command::new("lean")`. The unit sets `Environment=PATH=/opt/lean/bin:/usr/local/bin:/usr/bin:/bin` (the mount point from D18).
- **Rationale:**
  - It needs no code change.
  - It matches how the tests ran (`~/.elan/bin` prepended to `PATH`).
  - systemd's default `PATH` does not include the toolchain directory.
- **Approaches considered:**
  - **A symlink in `/usr/local/bin`:** it relies on the launcher resolving `../lib/lean` through the symlink (**unverified**).
  - **An absolute path in the agent:** it ties the agent to one install location. And if Lean starts its workers by looking up `lean` by name, it might not cover them (**unverified**).
- **To verify in the VM:** whether workers start, which shows up as diagnostics arriving after `didOpen`.

### D19. The VM must be given enough memory: always send `PUT /machine-config`

- **Finding (verified):**
  - Without `PUT /machine-config`, the VM ran with Firecracker's defaults: `GET /machine-config` returned `{"vcpu_count":1,"mem_size_mib":128,…}`.
  - `lean --server` then aborted at startup with `lean::exception: failed to create thread: Resource temporarily unavailable`.
  - The agent exited non-zero as designed (D6).
- **Decision:** set `{"vcpu_count": 2, "mem_size_mib": 2048}` before `InstanceStart`.
- **Status:**
  - 2048 MiB is a starting point, not a measured requirement. Lean's real usage still has to be measured (`free -m`, process RSS) and the value trimmed, because it decides VM density.
  - That the memory limit caused the thread failure is inferred: the error went away after the change.

### In-VM result (verified)

- Host → Firecracker Unix socket → `CONNECT 5000\n` → guest `lean-agent` (started by systemd) → `lean --server` from `/opt/lean`.
- An `initialize` frame got the full `InitializeResult` (`Content-Length: 1540`, `"serverInfo":{"name":"Lean 4 Server","version":"0.3.0"}`), preceded by Firecracker's `OK 1073741824`.
- Command used:
  `{ printf 'CONNECT 5000\n'; cat init.lsp; } | sudo nc --no-shutdown -U "$CHROOT/run/app.socket"`
- **Full in-VM test (2026-11-26):** `boot-dev-vm.sh 1` (automatic API configuration), then `vm_test.py` run as root against `/srv/jailer/firecracker/vm1/root/run/app.socket`, port 5000, on a freshly booted VM. **0 failing.** The cases:

| Case | Input | Expected |
|---|---|---|
| V1 handshake | `CONNECT 5000\n` | `OK <port>` |
| V2 initialize | `initialize` (id 1) | a `result` within 30 s |
| V3 the worker starts in the VM | `initialized` + `didOpen` of `theorem bad : 1 = 2 := rfl` | `publishDiagnostics` with at least one diagnostic, within 120 s |
| V4 request | `hover` (id 2) | a `result` |
| V5 reconnect | close, then `CONNECT 5000` again | `OK <port>` |
| V6 same session after reconnect | `hover` (id 3), with no `initialize` | a `result` (the document is still open) |
| V7 edit after reconnect | `didChange` version 2 to `theorem good : 1 = 1 := rfl` | `publishDiagnostics` version 2 with no diagnostics, within 120 s |

- V3 **verifies D17**: `lean --worker` starts under the unit's `PATH` inside the VM.
- V5–V7 verify the reconnect behaviour through Firecracker's `CONNECT` hop, not only over `vsock_loopback`.
- Access note: the chroot is `drwx------` and owned by the jailer uid, so host clients need root (or that uid) to reach `app.socket`.

---

## 5. The key assumption: no pending buffer

### A1. Lean's output is only guaranteed to arrive while a client is connected

- **Assumption:** output that Lean produces while no connection is open, or while only a dead connection is in the slot, may be lost.
- **When it is safe:** only if the orchestrator snapshots a VM **only when Lean is idle**, as defined below.
- **Why it then holds:**
  1. A connection ends in only two ways: an idle snapshot followed by a restore, or the end of the session.
  2. At an idle snapshot, Lean has nothing pending.
  3. After a restore, Lean writes only in response to input, and input arrives only over the new connection, which D12 has already placed in the slot.
  4. At the end of the session the VM is destroyed, so leftover output does not matter.

### Definition: "Lean is idle"

Lean is idle at a moment *T* when **all** of the following hold:

| # | Condition | Why it matters |
|---|---|---|
| I1 | **No client request is waiting for a response.** Every request the client sent has been answered (hover, completion, `waitForDiagnostics`, and so on). | A response produced after the restore could fall into the reconnect gap and be lost. |
| I2 | **No document is being processed.** For every open document, Lean has finished elaborating the latest version it received and has published the diagnostics for that version. | As for I1. A long elaboration is the most likely way to violate this. |
| I3 | **No Lean-initiated exchange is pending.** Lean is not waiting for a response to a server-to-client request it sent (for example `client/registerCapability`). | Lean may resend it or act on it after the restore. |
| I4 | **Nothing is in flight toward the client.** Lean's stdout pipe is empty, the agent's reader is not holding an unwritten chunk, and the vsock send queue is drained. | Bytes in transit when vsock is reset are lost. |
| I5 | **Nothing is in flight toward Lean.** All client bytes have been written to Lean's stdin and read by Lean. | Otherwise Lean would act on them after the restore, with nobody connected. |

Idle does **not** require Lean to have no open documents, no workers, or low memory. A warm session with open files can be idle.

### How the orchestrator approximates idleness

The orchestrator does not parse LSP, so it cannot observe I1–I5 directly. It snapshots only when **all** of these checks pass:

| # | Check | Covers | Status |
|---|---|---|---|
| C1 | No bytes relayed in **either** direction for the idle period, for example 60 s. Server-to-client traffic counts. | I3–I5 directly. I1 and I2 when Lean emits output while it works. | design |
| C2 | The VM's CPU usage is near zero over the same window, read from the jailer's cgroup (for example `cpu.stat`). | I1 and I2 when Lean works silently, such as a slow tactic or a slow request. | **unverified** threshold and reliability |
| C3 | Re-check C1 immediately before pausing, and cancel the snapshot if any byte arrived in the meantime. | The race between deciding to snapshot and pausing. | design |

### Cases that would break A1

| Case | Caught by | Status |
|---|---|---|
| A long elaboration with no output for longer than the C1 window | C2 | **unverified**. Whether `$/lean/fileProgress` is sent often enough during one long command is unknown. |
| A slow request (the client waits quietly for a response) | C2 | **unverified** |
| Lean is busy waiting on I/O (for example loading `.olean` files), so CPU usage is low | not caught by C2 | possible fix: Firecracker block-device metrics (**unverified**) |
| Lean sends a message on its own while idle (server-to-client requests, worker crash notices) | nothing | **accepted risk**, **unverified** whether it happens |
| Bytes in transit at the moment of the snapshot | C1 and C3 make it unlikely | **accepted risk** |
| Lean output before the first client connects | nothing | expected to be none before `initialize` (**unverified**) |

### Why the pause itself is not the problem

- Pausing and restoring does not affect Lean's computation. It resumes exactly where it stopped.
- The risks are about **delivery**:
  - **The reconnect gap.** Lean resumes immediately after the restore, but the orchestrator dials the new vsock connection afterwards. Output in between is lost without a pending buffer.
  - **The wake-up policy.** An evicted VM is restored only when the browser sends a message. A VM snapshotted mid-elaboration would hold the result until the user types again. The idle definition prevents this.

### Approaches considered

- **A pending buffer in the agent (output with no live connection waits and is delivered on reconnect):** this would cover every case in the table except bytes in transit. It is not needed if the orchestrator respects the idle definition. It is the first fallback if experiment (a) or (b) shows that A1 fails.
- **Holding one chunk and waiting on a `Condvar`, with the pipe buffering the rest:** the minimal form of a pending buffer.
- **Relying on the 64 KiB pipe buffer with `poll`:** rejected (see D11).

### Experiments that would settle A1

- **(a)** Initialize Lean, open a document, then send nothing for several minutes, and record whether Lean writes anything.
- **(b)** Elaborate one deliberately slow command and record the longest gap between Lean messages. Compare it with the C1 window.

### A2. One VM serves one Lean file session (added 2026-11-26)

- **Assumption:** each VM holds exactly one open Lean document at a time. A client that wants a second file gets a second VM.
- **Why it matters:**
  - Lean's watchdog starts **one worker process per open file**, and each worker loads its own imports. A VM sized for one file may run out of memory with several heavy files open.
  - Under A2, every sizing result so far applies directly. All of them measured one heavy (`import Lean`) document per VM.
- **What it implies for sizing (with Lean on pmem + DAX, E9a):**
  - One heavy session uses about 720 MiB of guest memory whatever `mem_size_mib` is: 729 MiB at 1024, 722 MiB at 2048, 658 MiB at 768 (guest-reported, balloon statistics).
  - **1024 MiB is therefore enough under A2, with about 300 MiB of headroom.** It is the size used by E9a, E10 and E11.
  - The E7/E9 sessions also open a small `Init` document before the heavy one, so the measured memory slightly *overstates* a strict one-file session (inferred).
- **Still untested, even under A2:**
  - larger imports (for example Mathlib);
  - memory-heavy elaboration (large `simp` or `decide` proofs, `#eval` on large data).
  - With `vm.overcommit_memory = 1` (D21), running out of memory ends in the OOM killer stopping a process, most likely the Lean worker, not in a refused allocation.
- **Not enforced:** the agent is a pure byte pipe (D1), so nothing in the guest stops a client from sending a second `textDocument/didOpen`. A2 is a contract on the client and orchestrator side. If it has to be enforced, that belongs outside the agent, to keep D1.
- **Relation to the architecture:** arch 0.2.0 already has one VM per **client**. A2 narrows that to one VM per **file session**.
- **Sources:**
  - LSP 3.17, `textDocument/didOpen`: https://microsoft.github.io/language-server-protocol/specifications/lsp/3.17/specification/#textDocument_didOpen
  - Lean 4 server architecture, watchdog and one worker per file: https://github.com/leanprover/lean4/blob/master/src/Lean/Server/README.md
  - Data: E9a results table (section 10), raw data `experiments/results/e9-20261125-234515/`.

### D24. When a guest runs out of memory, it fails fast: no swap inside the guest (2026-11-26)

- **Decision:** the guest gets **no swap**. If a session needs more memory than the VM has, the guest's out-of-memory (OOM) killer stops a process, and the session fails instead of slowing down. Revisit later if needed.
- **Why the guest cannot slow down gracefully anyway:**
  - **Thrashing** means the kernel repeatedly evicts pages and reads them back, so work slows but does not fail. That needs memory that can be evicted.
  - Lean's heap and elaborated state are **anonymous memory** (not backed by a file). Without swap, the kernel can only keep it in RAM or free it by killing the owner.
  - The only evictable guest memory is file-backed page cache, about **56 MiB** after a heavy session (E9a). With pmem + DAX, Lean's library and binary are mapped straight from the pmem device and take no guest RAM, so there is nothing of Lean's to evict.
  - The scripts configure no swap, so the guest has none (inferred; `swapon --show` in the guest would verify it).
- **Expected sequence when memory runs out (inferred, untested):**
  1. Lean allocates. Under `vm.overcommit_memory = 1` (D21) every allocation succeeds on paper; real pages are needed only when first touched.
  2. The kernel drops the small page cache: a brief slowdown at most.
  3. With nothing left to reclaim, the OOM killer stops the process with the highest OOM score, roughly the one using the most memory: the **Lean worker** for the open file.
  4. The Lean watchdog (`lean --server`) and the agent keep running. The watchdog should report the crashed worker to the editor, and reopening the file starts a new worker. The agent exits only if `lean --server` itself dies (D6).
- **Thrashing happens one level up, on the host.** A VM's RAM is anonymous memory of its Firecracker process. The host has swap (8 GiB zram), so under host pressure it can swap out parts of a VM, and the whole VM slows down without the guest knowing. So:
  - the guest out of memory → the Lean worker is killed, and the file crashes;
  - the host out of memory → the VM slows down, and nothing crashes.
- **Alternative considered:** swap inside the guest (zram or a swap disk), so that a session slows down instead of failing.
  - **Rejected for now.** A user waiting minutes on a thrashing VM is arguably worse than a fast, clear failure.
  - Firecracker's `mincore` Diff snapshot requires swap to be disabled, so guest swap would likely rule out the 721 MiB Diff (inferred from the snapshot docs).
  - Swapped pages would also hide memory from both the snapshot size and the sizing measurements.
- **Follow-ups (not done):**
  - verify the sequence above with a session that deliberately exhausts memory;
  - watch `oom_kill` in `GET /balloon/statistics` (section 9) so the host can see that a guest failed this way.
- **Sources:**
  - Linux kernel docs, out-of-memory handling and the OOM killer: https://docs.kernel.org/mm/oom.html (overview) and `oom_score` in https://docs.kernel.org/filesystems/proc.html
  - Linux kernel docs, overcommit accounting: https://docs.kernel.org/mm/overcommit-accounting.html
  - Firecracker v1.18.0 snapshot docs (`mincore` Diff needs swap disabled): https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/snapshotting/snapshot-support.md
  - Firecracker v1.18.0 pmem docs (DAX mapping): https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/pmem.md

---

## 6. Tests

All tests are deterministic Python scripts run against the built binary, `target/debug/lean-agent`, with Lean 4.36.0 on the agent's `PATH` (`~/.elan/bin`). The agent's stdin is always `/dev/null`, which checks that Lean's stdin is the agent's pipe and not the agent's own stdin.

### How the scripts work

- **LSP messages:**
  - Every message is framed as `Content-Length: <bytes>\r\n\r\n<json>`.
  - The reader parses frames from the stream and waits for a message matching a predicate, up to a timeout.
  - A wait fails with one of: `timed out`, `EOF` (the agent closed the connection), `ERR` (a socket error), or `BADFRAME` (a header without `Content-Length`).
- **The messages sent:**
  - `initialize` (id 1) with `{"processId": null, "rootUri": null, "capabilities": {}}`.
  - `initialized`.
  - `textDocument/didOpen` of `file:///tmp/agent_test_*.lean` containing `theorem bad : 1 = 2 := rfl`, which produces an error diagnostic.
  - `textDocument/hover` at line 0, character 9.
  - `textDocument/didChange` (version 2) replacing the text with `theorem good : 1 = 1 := rfl`, which produces no diagnostics.
- **Transport:**
  - **Unix socket runs:** a fresh socket path under `/tmp/claude-1000/`.
  - **vsock runs:** a random port from 20000 to 60000. The client connects to CID 1 over `vsock_loopback`. Readiness is detected with `ss -l --vsock`.
- **Cleanup:** every agent runs in its own process group and is killed with `SIGKILL` at the end. The scripts then check that no `lean` processes are left.

### Step 1: spawn and exit behaviour

| Case | Input | Expected |
|---|---|---|
| 1.1 agent keeps running | start the agent with a valid path or port, wait 3 s | still running |
| 1.2 listener exists (vsock run only) | as 1.1 | a vsock listener on the port (`ss -l --vsock`) |
| 1.3 Lean child exists | as 1.1 | a descendant process whose command line contains `lean` and `--server` |
| 1.4 Lean killed | `SIGKILL` to that `lean --server` process | the agent exits **non-zero** within 3 s, with a non-empty message on stderr |

**Dropped cases:** these ran in early iterations and were removed when the interface or scope changed.

| Case | Input | Expected | Why it was dropped |
|---|---|---|---|
| missing port, non-numeric `abc`, negative `-1`, too large `99999999999`, empty `''` | arguments for the original `<port>` interface | non-zero exit plus a stderr message, within 5 s | the interface changed to `<socket-path>` |
| missing path, empty path `''` | arguments for `<socket-path>` | non-zero exit plus a stderr message | out of scope by decision: the path or port is assumed valid (D2) |

### Step 2: one connection, both directions at once

Each case uses a fresh agent.

| Case | Input | Expected |
|---|---|---|
| 2.1 initialize response | send `initialize` and keep the connection open | a response with id 1 and a `result`, within 20 s |
| 2.2 unsolicited diagnostics | after 2.1, send `initialized` and `didOpen` of the bad theorem on the same connection | `textDocument/publishDiagnostics` for that URI with at least one diagnostic, within 60 s |
| 2.3 a later request on the same connection | after 2.2, send `hover` with id 2 | a response with id 2, within 30 s |
| 2.4 input split into 1-byte writes | new agent: send the `initialize` frame one byte per `send`, 2 ms apart | a response with id 1 and a `result`, within 20 s |

2.2 and 2.3 run only if the case before them passed.

### Step 3: reconnects keep the same session (relaxed spec, A1)

One agent is used for the whole sequence.

| Case | Input | Expected |
|---|---|---|
| 3.1 setup on connection 1 | `initialize`, then `initialized` plus `didOpen` of the bad theorem, then close | the initialize response, then diagnostics. If either is missing, the whole step fails as a setup failure. |
| 3.2 survives the disconnect | 0.5 s after each close | the agent (and therefore Lean) still running |
| 3.3 request after reconnect | connections 2, 3 and 4, each sending only `hover` with ids 20, 30, 40, with no `initialize` | a response with that id within 30 s |
| 3.4 same session | as 3.3 | the response has a `result`, not an `error`. The document is still open from connection 1. |
| 3.5 edits after reconnect | on connection 3, `didChange` version 2 to the good theorem | `publishDiagnostics` with version 2 and no diagnostics, within 60 s |

Output produced while no client is connected is **not** tested, by decision (A1).

### Results

| Date and binary | Transport | Step 1 | Step 2 | Step 3 |
|---|---|---|---|---|
| 2026-11-25 17:58 | Unix socket | pass | pass | pass |
| 2026-11-25 18:22 | vsock loopback (CID 1) | pass | pass | pass |

**Failures seen along the way:**

| Symptom | Cause | Decision |
|---|---|---|
| Step 1: invalid ports were accepted | port parsing was commented out | — |
| Step 1: the agent exited 0 when Lean was killed | the `Ok(status)` from `wait()` was ignored | D6 |
| Step 1: the agent did not exit when Lean was killed | Lean's exit was never observed | D6 |
| Step 2: EOF after 0.00 s | reading into an empty `Vec` | D9 |
| Step 2: timeout | `read_to_end` deadlock | D7 |
| Step 2: timeout | `io::copy` using `splice` | D8 |
| Step 2: EOF after `initialize` | the whole buffer was written, including `\x00` padding | D9 |

### Diagnostic experiments (not pass/fail tests)

| Experiment | Result | Used for |
|---|---|---|
| The same `initialize` frame sent straight to `lean --server` over stdio | Lean answered with `Content-Length: 1540 … "id":1,"result"`, which confirms the test frames are valid | checking the test harness |
| Garbage (`garbage that is not LSP\r\n\r\n`) straight to Lean vs. through the agent | Direct: `Watchdog error: … Invalid header field`, exit 1. Through the agent: nothing, so the bytes never reached Lean. | D8 |
| `ss -x` on the agent's socket, `/proc` file descriptors and `wchan`, and a gdb backtrace of all threads | The client → Lean thread was blocked in `splice()`, called from `io::copy`'s `kernel_copy`. | D8 |
| `os.splice` from a Unix socketpair into a pipe, with lengths 64 KiB, 1 MiB and `0x7ffff000` | It returned 27 bytes immediately each time, so `splice` alone works. | D8 (root cause still unknown) |
| One `initialize` frame forwarded into `lean --server` with `recv` + `write` vs. with `splice` | Both forwarded 142 bytes. `write`: Lean replied. `splice`: no reply within 10 s. | D8 |
| Agent stderr captured during step 2 | `No Content-Length field in header: [(\x00\x00…` | D9 |
| Garbage piped into `lean --server` with stdin kept open, and `initialize` with stdin kept open | The error is immediate, and `initialize` gets a response without needing EOF. So Lean does not wait for EOF. | ruling out a test artefact |

### Next step

- The interface is now vsock `<port>` (D2), tested over `vsock_loopback`.
- This does **not** test Firecracker's `CONNECT <port>\n` / `OK` handshake. The final check needs a real VM:
  1. put the agent and Lean in the guest;
  2. start the agent from the systemd unit;
  3. run an LSP session from the host through the Firecracker Unix socket.
- After a host reboot, run `sudo modprobe vsock_loopback` before running the vsock tests.

## 7. Memory experiments

These measurements feed into D19 (the VM's memory size) and into snapshot and density planning.

### Method

- **VM:** booted with `boot-dev-vm.sh 1` (now overridable: `MEM_SIZE_MIB=… VCPU_COUNT=…`), freshly booted for each run.
- **Driver:** `measure.py`, run as root on the host. It connects through `app.socket`, `CONNECT 5000`, and drives one LSP session step by step.
- **Knowing a step is finished:** after each `didOpen`, it sends Lean's `textDocument/waitForDiagnostics {uri, version}`, which returns once Lean has finished processing that version.
- **What is measured after each step** (2 s settle time), read over SSH from the guest:
  - `/proc/meminfo`: MemTotal, MemAvailable, Cached, AnonPages.
  - For every `lean` process, `/proc/<pid>/smaps_rollup`:
    - **RSS:** resident pages, including shared ones.
    - **PSS:** shared pages divided between the processes that share them.
    - **Anonymous:** private heap and stack memory.
  - The thread count of each process.
  - The host Firecracker process's `VmRSS`.
- **Peak:** during each document step, the guest is sampled about every 0.3 s.
- **Documents:**
  - A: `theorem a : 1 + 1 = 2 := rfl` (core library `Init` only).
  - B: `def b : Nat := 42` plus `#eval b` (`Init` only).
  - C: `import Lean` plus a `#check` (loads the 1.4 GB `Lean` library).

### Run 1: 2048 MiB, 2 vCPU (2026-11-26)

Guest MemTotal is 1991 MiB. "Used" means MemTotal minus MemAvailable. Lean processes are given as RSS / PSS / Anon in MiB, followed by the thread count.

| State | Guest used | Cached | Anon | Lean processes | Firecracker RSS (host) | Peak during step: used / sum of Lean RSS | Step time |
|---|---|---|---|---|---|---|---|
| S0 booted, no client | 430 | 203 | 215 | server 268/266/203, 5 threads | 562 | – | – |
| S1 `initialize` + `initialized` | 496 | 226 | 277 | server 333/331/267, 5 threads | 647 | – | – |
| S2 + doc A (Init) | 542 | 599 | 313 | server 329/296/263, 6 threads; worker 439/406/40, 8 threads | 1077 | 519 / 638 | 0.8 s |
| S3 + doc B (Init, 2 workers) | 604 | 600 | 356 | server 330/286/264; worker 439/228/40; worker 446/235/41 | 1143 | 575 / 927 | 0.4 s |
| S4 + doc C (`import Lean`) | 742 | 1289 | 447 | server 323/279/265; worker A 339/135/40; worker B 343/137/41; worker C 1257/1052/90 | 2030 | 729 / 2465 | 5.6 s |
| S5 closed B and C | 573 | 1289 | 315 | server 323/294/265; worker A 339/310/40 | 2030 | – | – |

### Observations (verified from this run)

1. **`lean --server` uses about 200 MiB of private memory before any client connects** (S0: 203 MiB anon). `initialize` adds about 65 MiB, bringing it to about 265 MiB, which then stays flat. This memory is in a base snapshot taken at S0.
2. **Workers are mostly file-backed.**
   - An `Init`-only worker has only about 40 MiB private memory. The rest of its roughly 440 MiB RSS is mapped `.olean` pages, which show up in guest `Cached`.
   - The `import Lean` worker has 90 MiB private memory and about 1.25 GiB RSS.
3. **Workers share `.olean` pages.**
   - With two `Init` workers (S3), each worker's PSS falls to about 230 MiB, and `Shared_Clean` rises to 399 MiB.
   - A second `Init`-only document costs only about 60 MiB of real memory: guest used goes from 542 to 604.
4. **Most guest memory is page cache.**
   - Opening the first `Init` document raised Cached by about 370 MiB. `import Lean` raised it by about 690 MiB more.
   - MemAvailable counts this as reclaimable, so "used" stays low (at most 742 MiB), even though the processes actively use those pages.
5. **The host pays for every page the guest has ever touched.**
   - Firecracker's RSS grew to 2030 MiB, about the whole guest, at S4.
   - It **did not shrink** after closing documents (S5), because guest memory is not returned to the host without something like a balloon device.
   - For density, the host cost per VM is therefore roughly the guest's highest memory use so far, not what it uses now.
6. **Timing:** an `Init` document is processed in 0.4–0.8 s, and `import Lean` takes 5.6 s, with a 2 vCPU guest and the image on virtio-block.
7. **Thread counts are small** (5–9 per process). The D19 thread-creation failure at 128 MiB was therefore about memory, not a thread limit (inferred).

### Hypotheses for the next runs (unverified)

- **Smallest working size:**
  - `Init`-only sessions need about 200 MiB for the guest OS, about 330 MiB of Lean private memory, and about 400 MiB of `Init` `.olean` working set, so roughly 900–1000 MiB.
  - `import Lean` needs about 700 MiB more, so roughly 1.6 GiB.
  - Below that, `.olean` pages could keep being evicted and re-read (slow, but working), or the guest could run out of memory and kill a process.
- **A test for this:** repeat this run at `MEM_SIZE_MIB=1024` and `768`, and record which steps finish, their step times, and any out-of-memory kills (`journalctl -k | grep -i oom` in the guest).

## 8. Idle-detection experiments

### Goal

- Find a signal, measurable **without parsing LSP**, that is true exactly when Lean is idle as defined in section 5 (I1–I5). The orchestrator can then snapshot safely.
- **Candidate signal:**
  - (a) Nothing in flight: Lean's stdout pipe is empty (`FIONREAD`), the connection's send queue is empty (`SIOCOUTQ`), and no client bytes are waiting for Lean.
  - (b) Lean is not computing: across **all** Lean processes, no running (`R`) or disk-wait (`D`) thread, and (almost) no CPU time, over a window *W*.
  - (c) Both hold for the whole window *W*.
- **Where it would run:** computed in the guest and reported on a separate vsock port. The LSP stream stays a pure pipe (D1).

### Common method

- **Setup:** a freshly booted VM (`boot-dev-vm.sh 1`, 2 vCPU, 2048 MiB), driven as root through `app.socket` / `CONNECT 5000`.
- **Guest sampler**, over SSH, about every 0.25 s:
  - the total CPU ticks (utime + stime; 1 tick = 10 ms) of every `lean` process;
  - the state of every thread of those processes (`/proc/<pid>/task/*/stat`).
- **Host side:** the arrival time of every message Lean sends is recorded.
- **Applying the signal:** `idle_at(W)` is true when the tick count did not change over the last *W* seconds **and** no sample in that window had a thread in `R` or `D`. (This is the strict, zero-tick version of (b).)
- **Scripts:** `idlecommon.py` and `e1.py` (in the session scratchpad; not in the repo).

### E1: silent elaboration (2026-11-26)

- **Input:**
  - A warm-up document (`theorem a : 1 + 1 = 2 := rfl`), waited until done, followed by 5 s of settling.
  - Then the document `def spin : Nat → Nat → Nat | 0, a => a | n+1, a => spin n (a+1)` with `#eval spin 200000000`, which is pure CPU work (about 20 s on the host). Completion is detected with `waitForDiagnostics`, and sampling continues for 15 s afterwards.

**Results (verified):**

| Measurement | Value |
|---|---|
| Elaboration time (`didOpen` → `waitForDiagnostics` reply) | 21.5 s |
| Messages Lean sent during it | 48: `$/lean/fileProgress` ×16, `textDocument/publishDiagnostics` ×3, `workspace/semanticTokens/refresh` ×18, `workspace/inlayHint/refresh` ×10, plus 1 response |
| Longest gap with no output during elaboration | **2.0 s** |
| Samples during elaboration with a thread in `R` | 76 of 76 |
| Samples with a thread in `D` | 0 |
| Peak Lean processes / threads | 3 (server + 2 workers) / 26 |
| False "idle" during elaboration, for W = 0.5, 1, 2, 5 s | **0, 0, 0, 0** |
| First "idle" after completion, for W = 0.5, 1, 2, 5 s | 0.6, 1.1, 2.1, 8.6 s |
| Idle → busy flips in the 15 s after completion, for W = 0.5, 1, 2, 5 s | 2, 2, 2, 1 |
| Warm and idle before the experiment (4 s) | ticks 297 → 298; 0 of 17 samples with `R`/`D` |
| Messages from Lean after completion (15 s) | none |

**Findings:**

1. **The thread-state signal was correct for silent CPU work.**
   - Every sample during elaboration had a running thread.
   - None of the windows tested ever reported "idle" while Lean was working.
2. **Lean was not silent while busy.**
   - During one long `#eval`, it still sent a message at least every 2.0 s: progress notifications and refresh requests.
   - So for *this* workload, C1 (no bytes relayed for an idle period much longer than 2 s) would also have prevented a snapshot.
   - Whether that holds for every kind of long command is **unverified** (only one workload was tested).
3. **An idle Lean still uses a little CPU.**
   - After completion, all threads stayed asleep (`S`), but the tick counter rose by 1 (10 ms) about every 6 s, with no messages.
   - That background activity is what flipped the strict zero-tick signal back to "busy".
   - **Consequence:** criterion (b) needs a **threshold**, not "zero ticks".
     - Busy: about 100 ticks/s, one full core, during `spin`.
     - Idle: about 0.17 ticks/s.
     - So a threshold of, for example, under 2% of one core over *W*, plus no `R`/`D` samples, separates them by orders of magnitude.
     - This has to be confirmed by E2 over a longer idle period.
4. **Lean sends server-to-client *requests*:** `client/registerCapability`, `workspace/semanticTokens/refresh` and `workspace/inlayHint/refresh`.
   - The test client never answered them, so in this run they stayed pending. That is the I3 case.
   - A real browser client must answer them (the LSP spec requires a response to every request), which closes I3 within milliseconds.
   - Whether Lean waits on, or retries, an unanswered refresh request is **unverified**.

**Preliminary observation on imports (from E1's warm-up document, not a dedicated test):**

- The warm-up document implicitly imports `Init`. It took 0.75 s from the `initialize` reply to the `waitForDiagnostics` reply.
- In that time CPU rose by 46 ticks, and a thread was in `R` in all 3 samples during it. No `D` was seen.
- Too few samples, and `Init` is too small, to settle whether import I/O can look idle. That is what E3 tests.

### E2: true idleness (2026-11-26)

- **Input:** a freshly booted VM. The client answers every server-to-client request with `{"result": null}`, as a real client must.
  - **E2a:** 60 s right after boot, with no client: `lean --server` running but not yet initialized.
  - **E2b:** then `initialize`, `initialized`, one `didOpen` (`theorem a : 1 + 1 = 2 := rfl`, `def b : Nat := 42`, `#eval b`), waited until done. Then 300 s with the client connected and silent.

**Results (verified):**

| | E2a: booted, not initialized | E2b: warm idle, client connected |
|---|---|---|
| Duration / samples | 60 s / 268 | 300 s / 1199 |
| Lean processes / threads | 1 / 4 | 2 / 15 |
| CPU | **0 ticks (0%)** | 20 ticks = **0.067 %** of one core |
| Most CPU in any 5 s window | 0 ticks | **2 ticks** (20 ms) |
| Gap between tick events | – | 0.5 s minimum, 35.8 s maximum |
| Samples with a thread in `R` or `D` | **0** | 5 of 1199 (brief, matching the tick events) |
| Messages Lean sent on its own | none (not connected) | 14, all in the first **17.1 s**, then **none for the remaining ~283 s** |

**Messages after completion (E2b):**

- In the 2 s after `waitForDiagnostics` returned, Lean sent `workspace/inlayHint/refresh` every 0.5 s and `workspace/semanticTokens/refresh`.
- After that it sent `workspace/semanticTokens/refresh` every 2 s, with the last one at 17.1 s.
- Every one was answered with `null`. Why Lean keeps refreshing for about 17 s is **unverified**.
- Server-to-client requests seen in total: `client/registerCapability`, `workspace/inlayHint/refresh`, `workspace/semanticTokens/refresh`.

**Findings:**

1. **An uninitialized `lean --server` is completely idle:** 0 ticks and no `R`/`D` in 60 s.
   - This answers the arch 0.2.0 open question ("does `lean --server` sit fully idle before `initialize`?"): yes, from the start of E2a, shortly after boot.
   - So the base snapshot can be taken as soon as the agent and Lean are up.
2. **A warm idle Lean settles after about 17 s.**
   - After finishing a document, it keeps sending refresh requests for about 17 s.
   - After that, it sent **nothing on its own for about 283 s**.
   - This is evidence for the doc's experiment (a): an idle Lean does not emit spontaneous messages once settled. That makes the I3 risk small (one 5-minute run).
3. **Calibrating the CPU threshold:**
   - The idle background CPU peaked at 2 ticks in any 5 s window.
   - In E1, busy work used about 100 ticks/s, so about 500 per 5 s.
   - **Candidate rule:** "idle" when Lean's CPU over a 5 s window is ≤ 10 ticks (2% of one core). That leaves a 5× margin over the idle maximum and a 50× margin under busy.
4. **Momentary `R` samples happen while idle** (5 of 1199, coinciding with background ticks).
   - So "no `R`/`D` sample anywhere in the window" would flap, the same way zero ticks did in E1.
   - Use the CPU threshold as the computation criterion, and keep `D` as a separate disk-wait check, to be decided after E3.
5. **For C1 (silence on the connection):** the silence window has to be longer than the roughly 17 s refresh tail after the last edit. Otherwise it never passes. A window of 30–60 s clears it.

### E3: waiting on disk during a cold `import Lean` (2026-11-26)

- **Input:**
  - A freshly booted VM, with no document opened before, so the guest page cache is cold. The client answers server-to-client requests.
  - `initialize`, then `didOpen` of `import Lean` / `open Lean in` / ``#check (Expr.const `Nat [] : Expr)``, waited until done.
  - 25 s of observation afterwards.
- **Sampling:** about 10 Hz (median 87 ms). Each sample records CPU ticks, thread states, and sectors read on the guest's `vd*` disks (`/proc/diskstats`).

**Results (verified):**

| Measurement | Value |
|---|---|
| Load time (`didOpen` → `waitForDiagnostics` reply) | 3.38 s |
| CPU during load | 187 ticks = 55% of one core |
| Read from disk during load | 1689 MiB (about 500 MiB/s) |
| Samples with a thread in `D` / in `R` / neither | 12 / 20 / 2 (of 34) |
| Longest stretch with **no CPU tick** during load | **0.14 s** |
| Longest stretch with **no message from Lean** during load | **0.50 s** |
| False "idle" during load, rule "CPU over 5 s ≤ 10 ticks" | **0** |
| False "idle" during load, rule "CPU over 2 s ≤ 4 ticks" | **0** |
| False "idle" during load, rule "CPU over 1 s ≤ 2 ticks" | **0** |
| After load: first "idle" under the 5 s / 10-tick rule | 5.1 s, the earliest possible with a 5 s window |
| Messages after load | 13 in 25 s, the last at 16.7 s (the same refresh tail as in E2) |

**Findings:**

1. **Lean does wait on disk while importing:** a third of the samples had a thread in `D`.
   - But it never waits *only* on disk for long. CPU kept ticking, with the longest gap 0.14 s.
   - So the CPU threshold never mistook loading for idle, even with a 1 s window.
2. **Loading is not quiet on the connection either:** the longest gap with no message was 0.5 s.
3. **The refresh tail after finishing a document is consistent:** about 17 s in both E2 and E3.
4. **Caveat:** the image was likely in the **host's** page cache, because it has been read on many boots. That explains the roughly 500 MiB/s reads.
   - With a cold host cache, or a slower host disk, the `D` stretches would be longer.
   - Whether the 0.14 s no-CPU gap stays far below the window in that case is **unverified**.
   - To test it: drop the host cache first (`sync; echo 3 | sudo tee /proc/sys/vm/drop_caches`) and repeat E3.

### Conclusion so far: the idle signal

The verified evidence from E1–E3 supports this rule. It is computed in the guest, except (c), which the orchestrator sees itself.

**"Idle" when all of the following hold:**

| # | Condition | Evidence |
|---|---|---|
| (a) | **CPU:** all Lean processes together used ≤ 10 ticks (2% of one core) in the last 5 s | idle maximum 2 ticks per 5 s (E2); busy about 500 per 5 s (E1); 0 false idle during computation (E1) and during disk-heavy loading (E3) |
| (b) | **No thread in `D` for the whole window** | cheap insurance for cold-disk cases (E3 caveat). `D` never occurred while idle (E2) |
| (c) | **Connection silent** (no bytes in either direction) for ≥ 30 s | while busy, Lean sends at least every 2.0 s (E1) and 0.5 s (E3). It stops about 17 s after finishing a document (E2, E3) |
| (d) | **Nothing in flight:** the stdout pipe is empty (`FIONREAD`) and the connection's send queue is empty (`SIOCOUTQ`) | **not measured**. Exact by construction |

**Remaining risks:**

- **I3, messages Lean starts on its own:** none were seen in about 283 s of settled idle (E2). This is evidence, not a guarantee.
- **A cold host disk:** see the E3 caveat.
- **Other workloads:** E1 used one computation (`#eval`). Tactic-heavy proofs (`simp`, `decide`) are untested, though (a) depends only on CPU use, not on the kind of work.
- **A base snapshot before `initialize` is safe:** an uninitialized Lean is fully idle (E2a).

## 9. Host-side idle signals: inventory (Firecracker v1.18.0)

- **Why look at the host side:** the guest runs untrusted player code, so an in-guest idle reporter can be made to lie. A "busy" lie prevents eviction (a resource denial of service); an "idle" lie only harms the guest's own session. Host-side signals cannot be faked by the guest, except for the balloon statistics, which the guest reports itself.
- **Sources** (2026-11-26):
  - v1.18.0 `firecracker.yaml` (swagger);
  - `docs/metrics.md`, `docs/ballooning.md`, `docs/prod-host-setup.md`;
  - the source files `src/vmm/src/logger/metrics.rs` and the per-device `metrics.rs` files (block, vsock, net, balloon, pmem, serial);
  - Context7 (`/firecracker-microvm/firecracker/v1.18.0`).
  - Tavily was not available in this session.

### How metrics are delivered (docs + source, verified)

- Configure before boot with `PUT /metrics {"metrics_path": …}`. The path can be a file or a named pipe.
- A JSON line is written every 60 s, or on demand with `PUT /actions {"action_type": "FlushMetrics"}`.
- Counters (`SharedIncMetric`) report the **change since the previous flush**: writing a counter resets it (`metrics.rs`, `impl Serialize for SharedIncMetric`). Store metrics (`SharedStoreMetric`) report the current value.
- `boot-dev-vm.sh` now configures `/metrics.json` inside the chroot.
- It also configures a balloon device that does not inflate (`amount_mib` 0, `stats_polling_interval_s` 1), only to obtain guest memory statistics.

### Inventory

| Source | Signal | What it indicates | Usefulness for idle detection | Status |
|---|---|---|---|---|
| Metrics `vcpu` | `exit_io_in`, `exit_io_out`, `exit_mmio_read`, `exit_mmio_write` (+ `*_agg` min / max / sum in µs) | vCPU exits to Firecracker for device I/O | **Pure computation runs inside KVM with no exits**, so these may stay flat while Lean computes. KVM halt exits are **not** exposed. | E4 tests it |
| Metrics `interrupts` | `triggers`, `config_updates` | interrupts injected into the guest by devices | follows device I/O, not computation | E4 records it |
| Metrics `block_<drive_id>` (`block_lean`, `block_rootfs`, `block_app`) | `read_bytes`, `read_count`, `write_bytes`, `write_count`, `queue_event_count`, `flush_count`, `read_agg` / `write_agg` | disk activity per drive | the host-side version of the disk-wait check (`D`): a cold `import Lean` reads from `block_lean` | E4 records it |
| Metrics `vsock` | `rx_bytes_count`, `tx_bytes_count`, `rx_packets_count`, `tx_packets_count`, `conns_added`, `conns_killed`, `conns_removed`, queue event counts | traffic on the LSP connection | the same information as the orchestrator's connection-silence check (C1/(c)) | E4 records it |
| Metrics `net_<iface>` | `rx_bytes_count`, `tx_bytes_count`, packet counts | guest network traffic | Lean does not use the network, so this mostly shows SSH or other noise | E4 records it |
| Metrics `uart` | `write_count`, `read_count` | serial console output | guest kernel and console activity only | E4 records it |
| Metrics `latencies_us` | `pause_vm`, `full_create_snapshot`, `load_snapshot`, … | how long snapshot and pause operations take | not for idle detection, but useful for snapshot cost | later |
| Metrics `balloon` | `stats_updates_count`, `inflate_count`, `free_page_report_*`, `free_page_hint_*` | balloon device activity | only shows the device itself working | – |
| Metrics `api_server`, `seccomp`, `signals`, `logger`, `mmds`, `vmm`, `entropy`, `pmem_*`, memory hotplug | VMM bookkeeping and device-specific counts | – | not related to guest work (`entropy` and `pmem` apply only if those devices are attached) | – |
| `GET /balloon/statistics` (needs a balloon device configured before boot with `stats_polling_interval_s` ≥ 1) | `minor_faults`, `major_faults`, `free_memory`, `available_memory`, `disk_caches`, `swap_in/out`, `oom_kill`, `alloc_stall`, `*_scan`, `*_reclaim` | **guest-reported** memory activity | page faults rise while Lean allocates or maps `.olean` files. But the guest driver supplies these values, so a compromised guest can fake them | E4 records it |
| `GET /` | `state`: Not started / Running / Paused | lifecycle only | – | – |
| `GET /vm/config`, `GET /machine-config` | configuration | – | – | – |
| **Not API:** `/proc/<firecracker pid>/task/<fc_vcpu N>/stat` | CPU time of each vCPU thread (readable without root) | real CPU consumed by the guest, including the guest kernel | the host-side version of the CPU check (a). Noise from the guest OS is unmeasured | E4 records it |
| **Not API:** cgroup `cpu.stat` | `usage_usec` | CPU of everything in the cgroup | **Currently unusable:** Firecracker runs in the `sudo` session scope (`user.slice/user-0.slice/session-*.scope`), not in a per-VM cgroup. The jailer creates one only when `--cgroup` options are passed. | finding |
| **Not API:** KVM debugfs `/sys/kernel/debug/kvm/<pid>-<fd>/` | `halt_exits`, `halt_wakeup`, `exits`, … | whether the guest's vCPUs are halted (truly idle) or running | potentially the most direct "the guest is idle" signal. It needs root and debugfs | E4 records it if readable |

### Guest kernel support

- `vmlinux-6.18.62` contains the `virtio_balloon` driver (`virtio_balloon_driver_init`), so balloon statistics should work.

### E4: host-side signals only (2026-11-26)

- **Input:**
  - A freshly booted VM (2 vCPU, 2048 MiB), with metrics and the statistics-only balloon configured before boot.
  - **No SSH into the guest.**
  - The host sends `FlushMetrics` about every 0.5 s and reads each new metrics line, together with `GET /balloon/statistics`, the `fc_vcpu` threads' CPU time from `/proc`, and KVM debugfs (`/sys/kernel/debug/kvm/<pid>-<fd>/{exits,halt_exits}`, read as root).
- **Phases, in one session:**

| Phase | Duration | What happens |
|---|---|---|
| P0 | 30 s | booted, no client, Lean not initialized |
| P1 | – | `initialize` |
| P2 | 0.9 s | open a document with no imports (`Init` only) |
| P3 | 40 s | warm idle |
| P4 | 2.6 s | cold `import Lean` |
| P5 | 40 s | idle, including the refresh tail |
| P6 | 20.8 s | `#eval spin 200000000` |
| P7 | 40 s | idle |

- **Raw output:** `report` in the repository root (the tables plus a `RAW` JSON line).

**Per-interval rates (about 0.5 s intervals): min / mean / max per phase (verified):**

| Signal | P0 idle, not initialized | P3 warm idle | P4 import | P5 idle | P6 spin | P7 idle |
|---|---|---|---|---|---|---|
| vCPU threads CPU, % of one core (**/proc, not API**) | 0 / 0.1 / 2.0 | 0 / 0.4 / 4.0 | 169.5 / 182.5 / 187.5 | 0 / 0.7 / 10.0 | **97.7** / 100.1 / 103.7 | 0 / 0.6 / 4.0 |
| API `vcpu.exit_io_*` + `exit_mmio_*` per s | 0 | 0 | **0** | 0 | **0** | 0 |
| API exit handling time (`*_agg.sum_us`) | 0 | 0 | 0 | 0 | 0 | 0 |
| API `interrupts.triggers` per s | 0 / 1.6 / 17.9 | 0 / 2.5 / 12 | 3930 / 10368 / 17331 | 0 / 43.5 / 3260 | **0** / 62.7 / 2354 | 0 / 1.1 / 8 |
| API `block_lean.read_bytes`, MiB/s | 0 | 0 | 91.6 / 523 / 824 | 0 / 1.8 / 138 | 0 / 1.5 / 60 | 0 |
| API `vsock` rx + tx, bytes/s | 0 | 0 / 70 / 608 | 303 / 822 / 2378 | 0 / 127 / 5706 | **0** / 435 / 11570 | 0 / 39 / 2793 |
| API `uart.write_count` | 0 | 0 | 0 | 0 | 0 | 0 |
| Balloon guest minor faults per s (**guest-reported**) | 0 | 0 / 252 / **19754** | 0 / 17965 / 40896 | 0 / 22 / 1619 | **0** / 894 / 35530 | 0 |
| KVM `halt_exits` per s (**debugfs, not API**) | 4 / 17 / 84 | 22 / 44 / 102 | 12145 / 19817 / 32744 | 44 / 61 / 122 | 82 / 98 / 124 | 60 / 73 / 94 |
| KVM `exits` per s (**debugfs, not API**) | 12 / 73 / 1278 | 64 / 139 / 1160 | 99089 / 114019 / 148620 | 120 / 552 / **14803** | 2459 / 2558 / 2695 | 173 / 218 / 287 |

**The same signals over sliding windows, computed from the raw data.** Ranges are the minimum..maximum over windows that lie entirely inside one phase:

| Signal | Window | Highest when idle (P0, P3, P5, P7) | Lowest when busy (P6, silent computation) | Separation |
|---|---|---|---|---|
| vCPU threads CPU, % (/proc) | 5 s | **1.8** | **99.7** | about 55×, clean |
| vCPU threads CPU, % (/proc) | 2 s | 4.0 | 99.0 | about 25×, clean |
| KVM `exits` per s | 5 s | 1860 (P5) | 2532 | 1.4×, **too close** |
| KVM `halt_exits` per s | 5 s | 86 | 92 | **overlap** |
| vsock rx bytes/s | 5 s | 144 (refresh tail) | 29 | busy is never silent for 5 s; idle is not always silent either |
| API vCPU I/O exits per s | 5 s | 0 | 0 | **no signal** |

**Findings:**

1. **The Firecracker API has no signal for silent computation.**
   - The API's vCPU exit counters stayed at **0 in every phase**, even during the cold import (824 MiB/s of disk reads), so in this configuration they count nothing at all.
   - A probable cause, **unverified**: with `--enable-pci`, the virtio devices may notify Firecracker through paths these counters do not cover (for example KVM `ioeventfd`).
   - Interrupts, vsock bytes, disk reads and balloon page faults all drop to 0 in some intervals during `spin`, so none of them proves "busy".
2. **The decisive host-side signal is the vCPU threads' CPU time from `/proc`.** It is not part of the API, but it is on the host, readable without root, and cannot be lowered by the guest.
   - Over 5 s windows: idle at most **1.8%** of one core, silent computation at least **99.7%**.
   - The guest OS's background CPU (P0, P3, P7) stayed under 1% over 5 s.
   - So the earlier concern about noise from the whole guest (section 8, "noise") is answered.
3. **The KVM debugfs counters are not usable on their own.**
   - `halt_exits` overlaps between idle and busy.
   - `exits` separates by only 1.4×, and bursts above 14,000/s while idle right after an import (P5).
4. **vsock traffic confirms the connection-silence rule (c).**
   - During silent computation, no 5 s window was without traffic (at least 29 B/s), which matches E1's longest gap of 2.0 s.
   - While idle, traffic appears during the refresh tail. So the silence window must be longer than about 17 s (≥ 30 s).
5. **Disk reads (`block_lean`) show imports clearly** (91–824 MiB/s), but CPU is also high then. On this host, disk adds no information beyond CPU. It remains insurance for a cold host disk (see the E3 caveat).
6. **The balloon statistics are guest-reported and spiky** (19,754 faults/s in one interval during warm idle, 0 in some `spin` intervals). They are not useful for idle detection.

### Recommended host-side idle rule (from E1–E4)

The orchestrator snapshots a VM only when **all** of the following hold:

| # | Condition | Measured where | Evidence |
|---|---|---|---|
| H1 | The CPU time of the `fc_vcpu` threads together is **≤ 10% of one core over the last 5 s** | host `/proc/<firecracker pid>/task/*/stat` (not API) | idle at most 1.8%, busy at least 99.7% (E4); the same pattern inside the guest (E1–E3) |
| H2 | **No bytes on the LSP connection in either direction for ≥ 30 s** | the orchestrator's own relay, or API `vsock` metrics | while busy, Lean sends at least every 2 s; the refresh tail lasts about 17 s (E1–E4) |
| H3 (optional) | **No reads on `block_lean`** over the same 5 s | API metrics | insurance for a cold host disk, untested (E3 caveat) |

### E5: host and guest signals in the same run (2026-11-26)

- **Input:** a freshly booted VM with metrics enabled.
  - **Guest side:** a logger inside the guest, started over SSH, after which SSH disconnected for the whole run. About 3 times a second it reads the `app.service` cgroup's `cpu.stat` (`usage_usec`), which covers the agent, `lean --server` and every worker, and counts that cgroup's threads in `R` and `D`.
  - **Host side:** as in E4.
  - The guest clock was about 0.13 s behind the host's. E5 measured this at the start and end and corrected for it.
- **Workloads**, each followed by 40 s of idle:
  - an `Init`-only document;
  - a cold `import Lean`;
  - `#eval spin 200000000`;
  - **new:** `example : ∀ a b : Fin 150, a + b = b + a := by decide` (tactic and kernel work, about 10 s on the host).
- **Raw output:** `report` in the repository root (it replaced the E4 output). Raw JSON: `e5_raw.json` in the session scratchpad.

**Results over 5 s windows (verified):**

| Phase | Job time | Guest cgroup CPU, % of one core | Host vCPU CPU, % (**inflated, see below**) | Guest samples with `D` |
|---|---|---|---|---|
| P0 idle, not initialized | – | 0.0..0.7 | 11.5..12.8 | 0 |
| P2 `Init`-only document | 1.0 s | (job shorter than the window) | – | 1 |
| P3 idle | – | 0.1..0.4 | 22.1..24.3 | 0 |
| P4 cold `import Lean` | 3.9 s | (job shorter than the window) | – | 7 |
| P5 idle | – | 0.1..0.2 | 23.7..33.2 | 0 |
| P6 `#eval spin` | 20.8 s | **99.6..100.2** | 122.3..124.1 | 0 |
| P7 idle | – | 0.1..0.2 | 39.0..42.5 | 0 |
| P8 `decide` over `Fin 150` | 12.3 s | **99.5..100.1** | 129.4..135.8 | 0 |
| P9 idle | – | 0.2..0.7 | 44.8..51.2 | 0 |

**Rules compared at the 10% threshold:**

| Rule | "Idle" while Lean busy | Time to "idle" after each job (P2, P4, P6, P8) | Flips in settled idle |
|---|---|---|---|
| Guest: cgroup CPU ≤ 10% and no `D` | **7, all 0.06–0.56 s into a job** | 4.7, 4.6, 4.5, 4.5 s | 0 |
| Host H1 | 0 | never (the baseline was inflated) | 0 |
| Host H1 + H2 (silence ≥ 30 s) | **0** | never at 10%. At 50%: never, never, 30.2, 38.0 s | 0 |

**The measurement artefact (verified):**

- The host vCPU CPU while idle **rose phase by phase** (12 → 23 → 33 → 42 → 51%).
- Cause: the guest logger starts `sed` and `cut` for every thread in the cgroup, 4 times a second. As documents were opened, the thread count grew from 4 to **45**, so the logger's own CPU grew with it. The logger runs outside `app.service`, so the guest reading excludes it, but the host sees all guest CPU.
- **Confirmed afterwards:** with the logger stopped, on the same VM still holding 45 threads and 4 open documents, the host vCPU CPU was **6 ticks in 10 s = 0.6%**.
- So **E5's host-side figures are invalid**, and **E4 remains the valid host measurement** (idle at most 1.8%, busy at least 99.7%).
- Lesson: anything that observes the guest from inside it is visible to the host-side CPU signal.

**Findings:**

1. **The guest-side CPU signal separates cleanly on both kinds of computation:** idle at most 0.7%, `#eval` and tactic or kernel `decide` work both at least 99.5%. A CPU rule therefore covers tactic proofs as well as `#eval`.
2. **`D` (waiting on disk) appears only while loading** (7 samples during the cold import, 1 during the `Init` document), never while idle.
3. **Every CPU-window rule is blind at the start of a job.**
   - The guest rule reported "idle" up to 0.56 s into a job, because the 5 s window still held mostly idle time. H1 on the host has the same weakness, since it is the same kind of window.
   - **H2 closes the gap:** a job starts only when the client sends something, which breaks the silence immediately. H1 + H2 had 0 false idle.
   - The snapshot procedure's hold, pause and re-check sequence closes the remaining race.
4. **Time to "idle":**
   - A CPU-only rule reaches "idle" about 4.5 s after a job (5 s window).
   - Any rule that includes H2 is held back by the 30 s silence requirement, which exists because of Lean's roughly 17 s refresh tail.

### D21. The guest runs with `vm.overcommit_memory = 1`

- **Decision:** the rootfs build (`setup-dev-vm.sh`, build stage) writes `/etc/sysctl.d/90-overcommit.conf` containing `vm.overcommit_memory = 1`.
- **Rationale:** `lean --server` reserves 1 GiB of address space in one request at startup. Under the default heuristic mode, guests with less than about 1.5 GiB of RAM refuse that reservation and Lean exits (E7 finding 5, verified). Mode 1 makes VMs smaller than 1.5 GiB possible, which shrinks memory use and Full snapshot size.
- **Approaches considered:**
  - `lean --tstack=…`: did not help. The reservation is not the thread stack size (verified).
  - `vm.overcommit_memory = 2` (strict): would refuse even more.
  - Larger VMs only: rejected because of the memory and SSD cost (sections 7 and 10).
- **Trade-off:** reservations are no longer refused up front. Real memory exhaustion triggers the guest OOM killer instead, ending that client's Lean session (the agent exits, D6).
- **Status:** **verified.** After the rootfs was rebuilt with this setting, Lean started at 1024 and 768 MiB in all four E7 re-runs (runs 3–6). See "E7: the VM-size and snapshot baseline".

### D20. Idle detection is done on the host; the agent stays a pure pipe

- **Decision:** the orchestrator decides idleness from host-side signals (H1–H3). The agent gets no status port and no idle logic.
- **Rationale:**
  - It cannot be faked by the guest.
  - No guest code changes: an in-guest reporter would roughly triple the agent's size, adding a second listener, a sampler thread, cgroup or `/proc` parsing, and `unsafe` `ioctl` calls.
  - The policy (thresholds) can change without rebuilding the guest.
  - The measured separation is large enough (about 55× over 5 s, E4).
- **What each part relies on:** not all of it is the Firecracker API.
  - H1 (CPU) comes from the **Linux `/proc` interface**, a stable kernel ABI. It also depends on Firecracker's **thread names** (`fc_vcpu N`), which are an implementation detail and could change between Firecracker versions.
    - Mitigation: re-run the E4 check whenever Firecracker is upgraded.
    - Alternative: give each VM its own cgroup (jailer `--cgroup` options) and read its `cpu.stat`. That needs no thread names, but it also counts Firecracker's own VMM threads.
  - H2 (connection silence) uses the orchestrator's own relay, or the API's `vsock` metrics.
  - H3 (disk) uses the API's `block_lean` metrics.
- **Approaches considered:**
  - **An in-guest reporter with the full rule:** more accurate (about 250× separation, and exact in-flight checks), but the guest can fake it and it is the most complex.
  - **An in-guest reporter with raw numbers only:** about 150 lines, but the guest can still fake it.
  - **The Firecracker API alone:** rejected. Its vCPU exit counters stayed at 0 throughout E4, and none of its counters proves "busy" during silent computation.

**Known gaps:**

- **Bytes in flight inside the guest** (Lean's stdout pipe) cannot be seen from the host. After 30 s of silence (H2) this is very unlikely.
- **A guest that burns CPU on purpose** never looks idle, so it is never evicted. Limiting that needs a separate policy, such as a CPU quota or a maximum session length. Out of scope here.
- **Measurement setup:** the `fc_vcpu` thread names and `/proc` access depend on running Firecracker as a host process, as now. A per-VM cgroup (jailer `--cgroup` options) would give the same data as one `cpu.stat`.

### D25. Idle detection stays on the host (D20 kept); "safe to evict" and "worth evicting" are separate questions (2026-11-26)

- **Decision:**
  - Keep D20: the host decides idleness with H1 (vCPU time) + H2 (30 s of silence). From the last result to "safe to snapshot" takes about **47 s**, and that is acceptable.
  - Faster, LSP-aware detection (on the host or in the agent) is **not pursued for now**.
  - Detection only answers "is it **safe** to evict?". Whether it is **worth** evicting is a separate host policy, because every eviction has a real cost.
- **How the 47 s breaks down** (derived from E1–E4 and E7/E9a/E11, not measured end to end):

| Time after the user's edit | What happens | H1 (CPU ≤ 10% over 5 s) | H2 (30 s silence) |
|---|---|---|---|
| 0 → ~0.2 s | Lean re-checks the file (typical edit ~205 ms; first `import Lean` 1.5–1.8 s) and sends a message at least every 2 s | fails | fails |
| ~0.2 → ~17 s | **refresh tail:** Lean sends `semanticTokens/refresh` / `inlayHint/refresh` requests about every 2 s; the client's answers are bytes too | passes from ~5 s | reset by every message |
| ~17 s | last refresh request; the connection goes quiet | passes | 30 s clock starts |
| **~47 s** | both conditions hold: safe to snapshot | passes | passes |
| +0.4–0.7 s | pause + snapshot (Full 539–721 ms, `mincore` Diff 444 ms) | | |

  - H2's 30 s window is about 64% of the wait and the refresh tail about 36%. H1 adds nothing unless Lean computes silently.
- **Why not faster detection (the discussion that led here):**
  1. **Moving detection into the guest does not make it faster by itself.** The bottleneck is H2, a stand-in for "no request open, nothing in transit". Exact answers need LSP awareness: tracking request ids in both directions (I1, I3) and Lean's `$/lean/fileProgress` for finished files (I2). That could run on the host relay or in the agent.
  2. **Agent-side detection can be made safe but not trustworthy.** Users run arbitrary code in the guest (`#eval` can run IO), and the agent would reason about Lean output the user controls. So the signal can be faked. That is acceptable if the signal is **advisory**: a false "idle" only hurts the liar's own session (one VM per client), and false "busy" or snapshot spam are handled by host limits (snapshot rate limit, maximum session length, eviction under memory pressure). The host's parser for the status channel would be the real attack surface, so it must stay tiny and fixed-format.
  3. **So the trade-off was separation of concerns and capability vs agent complexity**, with security handled by the same host limits either way.
     - **For the agent:** the orchestrator would manage only VMs. And the agent could *cooperate* with a snapshot (stop reading Lean's stdout so Lean's output waits in the pipe, which is in guest memory and in the snapshot), closing A1's loss window. That idea is untested.
     - **Against:** an agent about 3× larger, D1 and arch 0.2.0's "agent and orchestrator know nothing about LSP" both change, and any policy change in the guest needs a new base snapshot.
  4. **What settled it: faster detection mostly buys more evictions, and each one is expensive.** One cycle writes ~1 GiB (Full) or ~720 MiB (Diff) before compression, takes 0.4–0.7 s of host work, and adds +16–22 ms (warm) to +200–420 ms (cold) to the user's next edit. The snapshot also sits in the host page cache at first, so a quick eviction frees little memory.
- **Rough SSD-wear example** (50 users; ~1 GiB per eviction before compression; the drive's endurance is **assumed** at ~300 TB written, typical for a 512 GB consumer SSD, not looked up):

| Eviction trigger | Evictions per hour (assumed) | Written per day | ~300 TBW drive lasts |
|---|---|---|---|
| ~1 s after idle (every thinking pause, ~20 per user per hour) | 1000 | ~24 TiB | ~2 weeks |
| ~47 s after idle (H1 + H2, ~5 per user per hour) | 250 | ~6 TiB | ~2 months |
| 10 min after idle (~1 per user per hour) | 50 | ~1.2 TiB | ~8 months |
| only under host memory pressure | load-dependent | far less | years (inferred) |

  - btrfs zstd compression could reduce these considerably, since untouched guest memory is zeros. **E8 measures the bytes that actually reach the SSD**, which turns this table from an estimate into data.
  - **Updated by E8 (2026-11-26):** a 1 GiB Full snapshot reaches the SSD as about 145–170 MiB, so the real numbers are about 7× better: about 2.5 months, 10 months and 4 years for the first three rows. The conclusion stands. See "E8 results".
- **Re-weighed after E8 (2026-11-26): wear is no longer the main cost of evicting quickly.**
  - With about 145 MiB reaching the SSD per eviction, evicting at the 47 s idle rule costs about 10 months of the assumed drive, instead of about 2.
  - Using the 47 s rule as the **eviction trigger**, not just as the safety gate, is therefore defensible on wear grounds.
  - **Three costs E8 did not shrink:**
    1. **Restore latency on return.** Each restore adds +16–22 ms to the user's next edit when the snapshot is still in the host page cache, and +200–420 ms when it is not (E6, E7, E9a). After a mass eviction it was +40–140 ms (E8, N = 8). Quick eviction means returning users pay this more often. Decompressing btrfs-compressed snapshot pages on a cold read may add to it (inferred, unmeasured).
    2. **Host CPU for compression.** The host compressed about 2.4–2.8 GiB/s of snapshot data in E8. How much CPU that takes was **not measured**. Frequent evictions would compete for CPU with the VMs that are still working.
    3. **Memory freed is real but short-lived if the user returns.** Eviction gives back about 740 MiB per VM as soon as Firecracker exits (E8). If the user comes back within minutes, the restore takes that memory again, and the cycle bought only the costs above.
  - **Faster than 47 s still needs faster detection,** which this decision sets aside (LSP-aware tracking plus the untested snapshot-during-the-refresh-tail experiment).
  - **The remaining choice is a value judgment:** free RAM early (the 47 s trigger) against occasional +0.2–0.4 s on a user's return and unmeasured CPU (a memory-pressure trigger). Not decided yet.
  - **Cheap next measurement:** host CPU per eviction, recorded with E8's setup.
- **Consequence for the eviction policy:** section 10's earlier line "evict as soon as the idle rule passes" is **revised**. A 47 s idle rule is a good *safety gate*, but eviction should be *triggered* by need, for example the host running short of memory (evict the VM idle longest), plus a long timeout for abandoned sessions. **The trigger policy itself is not decided yet.**
  - This is the rent-or-buy ("ski rental") trade-off: keep paying RAM while idle until that would cost more than the one-off write and restore.
- **Kept open (not done):**
  - Agent-side detection with a cooperative snapshot remains the option if separation of concerns or A1's loss window becomes the priority.
  - The experiment "snapshot during the refresh tail, restore, delay the reconnect, check edits still work" is needed before any detection faster than 47 s.
  - Cheaper cycles: a diff between two evictions of the same session (dirty tracking), or shrinking idle VMs with the balloon device instead of evicting them.
- **Sources:**
  - LSP 3.17, base protocol (request, response, notification; `id` matching): https://microsoft.github.io/language-server-protocol/specifications/lsp/3.17/specification/#baseProtocol
  - LSP 3.17, `workspace/semanticTokens/refresh`: https://microsoft.github.io/language-server-protocol/specifications/lsp/3.17/specification/#semanticTokens_refreshRequest
  - Lean 4 server (watchdog, workers, `$/lean/fileProgress`): https://github.com/leanprover/lean4/blob/master/src/Lean/Server/README.md
  - Ski rental problem: https://en.wikipedia.org/wiki/Ski_rental_problem
  - SSD endurance (TBW) explained: https://en.wikipedia.org/wiki/Write_amplification and https://en.wikipedia.org/wiki/Flash_memory#Write_endurance
  - Data: E4 (H1 separation), E2/E3 (17 s tail), E6/E7/E9a/E11 (snapshot and restore costs).

## 10. Snapshot and restore cost

- **Goal:** the aim is to minimize wasted resources (an idle VM) without hurting the user (waiting for a restore).
- An idle VM uses almost no CPU: at most 1.8% of one core (E4). Its real cost is memory: about 2 GiB of host RSS that is not given back (section 7). So what decides how aggressively to evict is what a restore costs the user.

### E6: snapshot cost and restore-to-result latency (2026-11-26)

- **Setup:**
  - `NET=0 scripts/boot-dev-vm.sh 1`: 2 vCPU, 2048 MiB, no network device. A snapshot records every device, and the boot script deletes the tap on exit. With a network device, a restore needs `network_overrides` onto a new tap; E6 now does that automatically.
  - Driver: `e6.py` (session scratchpad), run as root. `--restore-only` repeats only phase B against an existing snapshot.
- **Phase A, on the live VM:**
  - `initialize`, then `didOpen` of an `Init`-only document.
  - 3 edits (`didChange`, then `waitForDiagnostics`). Each new version defines `b<v>` and runs `#eval`.
  - 25 s idle (refresh tail over), then the connection is closed.
  - Timed `PATCH /vm {"state":"Paused"}` and a full `PUT /snapshot/create`, then the VM is stopped.
- **Phase B:** 4 restores into a fresh jailer chroot (`vm1r`). Each one:
  - hard-links the snapshot files and the shared images, and makes a reflink copy of the VM's rootfs;
  - starts the jailer, then `PUT /snapshot/load` with `resume_vm: true`;
  - reconnects through `CONNECT 5000`;
  - sends 2 edits, with no `initialize` (same session).
  - Two restores ran with the host page cache warm, and two after `echo 3 > /proc/sys/vm/drop_caches`.
- **Raw output:** `report` in the repository root.

**Results (verified):**

| Measurement | Value |
|---|---|
| Edit → diagnostics on the live VM (baseline) | 207, 204, 204 ms |
| Pause (`PATCH /vm`) | 1 ms |
| Full snapshot create | **980 ms** |
| State file | 66 KiB |
| Memory file | **2048 MiB**, all of it allocated on disk (the whole guest RAM, not just the part in use) |

| Restore | Jailer launch → API ready | Snapshot load + resume | vsock reconnect | First edit → diagnostics | Second edit | API ready → first result |
|---|---|---|---|---|---|---|
| warm host cache #1 | 11 ms | 12 ms | 46 ms | 359 ms | 207 ms | 418 ms |
| warm host cache #2 | 16 ms | 5 ms | 3 ms | 220 ms | 204 ms | 228 ms |
| cold host cache #1 | 16 ms | 11 ms | 39 ms | 349 ms | 207 ms | 400 ms |
| cold host cache #2 | 17 ms | 12 ms | 38 ms | 350 ms | 206 ms | 400 ms |

**Findings:**

1. **A restore is cheap for the user.**
   - The VM is running again within about 30 ms of starting the jailer (API ready plus load).
   - The first result after a restore took **228–418 ms**, against about **205 ms** on a VM that was never evicted, so the penalty is roughly **+25 to +215 ms**.
   - The second edit was back to the baseline (204–207 ms).
2. **The extra time comes from the first edit's work, not from the load.**
   - The load took 5–12 ms. The first edit took 220–359 ms instead of about 205.
   - This fits restored memory being loaded lazily, page by page, the first time the guest touches it. That cause is **unverified**.
3. **A cold host page cache made little difference here.** Cold restores came out at about 400 ms, close to warm restore #1 at 418 ms, on an NVMe host.
   - A restore only reads the pages the guest touches, and this workload (an `Init`-only document) touches few.
   - A heavier session, for example one with `import Lean` open, would touch more pages. Its penalty is **unverified**.
4. **Reconnect time varies (3–46 ms).** It includes waiting for Firecracker to recreate the vsock socket and the `CONNECT` handshake.
5. **The cost of evicting is on the host:**
   - about **1 s of write time**;
   - **2 GiB of disk per evicted VM**, because a full snapshot writes all guest RAM, not just the part in use;
   - in return, about 2 GiB of host RSS is freed.
6. **The Lean session survived every restore:** the same document stayed open and versions continued, with no `initialize`.

### What this means for the eviction policy

- Because a restore adds at most about 0.2 s to the next result, the system can afford to **evict as soon as the idle rule passes** (H1 + H2). There is no need for a long grace period.
  - **Revised by D25 (2026-11-26):** this counted only the user's latency, not the cost of each eviction (about 1 GiB written per cycle, SSD wear). The idle rule is now a safety gate; eviction is triggered by need (memory pressure, a long timeout).
- The idle rule's own delay is dominated by H2's 30 s, which is needed because of Lean's roughly 17 s refresh tail.
- **Open questions:**
  - the restore penalty for heavy sessions (with `import Lean` open);
  - the snapshot size and write cost when many VMs are evicted at once (2 GiB each);
  - whether diff snapshots or a smaller `mem_size_mib` reduce the 2 GiB per snapshot.

### Snapshot options in v1.18.0 (docs, verified)

From `docs/snapshotting/snapshot-support.md` and `snapshot-editor.md`:

- **Full:** the memory file holds all guest memory (the E6 file: 2048 MiB, fully allocated).
- **Diff** (in developer preview): the memory file is a **sparse** file. There are two variants:
  - with `track_dirty_pages: true` in `/machine-config`, it holds only the pages written since boot or the last snapshot, tracked with KVM's dirty-page log. This costs some CPU while running;
  - without it, Firecracker uses `mincore(2)` to include every page **resident** in memory. This needs swap to be disabled, and makes a bigger file, but it is still sparse.
- **Restoring a diff** requires merging it onto its base memory file with `snapshot-editor edit-memory rebase --memory-path <base> --diff-path <diff>`.
  - The tool ships in the v1.18.0 release tarball: `snapshot-editor-v1.18.0-x86_64`, SHA-256 `8e2d0791…df63`, checked against the release's `SHA256SUMS`.
  - Whether a diff taken without dirty tracking and without an earlier snapshot can be loaded on its own is **unverified**. E7 tests it.
- **The vsock reset on snapshot and restore is now verified** in the docs (section "Vsock device reset"):
  - A `VIRTIO_VSOCK_EVENT_TRANSPORT_RESET` event is sent to the guest during snapshot creation.
  - On resume, the guest's vsock driver closes all existing connections. Listening sockets stay active.
- **Disk space:** the docs warn that integrators must provision disk space and enforce quotas for snapshots.

### Planned: E7 (snapshot size and restore penalty per variant, heavy session)

- **Script:** `e7.py <full|mincore|basediff>`, run as root against VM 1, booted with `NET=0`.
- **Session:** an `Init` document, then an `import Lean` document (the heavy session). It measures 3 edits to the heavy document on the live VM as the baseline, then 25 s idle, then closes the connection.

| Variant | Boot | Snapshot | Restore from |
|---|---|---|---|
| `full` at 2048 MiB | `NET=0` | Full after the session | the Full file |
| `full` at 1024 MiB | `NET=0 MEM_SIZE_MIB=1024` | Full after the session. Also checks that a heavy session fits in 1 GiB | the Full file |
| `mincore` | `NET=0` | Diff without dirty tracking, after the session | that sparse file alone |
| `basediff` | `NET=0 TRACK_DIRTY=true` | Full **base** right after boot (Lean not initialized), resume, then Diff after the session | a reflink copy of the base merged with the diff |

- **Measured:**
  - snapshot create time;
  - memory file size, both apparent and allocated on disk;
  - rebase time (`basediff`);
  - per restore, warm and cold host page cache: load, reconnect, and first and second heavy edit, plus the penalty relative to the live baseline.
- **Why `basediff` matters:** it matches the arch's shared-base-snapshot design. Every client VM could share one base snapshot and store only its own diff.

### Planned: VM size floor (E7 `full` at several `mem_size_mib`)

- **Why:**
  - A Full snapshot writes exactly `mem_size_mib` (E6: 2048 MiB), so smaller VMs mean proportionally less disk written per eviction (SSD wear) and less host memory.
  - Too small, and the guest evicts `.olean` pages (re-reads them, so jobs slow down) or runs out of memory (the OOM killer ends the Lean session).
- **Working set, from section 7** (unverified as a minimum):

| Workload | Guest memory used | Plus `.olean` page cache | Expected minimum |
|---|---|---|---|
| Guest OS + `lean --server` | ~430 MiB | – | – |
| `Init`-only session | ~540 MiB | ~400 MiB | about 1 GiB |
| `import Lean` session | ~740 MiB | ~1.3 GiB | about 1.5–2 GiB |

- **Runs:**
  - `NET=0 MEM_SIZE_MIB=<2048|1536|1024|768> scripts/boot-dev-vm.sh 1`
  - then `e7.py full light` (`Init` only) and `e7.py full` (`import Lean`).
- **Recorded per size:**
  - whether every job finished;
  - edit times compared with 2048 MiB;
  - snapshot size and write time;
  - the restore penalty.
- **Result:** the smallest size with no failures and unchanged edit times becomes the VM size for that workload.

### E7: the VM-size and snapshot baseline (2026-11-25)

- **Purpose:** E7 is the **baseline** that later memory and snapshot optimizations are compared against. The first such optimization is the shared read-only library (virtio-pmem + DAX).
- **Question:** how small can a VM and its snapshot be without hurting the user? Smaller Full snapshots mean less SSD wear per eviction and less host memory per VM.
- **What every run measures:**
  - whether Lean works and how fast;
  - the snapshot size and creation time;
  - the restore penalty, with the host page cache warm and cold.

#### Baseline specification

Every result below holds only for this exact setup. A comparison run must change **one** item and keep the rest.

| Item | Baseline value |
|---|---|
| Host CPU | AMD Ryzen 7 7435HS, 16 logical CPUs |
| Host RAM | 15 GiB (about 7 GiB available during the runs) |
| Host kernel | Linux 7.3.4-200.fc44.x86_64 (Fedora 44), cgroups v2 |
| Host disk | NVMe, Micron MTFDKCD512QFM (512 GB) |
| Host filesystem for `/srv/jailer` | btrfs, `compress=zstd:1,ssd,discard=async`. Snapshot files may therefore be **compressed on disk**: the "allocated" sizes below are what `stat` reports (`st_blocks`), not necessarily the bytes physically written to the SSD |
| Firecracker / jailer | v1.18.0 (`setup-dev-vm.sh`), jailer with `--cgroup-version 2`, Firecracker with `--enable-pci` |
| Guest kernel | Firecracker CI `vmlinux-6.18.62` |
| Guest rootfs | Ubuntu 24.04 (Firecracker CI squashfs) → 1 GiB ext4, virtio-block, read-write; a fresh reflink copy per VM |
| Guest `vm.overcommit_memory` | **runs 1, 2, 7, 8: `0`** (heuristic, Ubuntu default). **Runs 3–6: `1`** (D21; without it Lean cannot start below about 1.5 GiB) |
| vCPUs | 2 |
| `mem_size_mib` | per run: 2048, 1536, 1024 or 768 |
| `track_dirty_pages` | `false`, except run 8 (`true`) |
| Devices | rootfs, `app` drive (read-only, `lean-agent`), `lean` drive (read-only ext4, Lean 4.36.0 toolchain, 3.4 GiB image, shared through a hard link), vsock (CID 3, `/run/app.socket`), balloon (statistics only, `amount_mib` 0, polled every 1 s), metrics file. **No network device** (`NET=0`) |
| Lean | 4.36.0 official release tarball (D16), started as `lean --server` by `lean-agent` (debug build from 2026-11-25 18:22, vsock port 5000) through `app.service` |
| Client | `experiments/e7.py`, run as root on the host through Firecracker's vsock socket (`CONNECT 5000`). It answers server-to-client requests with a `null` result |
| Light session | `didOpen` of `theorem a : 1 + 1 = 2 := rfl` (warm-up), then `didOpen` of a second `Init`-only document. Each edit (`didChange` + `waitForDiagnostics`) replaces it with `theorem t<v> : <v> + 1 = <v+1> := rfl`, `def h<v> : Nat := <v>`, `#eval h<v> * 2` |
| Heavy session | the same warm-up, then `didOpen` of a document starting with `import Lean`, `open Lean in`, ``#check (Expr.const `Nat [] : Expr)``. Each edit changes a `def h<v>` / `#eval` below the import |
| Baseline edit | 3 edits on the live VM, about 205 ms each in every run |
| Snapshot | after 25 s idle (the refresh tail is over) and closing the connection: `PATCH /vm` Paused, then `PUT /snapshot/create` |
| Restores | into a fresh jailer chroot (`vm1r`), `PUT /snapshot/load` with `resume_vm: true`, reconnect, 2 edits. **Warm:** the memory file is still in the host page cache. **Cold:** `sync` and then `echo 3 > /proc/sys/vm/drop_caches` before starting the jailer |
| Runner | `experiments/run-e7.sh` |
| Raw data | runs 1, 2, 7, 8: `experiments/results/e7-20261125-223015/`. Runs 3–6 (after D21): `experiments/results/e7-20261125-224747/` |

#### Results (verified)

"Open" is the `didOpen` of the session document on the live VM, which for the heavy session includes loading `import Lean`. "Penalty" is the first edit after a restore minus the median of the 3 live baseline edits. The second edit after every restore took 204–208 ms.

| Run | `mem_size_mib` | Overcommit | Session | Snapshot variant | Open | Snapshot create | Memory file (apparent / allocated) | Restore, warm: first edit (penalty) | Restore, cold: first edit (penalty) |
|---|---|---|---|---|---|---|---|---|---|
| 1 | 2048 | 0 | heavy | Full | 5584 ms | 1246 ms | 2048 / 2048 MiB | 220 ms (+16) | 570 ms (+366) |
| 2 | 1536 | 0 | heavy | Full | 7882 ms | 1039 ms | 1536 / 1536 MiB | 223 ms (+19) | 622 ms (+418) |
| 3 | 1024 | 1 | light | Full | 297 ms | 642 ms | 1024 / 1024 MiB | 217 ms (+12) | 411 ms (+206) |
| 4 | 1024 | 1 | heavy | Full | **20917 ms** | 721 ms | 1024 / 1024 MiB | 227 ms (+22) | 540 ms (+335) |
| 5 | 768 | 1 | light | Full | **1232 ms** | 520 ms | 768 / 768 MiB | 223 ms (+19) | 464 ms (+260) |
| 6 | 768 | 1 | heavy | Full | **47049 ms** | 539 ms | 768 / 768 MiB | 225 ms (+21) | 420 ms (+216) |
| 7 | 2048 | 0 | heavy | Diff without dirty tracking (`mincore`), loaded on its own | 5591 ms | 1282 ms | 2048 / **2027** MiB | 222 ms (+17) | 519 ms (+314) |
| 8 | 2048 + dirty tracking | 0 | heavy | Base (fresh VM: 628 ms, 2048 / 2048 MiB) + Diff after the session, merged with `snapshot-editor` (735 ms) | 5812 ms | 1526 ms | diff 2048 / **1870** MiB | 270 ms (+66) | 605 ms (+401) |

No run logged an out-of-memory message on the guest console.

#### Findings

1. **The smallest working VM sizes for this baseline:**
   - **Light (`Init` only): 1024 MiB.** The document opened in 297 ms. At 768 MiB it still worked, but the open took **4× longer** (1232 ms).
   - **Heavy (`import Lean`): 2048 MiB without a slowdown.** Opening the `import Lean` document took 5.6 s at 2048 MiB. It got slower as memory shrank: **7.9 s at 1536** (1.4×), **20.9 s at 1024** (3.7×), **47.0 s at 768** (8.4×).
   - No size ran out of memory. The slowdown is consistent with the guest evicting and re-reading `.olean` pages (inferred; the guest page cache was not measured in these runs).
2. **Once a session is open, edits cost the same at every size** (about 205 ms). Only loading imports is sensitive to memory.
3. **A Full snapshot's size and creation time scale with `mem_size_mib`:** 768 MiB took 0.52–0.54 s, 1024 MiB 0.64–0.72 s, 1536 MiB 1.04 s, and 2048 MiB 1.25 s.
4. **The restore penalty depends on the host cache, not on the VM size.**
   - Warm: **+12 to +22 ms** at every size.
   - Cold: **+206 to +418 ms**, because the pages the guest touches are read back from disk.
   - The edit after that was back to normal every time.
5. **Diff snapshots save almost nothing for a heavy session** (runs 7 and 8).
   - The `mincore` diff was 2027 of 2048 MiB, and the dirty-tracking diff 1870 MiB, even though its base was taken right after boot.
   - An `import Lean` session fills almost the whole guest RAM, mostly with the `.olean` page cache (about 1.3 GiB, section 7). Those pages are resident and were all written after boot.
   - The base + diff route also costs a 735 ms merge and a worse warm restore (+66 ms).
   - The `mincore` diff **can be loaded on its own**, which answers the "unverified" item in "Snapshot options" above.
6. **This points to the `.olean` page cache as what determines both the minimum VM size and the snapshot size.** That makes keeping the library out of guest RAM (virtio-pmem + DAX, next section) the optimization to compare against this baseline. Success would mean a heavy session at 768–1024 MiB **without** the 3.7–8.4× open slowdown.
7. **Why runs 3–6 failed on their first attempt** (2026-11-25, `experiments/results/e7-20261125-223015/`):
   - The guest booted and logged `Started app.service`, but nothing listened on vsock port 5000.
   - **Verified cause:** at 1024 MiB with networking, `app.service` failed with `lean::exception: failed to create thread: Resource temporarily unavailable`. The kernel logged `__vm_enough_memory: … comm: lean, bytes: 1073741824 not enough memory for the allocation`.
   - Lean requests **1 GiB of address space** in a single reservation at startup. Under `vm.overcommit_memory=0` (`CommitLimit` 492 MiB on a 984 MiB guest), that is refused. It is an address-space reservation, not real memory use; the same mechanism as D19 at 128 MiB.

| `lean --server` startup on the 1024 MiB guest | Result |
|---|---|
| default | fails (`failed to create thread`) |
| `--tstack=65536` (64 MiB thread stacks) | fails. The 1 GiB is **not** the thread stack size |
| `--tstack=8192` | fails |
| default with `vm.overcommit_memory=1` | **starts** |

   - This led to D21. The re-run with `vm.overcommit_memory=1` gave the runs 3–6 results above.
   - Which part of Lean's runtime makes the 1 GiB reservation was not located.
   - Runner fix: `run-e7.sh` now writes runs that fail to start into the report.

### Research: sharing read-only libraries between VMs (virtio-pmem + DAX), 2026-11-26

- **Idea:**
  - Serve the Lean toolchain image as a **read-only virtio-pmem device** instead of a block drive, and mount it with **DAX** in the guest.
  - Guest reads of the `.olean` files then go straight to host pages and bypass the guest page cache.
  - Every VM maps the **same host file**, so the host keeps **one** copy for all VMs.
- **Sources:**
  - Firecracker v1.18.0 `docs/pmem.md`, also via Context7;
  - Firecracker v1.18.0 source, `src/vmm/src/devices/virtio/pmem/{device,persist}.rs`;
  - Lean 4 v4.36.0 via Context7 (`src/CMakeLists.txt`, `Lean/Server/README.md`);
  - web search (Lean Zulip archive, Lean API docs).
  - Tavily was not available in this session.

| Question | Finding | Status |
|---|---|---|
| Does Firecracker support a shared, read-only pmem device? | `PUT /pmem/{id}` with `path_on_host` and `read_only`. The backing file is mapped `MAP_SHARED` (`device.rs`), as a separate KVM memory slot (`KVM_MEM_READONLY` when read-only). The docs give an example: 2 VMs with 128 MiB of RAM each plus a shared 100 MiB pmem device use at most 128 + 128 + 100 MiB on the host. | **verified** (docs + source) |
| Is the pmem content inside the **snapshot memory file**? | **No.** The pmem device saves only its virtio state, config space, config and rate limiter (`persist.rs`, `fn save`). On restore it reopens and remaps the same backing file. The docs say the backing file must exist at the same path when restoring. So the library pages are not written to the memory file, and snapshots shrink by the size of the cached library. | **verified** (source) |
| Does the guest kernel support it? | `vmlinux-6.18.62` contains `virtio_pmem_driver`, `nd_pmem`, `fsdax`, `dax_direct_access`, `ext4_dax_fault` and `dax_iomap_rw`. That suggests ext4 DAX is available, but the kernel configuration itself was not read. | **likely** (symbols only) |
| Does Lean read `.olean` files with `mmap`? | Yes. Lean 4's build has `option(MMAP "MMAP" ON)`. The files hold *compacted regions* that are memory-mapped (Lean API docs). A Lean developer on Zulip said the sharing between processes comes from the OS mapping the same file, not from Lean. | **verified** for the build option; mapping flags not checked in the runtime source |
| Do writes to a read-only pmem device cause problems? | Per the docs, on x86_64 KVM turns a guest write into an MMIO exit that Firecracker discards with a warning. The guest should mount the device `ro,dax`. | **docs** |
| Can the host evict the shared pages? | Yes. It is a `MAP_SHARED` file mapping, so the host can page it out under pressure. The docs suggest `vmtouch` or similar to pin it. | **docs** |
| Security | The docs **advise against** sharing one backing file across VMs: the same physical pages mapped into several VMs can be used as a **side channel** (for example cache timing such as Flush+Reload). Here the shared pages are a public, read-only toolchain, so the leak would be *which library code another tenant uses*, not secret data. That must be accepted explicitly in the threat model. | **docs**; risk assessment is a design judgement |

- **Expected effect (unverified until measured):**
  - The guest page cache no longer holds the `.olean` files: about 400 MiB for `Init` and about 1.3 GiB for `import Lean` (section 7).
  - So `mem_size_mib` can be roughly Lean's private memory plus the guest OS, perhaps 768 MiB–1 GiB even for an `import Lean` session.
  - Full snapshots shrink by the same amount.
  - The library is held once on the host, about 3.4 GiB for the whole toolchain image at most, or only the touched pages, instead of once per VM.
- **Cost:** the first access of each page in a VM goes through a KVM page fault (docs, "Performance").

### Planned: E9 (shared read-only library via virtio-pmem + DAX), compared against the E7 baseline

**How it works**

1. **Today (E7 baseline):**
   - The Lean image is a virtio-**block** drive.
   - When Lean `mmap`s an `.olean` file, the guest kernel reads it from the virtual disk into the **guest page cache**, which is guest RAM.
   - Each VM keeps its own copy: about 1.3 GiB for `import Lean`. That copy:
     - takes up `mem_size_mib`. Below 2048 MiB the guest has to evict and re-read it, hence the 3.7–8.4× slower opens in E7;
     - ends up in every Full snapshot;
     - is duplicated across VMs on the host.
2. **With virtio-pmem**, Firecracker `mmap`s the image file on the **host** (`MAP_SHARED`, read-only) and exposes it to the guest as a region of physical memory, a separate KVM memory slot that is not part of guest RAM (`pmem/device.rs`).
3. **With DAX** (`mount -o ro,dax=always` on `/dev/pmem0`), the guest kernel does not copy file data into its page cache.
   - An `mmap` of an `.olean` file maps those pmem pages **directly** into Lean's address space.
   - Reading the file reads host memory, and the guest page cache stays empty.
4. **Results to expect:**
   - **Guest RAM holds only Lean's private memory and the OS**, so `mem_size_mib` can shrink without the slowdown.
   - **Host:** the image's pages sit once in the host page cache, shared by every VM that maps the same file. The Firecracker docs example: 2 VMs of 128 MiB plus a shared 100 MiB pmem device use at most 356 MiB.
   - **Snapshots:** the pmem content is not written to the memory file (`pmem/persist.rs` saves only the device state; a restore re-maps the same file).
     - A Full snapshot is still exactly `mem_size_mib`, but that can now be smaller.
     - A `mincore` Diff would contain only Lean's and the OS's resident pages, without the library.
5. **Costs and risks:**
   - The first access to each page in a VM takes a KVM page fault (docs, "Performance").
   - The host can page the shared image out under pressure.
   - **Cache-timing side channel** between VMs sharing the same pages (docs, "Security"): the pages are a public, read-only toolchain, so this must be accepted in the threat model.

**Prerequisites (checked 2026-11-26):**

| Requirement | Status |
|---|---|
| Backing file 2 MiB-aligned (`docs/pmem.md`) | the image is 3,605,004,288 bytes = 1719 × 2 MiB, **aligned** (verified) |
| ext4 block size equal to the page size for DAX (kernel `filesystems/dax.rst`) | `dumpe2fs`: block size **4096** (verified) |
| Guest kernel with pmem and DAX | symbols present (`virtio_pmem_driver`, `fsdax`, `ext4_dax_fault`). Runtime check below |
| Guest mount without `fstab` changes per mode | `systemd.mount-extra=WHAT:WHERE[:FSTYPE[:OPTIONS]]` on the kernel command line, systemd ≥ 254 (`systemd-fstab-generator(8)`). Ubuntu 24.04 ships systemd 255. Known issue: RHEL-92749 reports options being ignored in some setups, so **mount options must be verified at runtime** |

**Changes to make**

1. **`setup-dev-vm.sh`:** remove the `LABEL=lean /opt/lean` line from the rootfs `fstab`. With the image attached as a drive or as pmem, the same `LABEL=lean` would match either device, so `fstab` cannot pick DAX per mode. The rootfs is rebuilt.
2. **`boot-dev-vm.sh`:** new `LEAN_DEV=block|pmem` (default `block`).
   - `block`: `PUT /drives/lean` as today. The boot arguments get `systemd.mount-extra=LABEL=lean:/opt/lean:ext4:ro,nofail`, which gives the same mount as before.
   - `pmem`: `PUT /pmem/lean {"id": "lean", "path_on_host": "/lean.ext4", "read_only": true}`. The boot arguments get `systemd.mount-extra=/dev/pmem0:/opt/lean:ext4:ro,dax=always,nofail`.
   - The baseline's block mode is unchanged in effect: the same device, mount point and options, only the mount comes from the kernel command line instead of `fstab`.
3. **`e7.py`:** after the session, also record the guest's `disk_caches` and `available_memory` from `GET /balloon/statistics`, as guest-reported page-cache size. This shows directly whether DAX keeps the page cache small.
4. **New `experiments/run-e9.sh`:** the E9 matrix below, built on the same machinery as `run-e7.sh`, plus a `LEAN_DEV` column.
5. **New `experiments/e9-share.py`:** boots several VMs at once and measures host sharing.

**Status of the changes (2026-11-26): made.**

- `setup-dev-vm.sh`: `/opt/lean` removed from `fstab`.
- `boot-dev-vm.sh`: `LEAN_DEV=block|pmem`, with the mount on the kernel command line through `systemd.mount-extra`.
- `experiments/e7.py`: records `lean_dev` (from `GET /vm/config`) and the guest memory (`GET /balloon/statistics`) after boot and after the session.
- New runners: `experiments/run-e9.sh` (E9a) and `experiments/run-e9-share.sh` with `experiments/e9-share.py` (E9b).
- **One difference from the E7 baseline spec:** every E9 run uses `vm.overcommit_memory=1` (D21 is now in the rootfs), whereas E7 runs 1, 2, 7 and 8 used `0`. The setting only affects whether large address-space reservations are allowed, not how fast a session runs.

**Step 0 result: validation boot (2026-11-26)**

- **Setup:** `LEAN_DEV=pmem MEM_SIZE_MIB=1024 scripts/boot-dev-vm.sh 1`, with networking, inspected over SSH.
- **What worked (verified):**
  - The pmem device was attached: `/dev/pmem0`. `/sys/block/pmem0/queue/dax` was `1`, meaning the device supports DAX.
  - The guest kernel has `CONFIG_FS_DAX=y`, `CONFIG_VIRTIO_PMEM=y` and `CONFIG_BLK_DEV_PMEM=y` (`/proc/config.gz`).
  - `vm.overcommit_memory` was `1` (D21), and `app.service` was active.
- **Bug found:**
  - `systemd.mount-extra=/dev/pmem0:/opt/lean:ext4:ro,dax=always,nofail` produced a mount unit with **only `Options=ro`**. The mount was `ro,relatime`, **without DAX**.
  - systemd 255 (Ubuntu 24.04) silently dropped `dax=always` and `nofail`. This matches the reported option-parsing problem (RHEL-92749).
  - A first manual `mount -o ro,dax=always` on the already-mounted device looked like it "worked" but changed nothing: the existing mount's options are reused.
- **DAX mounted directly (verified):** after stopping the agent, unmounting, and `mount -o ro,dax=always /dev/pmem0 /opt/lean`, `findmnt` showed `ro,relatime,dax=always`.
- **Comparison:** `lean /tmp/t.lean` (`import Lean`, `open Lean in`, ``#check (Expr.const `Nat [] : Expr)``) on the 1024 MiB guest. The guest page cache was dropped before each run; the host cache was warm.

| `/opt/lean` mount | Time | Guest `Cached` growth |
|---|---|---|
| `ro` (no DAX) | 3347 ms, 3199 ms | **+642, +659 MiB** |
| `ro,dax=always` | 1360 ms, 1209 ms | **+1, +1 MiB** |

- **Conclusion:** DAX keeps the library entirely out of guest RAM. At 1 GiB, `import Lean` took about 2.5× less time in this test (two runs per mode, one VM; E9 does the proper comparison).

### D23. `/opt/lean` is mounted by `lean-mount.service`, not by `fstab` or the kernel command line

- **Decision:** the rootfs (`setup-dev-vm.sh`) installs `/usr/local/sbin/mount-lean` and `lean-mount.service` (oneshot, `RemainAfterExit`, `Before=app.service`). `app.service` has `Requires=` and `After=lean-mount.service`.
  - If `/dev/pmem0` exists, it mounts it with `ro,dax=always`. It then **checks** that `dax=always` is active, and otherwise unmounts and fails. The agent then does not start, so a pmem run can never silently fall back to the guest page cache.
  - Otherwise it mounts the filesystem labelled `lean` (`blkid -L lean`) with `ro`: the block mode, the same mount as the E7 baseline.
  - If `/opt/lean` is already mounted, it does nothing.
- **Rationale:**
  - `fstab` cannot choose DAX per mode, because both devices carry the label `lean`.
  - `systemd.mount-extra` dropped the DAX option (Step 0).
- **Approaches considered:**
  - **`fstab` with device paths** (`/dev/pmem0` vs `/dev/vdc`): fragile, because it depends on the order the drives are attached.
  - **A custom init (PID 1) instead of systemd:** it would also solve this, but it changes memory, boot time and background CPU at the same time. That would mix its effects into E9. Deferred to its own experiment (below).
- **Status:**
  - The pmem path is **verified**: the script was copied to the Step 0 guest, `/opt/lean` was unmounted, and the script mounted `/dev/pmem0 ro,relatime,dax=always`, returned 0, did nothing on a second run, and the agent started on top of it.
  - **Verified at boot (2026-11-26):** after the rootfs rebuild, `LEAN_DEV=pmem scripts/boot-dev-vm.sh 1` (2048 MiB) gave:
    - kernel command line without `systemd.mount-extra`;
    - `lean-mount.service` active, logging `mount-lean: /dev/pmem0 -> /opt/lean (ro,relatime,dax=always)` (44 ms);
    - `app.service` active with `Requires=lean-mount.service`;
    - `fstab` containing only `/opt/app`, and `vm.overcommit_memory` 1;
    - boot finished in 1.42 s (801 ms kernel + 619 ms userspace).
  - **The block path is verified** by E9a run 6 (2026-11-25, `LEAN_DEV=block`, 1024 MiB): the agent started, and the session behaved like the E7 baseline (`import Lean` opened in 21.1 s against E7 run 4's 20.9 s).
  - `boot-dev-vm.sh` no longer passes `systemd.mount-extra`. `LEAN_DEV` only selects which device is attached.

### Planned (later, separate from E9): a minimal init instead of systemd

- **Idea:** replace systemd as PID 1 with a minimal init, possibly `lean-agent` itself. Its jobs:
  - mount `/proc`, `/sys`, `/dev`, `/run`, `/opt/app` and `/opt/lean`;
  - set `vm.overcommit_memory`;
  - start the agent;
  - reap orphaned processes (Lean starts and stops workers);
  - handle shutdown.
- **Expected gains (unverified):**
  - less guest RAM: no systemd, journald or udevd, so smaller Full snapshots;
  - faster boot: `/opt/lean` is currently mounted about 1.4 s after boot;
  - less idle background CPU, which helps H1.
- **Costs:**
  - more code to own: reaping, signals, shutdown;
  - no journal, `systemctl` or SSH unless added back;
  - device paths instead of udev labels.
- **Why separate:** measured against the same baseline (E7, and E9 once done), so its gains are not confused with those of pmem + DAX.

**Step 0 plan (as originally written):**

- `findmnt -no SOURCE,OPTIONS /opt/lean` shows `/dev/pmem0`, `ro` and `dax=always`.
- `dmesg` shows the pmem device and DAX enabled, with no `DAX unsupported` warning.
- After opening an `import Lean` document, guest `Cached` stays small, not about 1.3 GiB as in section 7.
- If any check fails, stop and record why.

**E9a: single VM.** Only `LEAN_DEV` changes compared with the matching E7 run (same spec, `vm.overcommit_memory=1`):

| E9 run | `mem_size_mib` | Session | Snapshot | Compare with E7 run |
|---|---|---|---|---|
| 1 | 1024 | heavy | Full | 4 (open 20.9 s) |
| 2 | 768 | heavy | Full | 6 (open 47.0 s) |
| 3 | 1024 | light | Full | 3 |
| 4 | 2048 | heavy | Full | 1 (open 5.6 s) |
| 5 | 1024 | heavy | `mincore` Diff | 7 (2027 MiB diff) |
| 6 | 1024 | heavy | Full, **block** mode | control: the same spec as E7 run 4, but with `disk_caches` recorded |

- **Measured:** the same metrics as E7, plus the guest `disk_caches` after the session.
- **Success criteria:**
  - E9 run 1 or 2 opens `import Lean` in about the time of E7 run 1 (5.6 s ± 20%), instead of 3.7–8.4× slower;
  - guest `disk_caches` stays far below the control run;
  - E9 run 5's diff is far smaller than 1 GiB.

**E9b: host sharing.** 3 VMs at 1024 MiB with heavy sessions, run once with `LEAN_DEV=block` and once with `pmem`. Measured:

- host `MemAvailable` before and after starting the sessions;
- the sum of the Firecracker processes' **PSS** (`/proc/<pid>/smaps_rollup`), which splits shared pages between the processes using them;
- the host page cache size of `lean-4.36.0.ext4` (`fincore`, if available).

**Expected:** with pmem, the second and third VMs add only Lean's private memory, not another copy of the library.

### E9a results: single VM, pmem + DAX vs the E7 baseline (2026-11-25)

- **Raw data:** `experiments/results/e9-20261125-234515/` (`report.md`, `run<N>.out`, `run<N>.console`).
- **Spec:** the E7 baseline specification with one deliberate change, `LEAN_DEV`, plus `vm.overcommit_memory=1` in every run (D21).
- **Was DAX really active in the measured runs?** `lean-mount.service` fails instead of falling back (D23), and every pmem run started. The guest-reported page cache (`disk_caches`) stayed flat at 55–59 MiB in every pmem run, against 146 → 349 MiB in the block control.
- "Used" below is guest `total_memory − available_memory` from the balloon statistics after the session (guest-reported).

| E9 run | `mem_size_mib` | Lean image | Session | Open (E9) | Open (matching E7 run) | Speed-up | Guest `disk_caches` after session | Guest used after session | Snapshot | Memory file allocated | Restore penalty, warm / cold |
|---|---|---|---|---|---|---|---|---|---|---|---|
| 1 | 1024 | pmem | heavy | **1544 ms** | 20917 ms (run 4, block) | **13.5×** | 56 MiB | 729 MiB | Full, 546 ms | 1024 MiB | +16 / +232 ms |
| 2 | 768 | pmem | heavy | **2080 ms** | 47049 ms (run 6, block) | **22.6×** | 35 MiB | 658 MiB | Full, 439 ms | 768 MiB | +17 / +243 ms |
| 3 | 1024 | pmem | light | 422 ms | 297 ms (run 3, block) | 0.7× (125 ms slower) | 56 MiB | 624 MiB | Full, 529 ms | 1024 MiB | +13 / +174 ms |
| 4 | 2048 | pmem | heavy | **2126 ms** | 5584 ms (run 1, block) | **2.6×** | 59 MiB | 722 MiB | Full, 723 ms | 2048 MiB | +14 / +233 ms |
| 5 | 1024 | pmem | heavy | 2056 ms | 5591 ms (run 7, block, 2048 MiB) | 2.7× | 56 MiB | 716 MiB | `mincore` Diff, 444 ms | **721 MiB** (E7 run 7: 2027 MiB) | +16 / +239 ms |
| 6 (control) | 1024 | **block** | heavy | 21132 ms | 20917 ms (run 4, block) | 1.0× (reproduces the baseline) | **349 MiB** (146 after boot) | 687 MiB | Full, 704 ms | 1024 MiB | +26 / +304 ms |

- Edits on the live VM cost 203–210 ms in every run, the same as in E7.
- No out-of-memory messages in any run.

**Findings (verified unless marked):**

1. **The success criteria are met, and exceeded.**
   - A heavy `import Lean` session at **1024 MiB opens in 1.5 s, and at 768 MiB in 2.1 s**.
   - The E7 baseline needed **2048 MiB for 5.6 s**, and took 20.9 s at 1024 MiB and 47.0 s at 768 MiB.
   - With pmem + DAX, the smallest VM is now faster than the largest block VM.
2. **pmem + DAX is faster even without memory pressure:** 2048 MiB, 2.1 s against 5.6 s (run 4 against E7 run 1).
   - Mapping host pages directly appears cheaper than the block path's virtio reads and page-cache copies (inferred).
   - The host page cache was probably warm in both cases: the image is read on every boot. That was not controlled.
3. **The light session is slightly slower with pmem:** 422 ms against 297 ms.
   - The small `Init` working set fits in guest RAM with a block device anyway, so pmem only adds its first-touch page faults (inferred).
   - The 125 ms difference is small next to the heavy-session gains.
4. **DAX keeps the library out of guest RAM in the measured runs:** `disk_caches` stayed at 35–59 MiB (the rootfs and `app` files), against 349 MiB in the block control, which is capped by RAM and thrashing.
5. **A heavy session's own working set is about 0.7 GiB:** used 716–729 MiB at 1024 and 2048 MiB. At 768 MiB it was squeezed to 658 MiB, with 75 MiB left available.
   - So **768 MiB works but has little headroom**; 1024 MiB leaves about 250 MiB.
   - This corrects the earlier 0.5–0.6 GiB estimate in the design note.
6. **Snapshots:**
   - A Full snapshot is still the whole `mem_size_mib`, but that is now 768–1024 MiB instead of 2048: 439–546 ms against 1246 ms.
   - A **`mincore` diff is 721 MiB**, against 2027 MiB in the baseline: **64% less written per eviction** than the baseline's Full or diff snapshot at 2048 MiB.
7. **Restore penalties are lower too:**
   - Cold host cache: **+174 to +243 ms** with pmem, against +304 ms (control) and +314 to +418 ms (E7).
   - Warm: +13 to +17 ms, unchanged.
   - Fewer guest pages have to come back from the memory file (inferred).
8. **Reproducibility:** the block control (run 6) matched E7 run 4 within 1% (21.1 s against 20.9 s). The baseline is reproducible and comparisons against it are valid.

**Still open:**

- **E9b, host sharing:** what pmem saves on the **host** when several VMs run at once.
- **A controlled host-cache state for the speed comparison in finding 2:** drop the host cache before each open.
- **The side-channel decision** (D22 and the research section) still has to be made explicitly before production.

### E9b results: host memory with several VMs, block vs pmem + DAX (2026-11-25)

**The question.** E9a showed that one VM runs faster in less RAM when the Lean library is served through virtio-pmem with DAX. But the real target is about 50 concurrent users on one host, so the question that matters is what it costs the **host** to run *several* such VMs at once, and whether the library is really stored only once.

**Why it matters.** Host RAM is the resource that limits how many sessions fit on one machine. Every MiB a VM keeps for itself is multiplied by the number of users; every MiB the VMs can share is paid once.

#### Background: the terms used below

- **Host page cache.** Linux keeps recently read file data in otherwise unused RAM, so the next read does not have to go to disk. It counts as "reclaimable": the kernel drops it when RAM is needed.
- **Guest page cache.** The same mechanism inside the VM. With a virtio-**block** drive, every `.olean` file Lean reads is copied into the guest's own page cache, which is part of that VM's RAM. Each VM keeps its own copy.
- **virtio-pmem.** A paravirtual "persistent memory" device. Firecracker `mmap`s a host file and exposes it to the guest as a range of physical memory instead of as a disk.
- **DAX (Direct Access).** A filesystem mode in which reads and `mmap`s use the device's memory **directly**, with no page-cache copy. With pmem, the guest's mapping of an `.olean` file points at the **host's** page-cache page. Every VM mapping the same host file therefore sees the **same physical pages**.
- **RSS (Resident Set Size).** All memory currently resident for a process, counting shared pages in full for every process that maps them. Shared pages are therefore counted several times when summed across processes.
- **PSS (Proportional Set Size).** Like RSS, but each shared page is divided among the processes that map it. With 3 VMs sharing one page, each is charged one third. **The sum of PSS across processes approximates their combined real cost.**
- **Private_Dirty.** Memory a process has written and nobody else maps. For a Firecracker process, this is essentially the guest RAM the VM has touched.
- **Shared_Clean.** Unmodified memory mapped by more than one process: here, the pmem-mapped library pages.
- **MemAvailable.** The kernel's estimate of how much memory can be given to new work without swapping. It includes reclaimable page cache.

#### Setup

- **Spec:** the E7 baseline specification (section 10, "E7: the VM-size and snapshot baseline"), with these deliberate differences:
  - **3 VMs at once** (VMs 1–3), each 1024 MiB and 2 vCPU, no network, `vm.overcommit_memory=1` (D21);
  - run once with `LEAN_DEV=block` (each VM reads the image as its own disk) and once with `LEAN_DEV=pmem` (all VMs map the same image file).
- **Workload:** the heavy session (`import Lean`), opened **one VM at a time**, so each VM's cost can be seen separately.
- **Procedure per mode** (`experiments/run-e9-share.sh` → `experiments/e9-share.py`, run as root):
  1. Boot the 3 VMs and wait until every agent answers on vsock port 5000.
  2. Drop the host page cache (`echo 3 > /proc/sys/vm/drop_caches`) so the library's footprint is measured from zero.
  3. Measure the host.
  4. For VM 1, then 2, then 3: `initialize`, open a warm-up document, open the `import Lean` document and wait until Lean has finished (`waitForDiagnostics`), wait 5 s, then measure the host.
- **Host measurements:**
  - `MemAvailable` and `Cached` from `/proc/meminfo`;
  - each Firecracker process's `/proc/<pid>/smaps_rollup` (RSS, PSS, Private_Dirty, Shared_Clean);
  - how much of `lean-4.36.0.ext4` is in the host page cache, from `fincore`.
- **Raw data:** `experiments/results/e9-share-20261125-235213/` (`report.md`, `block.out`, `pmem.out`, and a guest console per VM).

#### Results (verified)

**Opening `import Lean`, in order:**

| Mode | VM 1 (host cache cold) | VM 2 | VM 3 |
|---|---|---|---|
| block | 19.7 s | 16.5 s | 16.5 s |
| pmem + DAX | **2.3 s** | **1.5 s** | **1.5 s** |

**Host memory after all three VMs opened `import Lean`:**

| Metric | block | pmem + DAX | What it shows |
|---|---|---|---|
| Per-VM Private_Dirty (the VM's own touched RAM) | **1017–1020 MiB**: the whole 1024 MiB VM, full of its own copy of the library | **716–723 MiB**: Lean and the OS only | each pmem VM holds about **300 MiB less** of its own memory, and is no longer starved (see open times) |
| Per-VM Shared_Clean | 0 MiB | **1610 MiB**, the same pages in every VM | the library pages are mapped from one host copy into all three VMs |
| Per-VM RSS | 1020–1023 MiB | 2329–2337 MiB | RSS counts the shared 1610 MiB in full for every VM, so it overstates pmem's cost. That is why PSS is the better measure |
| Per-VM PSS | 1020–1023 MiB | 1255–1263 MiB | each VM's fair share once the 1610 MiB is divided by 3 |
| **Sum of the three VMs' PSS** | **3064 MiB** | **3774 MiB** | see the interpretation below |
| Lean image in the host page cache | 2275 MiB | 2274 MiB | both modes read the same parts of the image into the host page cache |
| Host MemAvailable used by each VM's session | 396, 394, 399 MiB | **224, 239, 229 MiB** | about **42% less** per additional VM |

**Interpretation.** Raw sums do not compare like with like, so read them carefully:

1. **In block mode the library exists more than once.**
   - Each VM holds its own copy inside its private RAM, and is capped at 1024 MiB. That is why they thrash and take 16–20 s.
   - The host page cache *also* keeps a copy of the image (2275 MiB), which does not appear in any process's PSS.
2. **In pmem mode the library exists once,** as host page-cache pages mapped into every VM. It appears in the PSS sum once (the 1610 MiB, split three ways), plus each VM's private ~720 MiB.
3. **Fair comparison at 3 VMs:**
   - block: 3064 MiB of VM memory + 2275 MiB host cache ≈ **5.2 GiB**, and the VMs are too small to run well;
   - pmem: 3774 MiB, with the mapped library included, + about 660 MiB of the image cached but not mapped ≈ **4.3 GiB**, and every VM runs fast.
   - The host page cache is reclaimable in both modes, so these are upper bounds, not hard requirements.
4. **The decisive difference is what each extra user costs.**
   - pmem: about **720 MiB** of private memory per VM. The library adds nothing after the first VM.
   - block: the VM must be big enough to hold its own library copy. E7 showed that means **2048 MiB** to avoid the slowdown, and section 7 measured about 2 GiB of host RSS per heavy VM at that size.

**Scaling estimate for the 50-user target** (inferred from these measurements; not measured with 50 VMs):

| Mode | Per-user cost | Shared, once | ≈ Total for 50 heavy sessions |
|---|---|---|---|
| block at 2048 MiB (the size needed for normal speed) | ~2 GiB | – | **~100 GiB** |
| pmem + DAX at 1024 MiB | ~0.72 GiB | ~1.6–2.3 GiB library | **~38 GiB** |

This assumes every user has a heavy session open at once, and that the guest kernel, the agent and Lean's private memory stay at about 720 MiB per VM, as measured. Light sessions or evicted (snapshotted) VMs reduce both totals.

#### Takeaways

1. **The library really is stored once.** With pmem + DAX, all three VMs mapped the same 1610 MiB of host pages (`Shared_Clean`), and none kept its own copy.
2. **Every VM after the first costs about 230 MiB of host MemAvailable instead of about 395 MiB**, and holds about 720 MiB of private memory instead of filling its whole RAM.
3. **Sharing also speeds up later VMs:** the second and third pmem VMs opened `import Lean` in 1.5 s, against 2.3 s for the first, because the library pages were already in the host cache. Block VMs gained much less (19.7 → 16.5 s) because each still had to fill its own guest cache.
4. **For 50 users,** pmem + DAX cuts the estimated host memory from about 100 GiB to about 38 GiB, while making each session faster.

**Caveats:**

- Three VMs on one host. The 50-user figures are an extrapolation.
- `MemAvailable` counts page cache as available, so it understates file-backed costs in both modes. PSS and Private_Dirty are the more reliable per-VM figures.
- The shared-pages design has a **cache-timing side-channel risk** between tenants (Firecracker `docs/pmem.md`, "Security"). It still needs an explicit decision.

#### Sources / further reading

- Firecracker v1.18.0, `docs/pmem.md`, which covers memory usage, the shared-file example, security and DAX: https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/pmem.md
- Firecracker v1.18.0 pmem device source (the `MAP_SHARED` mapping, read-only memory slot, snapshot state): https://github.com/firecracker-microvm/firecracker/tree/v1.18.0/src/vmm/src/devices/virtio/pmem
- Linux kernel, "Direct Access for files" (DAX): https://docs.kernel.org/filesystems/dax.html
- Virtio specification, which includes the PMEM device: https://docs.oasis-open.org/virtio/virtio/v1.3/virtio-v1.3.html
- `proc_pid_smaps(5)`, which defines RSS, PSS, Shared_Clean and Private_Dirty: https://man7.org/linux/man-pages/man5/proc_pid_smaps.5.html
- Kernel docs for `/proc` (smaps, smaps_rollup, meminfo): https://docs.kernel.org/filesystems/proc.html
- `proc_meminfo(5)` (MemAvailable, Cached): https://man7.org/linux/man-pages/man5/proc_meminfo.5.html
- `fincore(1)` (which pages of a file are in the page cache): https://man7.org/linux/man-pages/man1/fincore.1.html
- Firecracker block-device caching modes (how virtio-block reads use the host page cache): https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/api_requests/block-caching.md
- Lean 4 language-server design (one worker process per open file): https://github.com/leanprover/lean4/blob/v4.36.0/src/Lean/Server/README.md

### Design note: what a snapshot contains with virtio-pmem + DAX, and what must exist to restore it

**Per-VM snapshot contents** (sizes estimated from section 7 and E6; to be confirmed by E9):

| Part | Contents | Size |
|---|---|---|
| VM state file (`snap.state`) | vCPU registers, interrupt controller, every device's state. For the pmem device, **only** its configuration: path, `read_only`, config space (`pmem/persist.rs`, verified) | ~66 KiB (E6) |
| Guest memory file (`snap.mem`) = all guest RAM | Full: exactly `mem_size_mib`. `mincore` Diff: resident pages only | – |
| ↳ guest kernel | code, data, page tables, slab | ~150–200 MiB |
| ↳ `lean --server` private memory | heap and stacks (anonymous memory) | ~265 MiB (section 7) |
| ↳ each worker's private memory | elaboration state of one open document | ~40 MiB (`Init`), ~90 MiB (`import Lean`) |
| ↳ page cache for files **not** on pmem | `lean-agent`, libc, systemd and so on from the rootfs and `app` disk | tens of MiB |
| ↳ page-table entries that map pmem | Lean's mappings of the `.olean` files: addresses only, no library data | small |
| **Not included: the library data** | the `.olean` contents (~1.3 GiB for `import Lean`) live in the pmem backing file | 0 |

- **Measured (E9a):** a heavy session's resident guest memory fell from nearly all of guest RAM (E7: 2027 MiB `mincore` diff at 2048 MiB) to about **0.7 GiB**. That is higher than the earlier 0.5–0.6 GiB estimate:
  - guest used (total minus available) after the session was 722–729 MiB at 1024 and 2048 MiB;
  - the `mincore` diff at 1024 MiB was 721 MiB.
- **This is not a new store:** a Full snapshot is still the whole of `mem_size_mib`. The saving comes from a smaller `mem_size_mib` and from `mincore` Diffs.

**What must exist on the host for a correct restore:**

1. **The pmem backing file, byte-for-byte identical, at the same path inside the chroot** (`/lean.ext4`).
   - This is stricter than for a block disk.
   - Lean's in-memory objects point directly into the mapped `.olean` pages: compacted regions are used zero-copy.
   - The saved guest page tables point at fixed pmem guest-physical addresses.
   - A changed file would be read through the same pointers. That means **silent corruption, not an error**.
2. **That VM's writable rootfs copy, as it was when the snapshot was taken.** Firecracker drains and `fsync`s the block devices during snapshot creation, but keeping the disk file belongs to the integrator (`snapshot-support.md`, "Creating full snapshots").
3. **The shared read-only `app` disk**: the same file, unchanged, at the same path.

**Not needed for a restore:**

- the host page cache of the pmem file: pages are faulted back in on demand, which is faster when the cache is warm, as it is when other VMs share the file;
- vsock connections: they are reset, and the client reconnects (verified, E6);
- the tap device: it can be replaced at restore time with `network_overrides`.

### D22. Shared library images are immutable, versioned, and referenced by every snapshot

- **Decision:**
  - Library images are **immutable and versioned by name**, for example `lean-4.36.0.ext4`, read-only `0444`, mapped read-only.
    - A new toolchain gets a **new file**. An existing image is never rebuilt or replaced in place.
    - `setup-dev-vm.sh` already skips the `lean` stage when the image exists. Its name changes with `LEAN_VERSION`.
  - **Each snapshot records which library image it references:** the file name and a SHA-256, as snapshot metadata.
  - **The orchestrator must not delete a library image while any snapshot still references it**, and refuses a restore whose image checksum does not match.
  - **The snapshot set for one VM is:** state file + memory file + rootfs copy + a reference to the library image.
- **Rationale:** with pmem, the library is **not** inside the snapshot. The restored guest reads it through saved pointers and page tables, so any change to the image corrupts restored sessions silently (see the design note above).
- **Applies to:** the pmem design (E9). With a block device, a changed image would also be wrong, because the guest page cache could hold stale copies, but the zero-copy pointers make the pmem case strictly less forgiving.

### Planned: E10 (pinning the shared Lean library in host RAM, tested in isolation)

**The question.** Does **pinning** (locking) the shared Lean image in host RAM keep every VM fast even when the host is under memory pressure? And does pinning cost anything when there is no pressure?

**Why it matters.**
- E9b showed that with virtio-pmem + DAX, a VM's speed depends on whether the library pages are already in the **host page cache**:
  - the first VM after the cache was dropped opened `import Lean` in 2.3 s;
  - VMs that found the pages cached took 1.5 s.
- On a host packed with about 50 sessions, memory pressure will make the kernel **evict** cached pages. Any VM that touches an evicted library page then waits for the disk, and nothing reports it; it is just slower.
- Pinning should prevent that. The Firecracker docs suggest exactly this for shared pmem files (`docs/pmem.md`, "Memory usage").

**What led here (prompts):**
- "First lets discuss the what we can do with the host cache to improve performance; explain how the guest VMs intereact with the host cache and what causes them to be slow"
- "for "Keep the right files cached" are suggesting that as a initialization step we load the entire lean library into RAM ?"
- "yes design E10 so it tests Pin (lock) in isolation"

#### Background: the terms used below

- **Host page cache:** the host kernel's in-RAM copy of file data. It is shared by every process that reads or maps the same file, and it is **reclaimable**: the kernel drops pages when RAM is needed.
- **Warming:** reading a file once so it is in the page cache. Warmed pages can still be evicted later.
- **Pinning / locking (`mlock`):** asking the kernel to keep a mapping's pages resident in RAM. They are not evicted under memory pressure while the lock is held. The locking process must stay alive; on Linux, locks are released when the process exits or unmaps the file.
- **Memory pressure:** demand for RAM larger than what is free. The kernel reclaims page cache, and on this host may also swap anonymous memory to **zram**, a compressed swap device kept in RAM (8 GiB here).
- **Eviction:** reclaim dropping a cached file page. The next access is a **major page fault** that reads the page from disk again.
- **Residency:** how much of a file is currently in the page cache, measured with `fincore`.
- **`VmLck`:** the amount of memory a process has locked, from `/proc/<pid>/status`.

#### Isolating the effect of pinning

- **The problem:** pinning only differs from plain warming **after eviction pressure**. Without pressure, both leave the file in RAM.
- **The approach:** compare **warmed vs pinned**, with everything else identical, both with and without the **same, scripted** memory pressure. The only variable inside each pair is whether the lock is held.

| Condition | Host cache before the VM boots | Memory pressure (applied, then released, before the VM boots) | Purpose |
|---|---|---|---|
| **C0 cold** | dropped | none | reference: the E9b first-VM case |
| **C1 warm** | image read once | none | warming alone |
| **C2 pinned** | image read and **locked** | none | pinning without pressure. Expected equal to C1, so **pinning itself costs nothing** |
| **C3 warm + pressure** | image read once | yes | expected to lose the library pages and behave like C0 |
| **C4 pinned + pressure** | image read and **locked** | yes | **the test:** expected to keep the library and behave like C2 |

- **The key comparison is C3 vs C4.**
- **C1 vs C2** checks that pinning has no side effect when there is no pressure.

#### Setup (the E9a run 1 spec, changing only the host cache state)

- **One VM** (VM 1): `LEAN_DEV=pmem`, `MEM_SIZE_MIB=1024`, 2 vCPU, `NET=0`, `vm.overcommit_memory=1` (D21).
- **Heavy session:** `initialize`, warm-up document, then the `import Lean` document, waited until done with `waitForDiagnostics`.
- **A fresh VM per trial.** A reused VM keeps its KVM mappings (guest-physical → host page) from earlier trials, which would hide the host cache's effect.
- **3 trials per condition**, 15 VM boots in total, in an interleaved order (C0, C1, … C4, then repeated), so slow drift in the host's state does not line up with one condition.

**Tools, written for this experiment because `vmtouch` and `stress-ng` are not installed:**

- **`experiments/pin_file.py`:**
  - maps the image read-only (`mmap`);
  - touches every page (warming);
  - optionally calls `mlock` on the whole mapping, then stays alive holding the lock until told to exit;
  - reports `VmLck`.
  - It runs as root, which has `CAP_IPC_LOCK`, so the 16 MiB `RLIMIT_MEMLOCK` of normal users does not apply.
- **`experiments/pressure.py`:**
  - allocates and touches anonymous memory until host `MemAvailable` falls to a floor (512 MiB), holds it for 10 s, then frees it;
  - records the allocation size, the lowest `MemAvailable` reached, and the zram swap use before and after.
  - Pressure is **applied and released before the VM boots**, so it measures *what survived eviction* and not a VM competing with the pressure process for RAM.

**Measured per trial:**

| Measurement | Source | Why |
|---|---|---|
| Image residency in the host cache: before pressure, after pressure, and right before the document is opened | `fincore` | direct evidence of whether the library survived |
| Locked memory of the pin process | `/proc/<pid>/status` `VmLck` | confirms the lock is actually held |
| `import Lean` open time | `didOpen` → `waitForDiagnostics` | what the user feels |
| Host `MemAvailable` and zram swap use | `/proc/meminfo`, `/proc/swaps` | how hard the pressure was and what it did |

**Success criteria:**

- **C4 ≈ C2**: pinned and pressured is about as fast as pinned without pressure, within 20%.
- **C3 is clearly slower than C4**, and its residency shows the image was evicted.
- **C1 ≈ C2**: pinning adds no cost on its own.
- **C0 reproduces E9b's first VM** (about 2.3 s), checking that the setup matches.

**Expected cost of pinning:**

- the whole image locked: **3.4 GiB** of host RAM permanently, once per host and shared by every VM;
- pinning only the parts Lean uses (about 2.3 GiB, E9b) would be a follow-up.

**Risks while running:**

- The pressure phase deliberately squeezes the host. Desktop applications may slow down or get swapped to zram for a few seconds, so close memory-heavy applications first.
- If the floor is set too low, the host's OOM killer could act. The 512 MiB floor is chosen to avoid that.

**Raw data (planned):** `experiments/results/e10-<timestamp>/` (`report.md`, `trials.jsonl`, plus a guest console, pin log and `e10.py` stderr per trial).

**Status: built (2026-11-26).**

| File | Role |
|---|---|
| `experiments/pin_file.py` | warm (touch every page) or pin (`mlock`, held until SIGTERM). Prints `READY <VmLck kB>` once the lock is held |
| `experiments/pressure.py` | squeezes the host to the `MemAvailable` floor, holds, releases. Safety stops: SwapFree < 1 GiB, allocation > MemTotal, 120 s. Prints one JSON line |
| `experiments/e10.py` | one trial's measurement: warm-up document, then `import Lean` open time, with image residency before and after |
| `experiments/run-e10.sh` | the runner: per trial, drop caches → set the condition → (pressure) → boot a fresh VM → measure → clean up. Interleaved rounds. Writes a per-condition and per-trial report |

- **Dry-run checks (verified, as a normal user):**
  - **`pin_file.py`:**
    - warm mode on a 256 MiB file worked;
    - lock mode on an 8 MiB file printed `READY 8192 kB locked`, `/proc/<pid>/status` showed `VmLck: 8192 kB`, and it exited cleanly on SIGTERM;
    - locking 256 MiB as a normal user failed with `Cannot allocate memory`, as expected: the user's `RLIMIT_MEMLOCK` is 16 MiB. The real run is as root, where `CAP_IPC_LOCK` lifts the limit.
  - **`pressure.py`,** with a high floor so it was harmless: allocated 320 MiB, stopped at the floor, and returned the memory afterwards.
- **Not yet run:** the full experiment, which needs root and VMs.

#### Sources / further reading

- `mlock(2)`: locking memory, `RLIMIT_MEMLOCK`, `CAP_IPC_LOCK`: https://man7.org/linux/man-pages/man2/mlock.2.html
- `mmap(2)`: `MAP_SHARED`, file mappings: https://man7.org/linux/man-pages/man2/mmap.2.html
- `fincore(1)`: file pages resident in the page cache: https://man7.org/linux/man-pages/man1/fincore.1.html
- `proc_pid_status(5)`, which defines `VmLck`: https://man7.org/linux/man-pages/man5/proc_pid_status.5.html
- `proc_meminfo(5)`: `MemAvailable`, `Cached`, `Mlocked`: https://man7.org/linux/man-pages/man5/proc_meminfo.5.html
- Kernel docs for `/proc/sys/vm`, which covers `drop_caches` and `swappiness`: https://docs.kernel.org/admin-guide/sysctl/vm.html
- Kernel docs on zram: https://docs.kernel.org/admin-guide/blockdev/zram.html
- Kernel docs on unevictable pages and `mlock`'d memory: https://docs.kernel.org/mm/unevictable-lru.html
- Firecracker v1.18.0 `docs/pmem.md`, "Memory usage" (shared pmem files can be paged out; lock them with `vmtouch` or similar): https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/pmem.md
- `vmtouch`, the tool the Firecracker docs mention: https://github.com/hoytech/vmtouch

### E10 results: pinning the shared Lean image (quick run, 1 trial per condition, 2026-11-26)

**Summary:** pinning did exactly what it is for. Under the same memory pressure, the **warmed** library was evicted (3438 → 194 MiB cached) and the next VM was as slow as a cold start. The **pinned** library stayed fully cached and the next VM was as fast as without pressure. Without pressure, pinning cost nothing.

- **Run:** `sudo experiments/run-e10.sh 1`, the quick end-to-end pass with **one trial per condition**. The full 3-trial run would add a measure of variance.
- **Raw data:** `experiments/results/e10-20261126-002433/` (`report.md`, `trials.jsonl`, plus a guest console, pin log and `e10.py` stderr per trial).
- **Spec:** E9a run 1 (pmem + DAX, 1024 MiB, heavy session, fresh VM per trial). Only the host cache state changes.

**Results (verified, n = 1 per condition):**

| Condition | `import Lean` open | Image in host cache: after setup → after pressure → before open | Pressure: allocated / lowest MemAvailable / zram swap used |
|---|---|---|---|
| C0 cold | 2148 ms | 0 → 0 → 1305 MiB | – |
| C1 warm | 1523 ms | 3438 → 3438 → 3438 MiB | – |
| C2 pinned | 1515 ms | 3438 → 3438 → 3438 MiB | – |
| C3 warm + pressure | **2181 ms** | 3438 → **194** → 1497 MiB | 12288 MiB / 491 MiB / 648 MiB |
| C4 pinned + pressure | **1514 ms** | 3438 → **3438** → 3438 MiB | 8704 MiB / 506 MiB / 648 MiB |

- The pin process locked the whole image: `VmLck` 3520512 kB = 3438 MiB. Warming took 1.3 s and `mlock` 0.2 s.

**What the numbers show:**

1. **Pinning protects against eviction (C3 vs C4, the isolated comparison).**
   - The same scripted pressure, down to about 500 MiB available, left only **194 MiB** of the warmed image in the cache, but all **3438 MiB** of the pinned one.
   - The next VM's `import Lean` took **2181 ms vs 1514 ms**: the warmed-then-evicted case behaved like a cold start, and the pinned case like an undisturbed warm one.
   - Pinning saved about **0.67 s (31%)** on that open.
2. **Pinning costs nothing when there is no pressure (C1 vs C2):** 1523 vs 1515 ms, the same within noise.
3. **The cold case reproduces E9b:** C0 took 2148 ms, against E9b's first VM at 2349 ms. The setup is consistent with the earlier experiments.
4. **The pressure hit the unpinned image harder:**
   - With nothing pinned, the pressure tool had to allocate **12288 MiB** to reach the floor: it first consumed the reclaimable 3.4 GiB of cached image, then more.
   - With the image pinned it reached the floor at **8704 MiB**, because the locked 3438 MiB was not reclaimable.
   - That difference (3584 MiB) is about the size of the image, which confirms the lock held under pressure.
5. **A VM pulls part of the image in just by booting:**
   - From a cold cache (C0), after the VM booted and `lean --server` started, about **1001 MiB** of the image was cached. That is the Lean binary, its shared libraries, and what the server maps at startup.
   - Opening `import Lean` raised that to **2440 MiB**.
   - So even a cold host pays the image cost partly during boot, before any user request (an observation; boot time was not measured separately here).

**What it costs:** **3438 MiB of host RAM, permanently locked**, once per host and shared by every VM. That RAM is unavailable for anything else, which the pressure run itself shows: the host reached the floor about 3.5 GiB sooner.

**Recommendation (not yet decided):**

- On a host that will run many sessions, **pin the Lean image**. It removes the cold or evicted first-open penalty (about +0.6–0.7 s) at a fixed cost of 3.4 GiB, under 10% of the roughly 38 GiB estimated for 50 heavy users (E9b).
- **Possible refinements:**
  - pin only the parts sessions actually use, about 2.3–2.4 GiB here;
  - combine pinning with huge pages (`tmpfs` with transparent huge pages) to also cut first-touch faults.

**Caveats:**

- **One trial per condition.** The direction is clear and the residency data explains it, but the open times have no variance estimate yet. The full run (`sudo experiments/run-e10.sh`, 3 trials) would provide one.
- **Pressure was applied and released before the VM booted.** That isolates *what survived*. A VM opening a document *during* sustained pressure was not tested.
- **The host has zram swap**, so part of the pressure went to compressed swap (648 MiB) rather than evicting page cache. A host with different swap settings would reclaim differently.

#### Sources / further reading

- `mlock(2)`: https://man7.org/linux/man-pages/man2/mlock.2.html
- Kernel docs on unevictable and `mlock`'d pages: https://docs.kernel.org/mm/unevictable-lru.html
- `fincore(1)`: https://man7.org/linux/man-pages/man1/fincore.1.html
- `proc_meminfo(5)` (`MemAvailable`, `Mlocked`): https://man7.org/linux/man-pages/man5/proc_meminfo.5.html
- Kernel docs on zram: https://docs.kernel.org/admin-guide/blockdev/zram.html
- Firecracker v1.18.0 `docs/pmem.md`, "Memory usage" (locking shared pmem files): https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/pmem.md

### E10 results: full run (3 trials per condition, 2026-11-26), and E10 conclusion

- **Run:** `sudo experiments/run-e10.sh`: 5 conditions × 3 trials, interleaved (C0…C4, then repeated).
- **Raw data:** `experiments/results/e10-20261126-002627/` (`report.md`, `trials.jsonl`, plus a guest console, pin log and `e10.py` stderr per trial).
- **Spec:** the same as the quick run (E9a run 1: pmem + DAX, 1024 MiB, heavy session, fresh VM per trial).

**Per-trial results (verified):**

| Trial | `import Lean` open | Image cached: setup → after pressure → before open | Pressure: allocated / lowest MemAvailable / zram used during / stopped by | Valid? |
|---|---|---|---|---|
| C0-t1, t2, t3 (cold) | 2132, 2125, 2153 ms | 0 → 0 → 1305 MiB | – | yes |
| C1-t1, t2, t3 (warm) | 1533, 1524, 1541 ms | 3438 → 3438 → 3438 MiB | – | yes |
| C2-t1, t2, t3 (pinned) | 1530, 1502, 1535 ms | 3438 → 3438 → 3438 MiB | – | yes |
| C3-t1 (warm + pressure) | **2158 ms** | 3438 → **238** → 1508 MiB | 12672 / 460 / 1314 MiB / floor reached | **yes** |
| C3-t2 (warm + pressure) | 1533 ms | 3438 → 3071 → 3115 MiB | 15360 / **3147** / **7215** MiB / safety: SwapFree < 1 GiB | **no**, see below |
| C3-t3 (warm + pressure) | 1566 ms | 3438 → 3215 → 3244 MiB | 15360 / **3294** / **7366** MiB / safety: SwapFree < 1 GiB | **no**, see below |
| C4-t1, t2, t3 (pinned + pressure) | **1523, 1524, 1526 ms** | 3438 → **3438** → 3438 MiB | 9088–9408 / 443–463 / 1314–1750 MiB / floor reached | yes |

**Valid results by condition** (median and range of the valid trials):

| Condition | Valid trials | `import Lean` open |
|---|---|---|
| C0 cold | 3 | **2132 ms** (2125–2153) |
| C1 warm | 3 | **1533 ms** (1524–1541) |
| C2 pinned | 3 | **1530 ms** (1502–1535) |
| C3 warm + pressure | 1 | **2158 ms** |
| C4 pinned + pressure | 3 | **1524 ms** (1523–1526) |

The quick run (n = 1) agrees: C3 2181 ms against C4 1514 ms.

#### Why two C3 trials are invalid: zram absorbed the pressure

- **What happened:** in C3-t2 and C3-t3, the pressure tool hit its safety stop (`SwapFree < 1 GiB`) while host `MemAvailable` was still about **3.2 GiB**, far above the 512 MiB floor. The cached image was barely touched (3071 and 3215 of 3438 MiB stayed cached).
- **Cause (inferred from the data):**
  - `pressure.py` filled every page with the same byte (`0x01`), which is **trivially compressible**.
  - This host swaps to **zram**, which compresses swapped-out pages and keeps them in RAM.
  - The kernel swapped about 6 GiB of the tool's pages into zram (7215 and 7366 MiB of swap used at peak), where they took almost no real memory. `MemAvailable` hardly fell, the tool kept allocating, and zram's 8 GiB capacity ran out before any real pressure built up.
  - In C3-t1, and in every C4 trial, the kernel reclaimed page cache instead and the floor was reached. Why the kernel chose differently between trials was not investigated: `vm.swappiness` is 60, and swap usage was carried over between trials.
- **Why C4 was not affected:** the pinned 3438 MiB could not be reclaimed, so less allocation was needed to reach the floor (about 9.1–9.4 GiB against 12.7 GiB). The floor was reached before zram filled.
- **Fix, if E10 is ever repeated (not applied):**
  - fill the pressure memory with **random, incompressible bytes**, so zram cannot absorb it;
  - let `run-e10.sh` re-run selected conditions only.
- **Lesson:** a synthetic memory-pressure tool must produce incompressible data on hosts with compressed swap (zram or zswap). The residency check (`fincore`) and the "stopped by" field are what caught this. Without them, the median for C3 (1566 ms) would have suggested, wrongly, that pinning barely matters.

#### E10 conclusion

1. **Pinning works:** under real memory pressure, an unpinned (warmed) image was evicted to 238 MiB cached, and the next VM's `import Lean` took **2158 ms**, about the same as a cold host (2132 ms). With the image pinned, it stayed fully cached and took **1524 ms**, the same as with no pressure at all.
   - That is about **0.63 s (29%) faster** on the first open after the host has been under pressure.
   - C3 has 1 valid trial against C4's 3, but it agrees with the quick run.
2. **Pinning costs nothing when there is no pressure:** 1530 against 1533 ms.
3. **Results are stable:** among valid trials, open times varied by at most about 2% within a condition.
4. **Cost:** 3438 MiB of host RAM permanently locked, once per host and shared by every VM. That is under 10% of the roughly 38 GiB estimated for 50 heavy users (E9b).
5. **Status:** E10 is **complete**. Pinning the Lean image on hosts that run many sessions is the **recommended** setting. It is not yet recorded as a decision.

#### Sources / further reading

- Kernel docs on zram (compressed swap in RAM): https://docs.kernel.org/admin-guide/blockdev/zram.html
- Kernel docs on zswap (a compressed swap cache, a related mechanism): https://docs.kernel.org/admin-guide/mm/zswap.html
- Kernel docs for `/proc/sys/vm` (`swappiness`, `drop_caches`): https://docs.kernel.org/admin-guide/sysctl/vm.html
- `mlock(2)`: https://man7.org/linux/man-pages/man2/mlock.2.html
- Kernel docs on unevictable and `mlock`'d pages: https://docs.kernel.org/mm/unevictable-lru.html
- `fincore(1)`: https://man7.org/linux/man-pages/man1/fincore.1.html

### E11 design: cold boot vs restore from a base snapshot of an uninitialized, idle Lean (done; results below)

**The question.** When a new user needs a session, how much sooner do they get their first result if their VM is **restored from a base snapshot** instead of **cold-booted**? The base snapshot is taken when `lean-agent` has just been started by systemd and `lean --server` is running but **not yet initialized** (idle).

**Why it matters.**
- Arch 0.2.0 assumes every session starts from such a base snapshot (`lean-agent-arch:0.2.0.md`, "Build the base snapshot"), but this has **never been measured, or even tried**.
- Every restore so far (E6, E7, E9a) was of a *warm* session that already had `import Lean` open.
- E11 gives the number that justifies, or does not justify, the snapshot build step for new sessions.

**What led here (prompts):**
- "I would like to run an experiment where we record the performance benefits of restoring the VM vs cold booting, or have we already done this ?"
- "yes design E11 around cold vs restor only and the snapshot for restore should be an unitialized idle lean process i.e. the lean-agent shortly after systemd starts the binary"

#### Background: the terms used below

- **Cold boot:** start a Firecracker process (through the jailer), configure the VM through the API, then `InstanceStart`. The guest kernel boots, systemd starts, `lean-mount.service` mounts `/opt/lean`, `app.service` starts `lean-agent`, and the agent starts `lean --server`.
- **Base snapshot:** a snapshot (VM state file plus memory file) of a VM taken at a chosen moment. It is restored many times, once per new session, and never modified. Here the moment is right after the agent and Lean have started, before any client has connected.
- **Restore:** start a fresh Firecracker process and `PUT /snapshot/load` with `resume_vm: true`. Firecracker maps the memory file `MAP_PRIVATE`: nothing is loaded up front, each guest page is read on first touch, and pages the guest writes become private copies (copy-on-write). The guest continues exactly where the snapshot left it, with the agent already listening on vsock.
- **Uninitialized, idle Lean:** `lean --server` waiting for `initialize`. E2a measured this state at **0 CPU ticks over 60 s**, so it is a safe moment to snapshot (section 8).
- **Time to first result:** from the moment a session is needed, here starting the jailer, until the first `import Lean` document has finished elaborating (`waitForDiagnostics` returns).

#### What changes between the two paths, and what doesn't

| | Cold boot | Restore |
|---|---|---|
| Start a Firecracker process (jailer) | yes | yes |
| Configure the VM | ~11 API calls: machine, kernel, drives, pmem, vsock, metrics, balloon | **one** call: `PUT /snapshot/load` |
| Guest kernel boot, systemd, mount, start agent and Lean | yes (about 1.4 s, from the E9 validation boot) | **skipped**: already done inside the snapshot |
| `initialize` handshake | yes | **yes**: the snapshot is uninitialized, as arch 0.2.0 specifies |
| Load `import Lean` (open the heavy document) | yes | yes |

So the restore saves at most the boot and configuration phases. Both paths still pay for `initialize` and for loading `import Lean` (1.5 s with pmem, E9a). E11 measures how much that saving is in practice, including any lazy-loading cost the restore pays afterwards.

#### Setup

- **VM spec:** the same for both paths, and the same as E9a run 1:
  - `LEAN_DEV=pmem` (with DAX), 1024 MiB, 2 vCPU, **no network**, `vm.overcommit_memory=1` (D21);
  - devices as in `boot-dev-vm.sh`: rootfs, `app`, Lean pmem, vsock, metrics file and statistics-only balloon;
  - kernel boot arguments `console=ttyS0 reboot=k panic=1`.
- **Host cache state, controlled:**
  - **The Lean image is pinned** in host RAM for the whole experiment (`experiments/pin_file.py --lock`, E10), so the library is equally available to both paths and is not a variable.
  - **The base snapshot's memory file is warm in the host cache** for restores (read once before the trials). That is the realistic state, because one base snapshot serves many restores.
  - The cold-boot path similarly finds the kernel and rootfs warm after the first trial.
- **Interleaved trials:** 5 cold boots and 5 restores, alternating (cold, restore, cold, …), so host-state drift does not line up with one path.
- **Fresh chroot and Firecracker process for every trial.**
  - A cold trial gets a fresh rootfs copy.
  - A restore gets a reflink copy of the **base rootfs**, the rootfs as it was when the base snapshot was taken, which Firecracker `fsync`s at snapshot time. It also gets hard links to the shared snapshot files and to the Lean and `app` images (D22: the identical image at the identical path).
- **All timing comes from the host clock,** in one script (`experiments/e11.py`) that launches the jailer and makes the API calls itself, mirroring `boot-dev-vm.sh`. The existing boot script does not record per-phase timestamps.

**Step 1: build the base snapshot** (once, before the trials):

1. Cold-boot a VM with the spec above.
2. Wait until the agent answers `CONNECT 5000` on vsock. That means systemd has started `lean-agent`, and the agent has started `lean --server`. The probe connection closes immediately and leaves no LSP state, because no `initialize` is sent.
3. **Confirm the VM is idle** with the host-side rule from section 9 (H1): the `fc_vcpu` threads together used ≤ 10% of one core over 5 s.
   - The settle time is kept short, "shortly after systemd starts the binary", but long enough for H1 to pass.
   - E2a suggests an uninitialized Lean is idle almost immediately.
4. `PATCH /vm` Paused, then a Full `PUT /snapshot/create` (`base.state`, `base.mem`), then keep a copy of the rootfs as `base-rootfs.ext4`.
5. Record the build time for each part, the file sizes, and the time from `InstanceStart` to the snapshot.

**Step 2: timed phases per trial** (host timestamps; every phase is a difference between them):

| Phase | Cold boot | Restore |
|---|---|---|
| P1 launch | jailer started → API socket exists | same |
| P2 configure | API calls through `InstanceStart` | `PUT /snapshot/load` (resume) |
| P3 to ready | → the agent answers `CONNECT 5000` | → the agent answers `CONNECT 5000` (vsock was reset on restore) |
| P4 `initialize` | `initialize` request → response | same |
| P5 first result | `initialized` + `didOpen` of the `import Lean` document → `waitForDiagnostics` returns | same |
| P6 next edit (steady state) | one `didChange` → `waitForDiagnostics` | same |

- **Time to ready** = P1 + P2 + P3.
- **Time to first result** = P1 through P5. **This is the headline number.**
- P6 checks that a restored session runs at normal speed once it is going.

**Also recorded:**

- host `MemAvailable` before and after each trial;
- Firecracker's RSS once the first result is in, which shows how much of the base snapshot's memory a restored VM actually touched;
- the base snapshot's sizes (apparent and allocated).

**Expected (unverified):**

- Cold time to first result ≈ launch + configure (~0.1 s) + boot to agent ready (~1.5 s) + `initialize` + `import Lean` (~1.5 s), so about **3 s**.
- Restore ≈ launch + load (~0.03 s) + reconnect + `initialize` + `import Lean`, so about **1.6–1.8 s**.
- The restore should save roughly **the boot time, about 1.3–1.5 s**, and pay a small lazy-loading cost for the pages the session touches.

**Decided but worth noting:**

- **Full base snapshot (1024 MiB memory file).** An uninitialized VM has touched only part of its RAM, so a `mincore` Diff would be smaller (E7 showed a `mincore` diff loads on its own). Snapshot size is not the question here; it could be a follow-up.
- **Only two paths, as asked.** A warm-session snapshot (Lean already initialized with `import Lean` loaded) is excluded. It would skip P4 and most of P5 too, but it conflicts with arch 0.2.0's plain-LSP design, where the browser sends `initialize` itself.

**Risks:**

- The base snapshot is taken very early after boot. Firecracker's docs warn that snapshots taken **during early kernel boot** may crash on resume (`snapshot-support.md`, "Limitations"). Waiting for the agent and the H1 idle check put the snapshot well after boot completes. A failed restore is recorded as a result, not hidden.
- **Clones of one base snapshot share the guest's random-number state and identity** (`docs/snapshotting/random-for-clones.md`). That does not matter for timing, but it does matter for production.

**Raw data (planned):** `experiments/results/e11-<timestamp>/` (`report.md`, `e11.json`, `e11.log`, `pin.log`, plus a guest console per VM).

**Status: built (2026-11-26).**

| File | Role |
|---|---|
| `experiments/e11.py` | one script for the whole experiment, run as root. **Step 1:** stages and cold-boots the build VM (`vm1`), waits for the agent, applies the H1 idle check, pauses, takes a Full snapshot, copies the rootfs, then warms `base.mem` in the host cache. **Step 2:** interleaved trials, cold in `vm1c` and restore in `vm1r`, each with a freshly staged chroot and Firecracker process. Records P1–P6 on the host's monotonic clock, plus Firecracker's RSS and host `MemAvailable`. Writes `e11.json` and `report.md` |
| `experiments/run-e11.sh` | checks that no VM is running and all files exist, pins the Lean image (`pin_file.py --lock`) for the whole run, runs `e11.py`, then cleans up (stops the VMs, releases the pin, hands ownership of the results to the user) |

- **The cold path mirrors `boot-dev-vm.sh`** with `NET=0`, `LEAN_DEV=pmem` and 1024 MiB: the same API calls, devices and kernel arguments, through the same jailer invocation (`--cgroup-version 2 -- --enable-pci`, uid 10001). It does not call the boot script, so every phase can be timestamped.
- **Not yet run.**

#### Sources / further reading

- Firecracker v1.18.0, snapshot support (create and load, `MAP_PRIVATE` memory, limitations such as early-boot snapshots, vsock reset): https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/snapshotting/snapshot-support.md
- Firecracker v1.18.0, handling page faults on snapshot resume (lazy loading, userfaultfd): https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/snapshotting/handling-page-faults-on-snapshot-resume.md
- Firecracker v1.18.0, randomness and identity for clones: https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/snapshotting/random-for-clones.md
- Firecracker v1.18.0 API spec (`/snapshot/create`, `/snapshot/load`, `/vm`): https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/src/firecracker/swagger/firecracker.yaml
- `systemd-analyze(1)` (boot-time breakdown, as used in the E9 validation boot): https://man7.org/linux/man-pages/man1/systemd-analyze.1.html
- LSP 3.17, `initialize` (why a restored uninitialized session still pays the handshake): https://microsoft.github.io/language-server-protocol/specifications/lsp/3.17/specification/#initialize
- Arch 0.2.0, the base-snapshot design being tested: [lean-agent-arch:0.2.0.md](lean-agent-arch:0.2.0.md)

### E11 results: cold boot vs restore from a base snapshot (2026-11-26)

**Summary.** Restoring a new session from a base snapshot of an uninitialized, idle Lean gave the user their first `import Lean` result in **1.84 s instead of 3.49 s**: **1.65 s sooner, about 1.9× faster**. The VM was ready for a client in **19 ms instead of 1.7 s**. Once running, a restored session was exactly as fast as a cold-booted one.

- **Run:** `sudo experiments/run-e11.sh`: 5 cold boots and 5 restores, interleaved, with 0 failed trials.
- **Raw data:** `experiments/results/e11-20261126-004247/` (`report.md`, `e11.json`, `e11.log`, `pin.log`, plus a guest console for the build VM and every trial).
- **Spec:** "E11 design" above:
  - pmem + DAX, 1024 MiB, 2 vCPU, no network, `vm.overcommit_memory=1`;
  - the Lean image pinned (E10), and the base memory file warmed in the host cache;
  - all times measured on the host's monotonic clock.

**The base snapshot build (verified):**

| Measurement | Value |
|---|---|
| `InstanceStart` → agent answers `CONNECT` | 1750 ms |
| Idle check (H1): vCPU ticks in the last 5 s window | **1 tick** (limit 50). It passed on the 2nd window |
| Agent ready → snapshot taken | 10.0 s (two 5 s idle-check windows) |
| Pause | 0.6 ms |
| Full snapshot create | 539 ms |
| `InstanceStart` → snapshot done | 12.3 s |
| Memory file | 1024 MiB, fully allocated. State file 66 KiB |
| Warming the memory file in the host cache | 69 ms |

**Phases, median (min–max) of 5 trials each (verified):**

| Phase | Cold boot | Restore | Restore saves |
|---|---|---|---|
| P1 launch (jailer → API socket) | 10 ms (8–11) | 11 ms (8–12) | – |
| P2 configure (cold: 9 API calls including `InstanceStart`; restore: `PUT /snapshot/load`) | 24 ms (21–29) | 6 ms (5–8) | 18 ms |
| P3 to agent ready (`CONNECT` answered) | **1667 ms** (1627–1772) | **2 ms** (2–3) | **1665 ms** |
| P4 `initialize` | 71 ms (61–85) | 13 ms (11–15) | 58 ms |
| P5 first result (`import Lean` elaborated) | 1690 ms (1688–1743) | 1809 ms (1795–1818) | **−119 ms** (the restore is slower) |
| P6 next edit | 205 ms (203–212) | 206 ms (204–209) | – |
| **Time to ready (P1–P3)** | **1698 ms** (1663–1810) | **19 ms** (18–20) | **1679 ms** |
| **Time to first result (P1–P5)** | **3485 ms** (3413–3615) | **1840 ms** (1829–1852) | **1646 ms** |
| Firecracker RSS after first result | 2361 MiB (2357–2363) | 2072 MiB (2065–2077) | 289 MiB less |

**What the numbers show:**

1. **The restore removes the whole boot.**
   - Kernel, systemd, `lean-mount.service`, the agent and starting `lean --server`: 1.67 s, replaced by 2 ms until the agent answers.
   - Configuration also shrinks, from 9 API calls to one snapshot load (24 → 6 ms).
2. **Restored sessions have a much faster `initialize`** (13 against 71 ms). The cold VM's Lean had *just* started, while the snapshotted one had been idle for 10 s and was fully settled (inferred).
3. **The restore pays a small lazy-loading cost when the first document is processed.** P5 is about **120 ms (7%) slower** after a restore.
   - Firecracker maps the memory file copy-on-write and loads pages on first touch, so the first heavy work fault-loads the guest memory it needs, and copies whatever it writes.
   - This matches the warm-restore penalties seen in E6, E7 and E9a (+12 to +26 ms per edit), scaled up to a whole `import Lean`. That is inferred; the faults were not counted.
4. **Once running, the two are identical:** the next edit took 205 against 206 ms.
5. **A restored VM uses less host memory:** 2072 against 2361 MiB RSS.
   - A restored VM only loads the guest pages it actually touches, while a cold boot touches memory during kernel and systemd start-up (inferred).
   - RSS here also counts the shared pmem library pages in full (see E9b for why PSS is the fairer measure), the same way for both paths.
6. **Results are stable:** every phase varied by at most a few percent across trials. The base snapshot taken 10 s after the agent started restored correctly all 5 times. The early-boot snapshot risk in Firecracker's docs did not show up.
7. **The prediction was close:** expected about 3 s cold and 1.6–1.8 s restored; measured 3.49 s and 1.84 s.

**What this means for the design:**

- **Arch 0.2.0's base-snapshot start is worth it:** every new session gets its first result 1.65 s sooner (47% less waiting). The cost is a one-time build of about 12 s and a 1 GiB memory file shared by all restores.
- **After a restore, `import Lean` is now 98% of the wait** (1.81 of 1.84 s). The library is already pinned (E10) and served without copies (E9), so what remains is Lean's own import work: mapping `.olean` files and initializing the environment.
  - Skipping that would need a snapshot with the imports **already loaded**, meaning an initialized Lean with a document open. That conflicts with arch 0.2.0's plain-LSP design, where the browser sends `initialize` itself, so it stays out of scope unless the architecture changes.
- The next improvements would come from Lean's import time, or from snapshots that already have a worker with common imports loaded. Both are design questions, not tuning.

**Caveats:**

- **Warm host cache, by design:** the base memory file and the Lean image were in RAM. A host where the base snapshot has been evicted would show the cold-restore penalties seen earlier (E6/E7: +200 to +420 ms on the first edit).
- **5 trials per path, one host, one session type** (heavy). A light (`Init`-only) session would show a bigger *relative* gain, because its import is short.
- **The 10 s between agent start and snapshot** came from the idle-check windows, not from any need to wait. A shorter window could snapshot sooner, but the build cost is paid once, so it hardly matters.

#### Sources / further reading

- Firecracker v1.18.0, snapshot support (create and load, `MAP_PRIVATE` memory, limitations): https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/snapshotting/snapshot-support.md
- Firecracker v1.18.0, handling page faults on snapshot resume (lazy loading on first touch): https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/snapshotting/handling-page-faults-on-snapshot-resume.md
- `mmap(2)`, `MAP_PRIVATE` copy-on-write semantics: https://man7.org/linux/man-pages/man2/mmap.2.html
- `systemd-analyze(1)` (breaking down guest boot time, for a follow-up on the 1.67 s): https://man7.org/linux/man-pages/man1/systemd-analyze.1.html
- LSP 3.17, `initialize`: https://microsoft.github.io/language-server-protocol/specifications/lsp/3.17/specification/#initialize
- Arch 0.2.0, the design being tested: [lean-agent-arch:0.2.0.md](lean-agent-arch:0.2.0.md)

### E8 design: many VMs evicted at the same moment (designed 2026-11-26; done, results below)

**The question.** Every snapshot measured so far (E6, E7, E9a, E11) evicted **one VM on an otherwise quiet host**. With about 50 users, idle VMs will often be evicted together, for example when a group of users stops at the same time. What does evicting N VMs at once cost the host in time, memory and disk writes, and does that cost grow linearly with N or hit a limit?

**Why it matters.**
- The arch assumes eviction **frees** host memory. But a snapshot is first written into the host **page cache** while the VM still holds its own RAM, so for a while eviction might **use more** memory, not less. If the host evicts *because* it is short on memory, that dip arrives at the worst moment.
- The capacity estimate (about 38 GiB for 50 users, E9b) assumes eviction is cheap and fast. E8 checks that assumption at scale.
- Disk writes wear the SSD. The total bytes written per eviction matter for a host that evicts all day.

#### Background: the terms used below

- **Eviction** (in this project): pause the VM (`PATCH /vm` `Paused`), write a snapshot (`PUT /snapshot/create`), then stop its Firecracker process so the host gets its RAM back.
- **Dirty pages and writeback.** When a program writes a file, Linux first copies the data into the page cache and marks it **dirty**. A kernel thread writes it to disk later (**writeback**). `snapshot/create` can return before its data is on disk.
- **`vm.dirty_background_ratio` / `vm.dirty_ratio`.** Two thresholds, as a percentage of available memory. Above the first, background writeback starts. Above the second, **the writing process itself is throttled** until enough is written to disk. On this host they are 10% and 20%; with about 12 GiB available that is roughly **1.2 GiB** and **2.4 GiB** of dirty data.
- **`sync`.** Blocks until all dirty data has reached the disk. "Eviction done" without `sync` means "in the page cache". With `sync` it means "on the SSD".
- **`/proc/diskstats`.** The kernel's per-disk counters. "Sectors written" (512 bytes each) is what actually reached the NVMe drive, **after** btrfs's zstd compression. `/srv/jailer` is on btrfs with `compress=zstd:1`, so it can be much less than the file sizes.
- **`compsize`.** Reports how btrfs stored a file: its size on disk after compression, against its apparent size.
- **`pswpout`** (from `/proc/vmstat`). Pages the host has swapped out. It matters here because Firecracker's `mincore` Diff only sees pages that are **resident** in host RAM. A guest page the host swapped to zram would silently be missing from the Diff.

#### Hypotheses (predictions, written before running)

- **P1, page-cache dip:** host `MemAvailable` drops during eviction by up to the size of the snapshots written, and only comes back once the Firecracker processes exit (their RAM is freed) and the dirty data is written back (clean cache becomes reclaimable).
- **P2, throttling limit:** while the snapshots written so far are under about 2.4 GiB of dirty data, `snapshot/create` runs at memory speed (E7: about 0.5–0.7 s per 1 GiB). Above that (Full: N ≥ 3), the writers are throttled to the disk's write rate, so create time per VM rises sharply with N.
- **P3, Diff scales better:** `mincore` Diff writes about 720 MiB per VM against 1024 MiB for Full (E9a run 5), so it hits the limit later and finishes sooner.
- **P4, compression:** bytes reaching the SSD (diskstats) are well below the apparent snapshot size, because untouched guest memory is zeros and compresses to almost nothing.

#### Setup (the current baseline, not the original E7 one)

| Item | Value | Why |
|---|---|---|
| VMs | **1, 2, 4, 8** at once, jailer ids `vm1`…`vm8` | doubling shows whether cost is linear. 8 × ~0.75 GiB of private memory plus one shared library (~1.6 GiB) is about 7.6 GiB, inside the ~12 GiB available |
| Each VM | 1024 MiB (A2: one file session per VM), 2 vCPU, `NET=0`, `LEAN_DEV=pmem` (D22, D23), overcommit 1 (D21) | the configuration E9a, E10 and E11 settled on |
| Lean image | **warm, not pinned** (read once into the host cache before each trial) | pinning would lock 3.4 GiB and shrink the room the page-cache dip has, mixing E10's question into this one |
| Session per VM | `initialize`, the small `Init` document, then the `import Lean` document, all VMs **in parallel**; then 25 s with the connection open (answering Lean's refresh requests, as in E7), close it, and wait until every VM passes the E11 idle check (H1: ≤ 10% of a core over 5 s, all VMs in the same window) | eviction only happens to idle VMs (A1, D20) |
| Variants | **Full** and **`mincore` Diff** (no dirty tracking) | the two variants that load on their own (E7) |
| Before each trial | delete the previous trial's snapshot files, `sync`, drop the host page cache, re-warm the Lean image | every trial starts with the same disk and cache state |
| Trials | 3 per (N, variant), interleaved: N = 1, 2, 4, 8 for Full, then the same for Diff, repeated 3 times | 24 evictions in total, about 30–40 min (estimate) |

#### Procedure for one trial

1. Boot N VMs in parallel and wait until every agent answers on vsock port 5000.
2. Run the session in all N VMs in parallel, then wait until all are idle.
3. Record the host state (the "before" sample).
4. **Barrier:** N threads, one per VM, all released at the same instant. Each sends `PATCH /vm` `Paused`, then `PUT /snapshot/create`, and records the start and end time of each call.
5. Once all N creates have returned, stop all N Firecracker processes.
6. Run `sync` and time it.
7. **Validation:** restore each snapshot, one at a time, into a fresh jailer (`vm<n>r`), reconnect and make one edit to the heavy document. The trial only counts if every restore gets a correct response. This is what catches a Diff that is missing swapped-out pages.

#### Measured

- **Per VM:**
  - pause time and snapshot-create time;
  - memory file: apparent size, allocated size (`stat`) and on-disk size after compression (`compsize`);
  - Firecracker `Private_Dirty` just before the barrier (the RAM the snapshot has to cover);
  - the validation restore: load time, and the first-edit time.
- **Per trial:**
  - wall time from the barrier to the last create returning ("in page cache"), and to the end of `sync` ("on disk");
  - bytes written to the NVMe drive (`/proc/diskstats` sectors written, before vs after `sync`) and the resulting throughput;
  - host **`MemAvailable`, `Dirty` and `Writeback`** sampled every 100 ms from the barrier to the end of `sync`, so the dip in P1 can be seen as a curve, not only as start and end values;
  - host `pswpout` before vs after. **A Diff trial with any swap-out is flagged**, even if its restores pass.

#### Output and safety

- **Scripts (built 2026-11-26):** `experiments/run-e8.sh` (root; preconditions, the trial loop, a one-line summary per trial, the report) and `experiments/e8.py` (`trial`: cache setup, boot, sessions, idle check, barrier, sampling, validation, one JSON line; `report`: writes `report.md`). Like E11, `e8.py` launches the jailer and makes the API calls itself, mirroring `scripts/boot-dev-vm.sh` with `NET=0`, `LEAN_DEV=pmem`, 1024 MiB.
- **Usage:** `sudo experiments/run-e8.sh` (3 rounds, 24 trials); `sudo experiments/run-e8.sh 1` (one round, 8 trials); `sudo experiments/run-e8.sh 1 "1 2"` (smoke test, N = 1 and 2 only).
- **Raw data (planned):** `experiments/results/e8-<timestamp>/` (`report.md`, `trials.jsonl`, the 100 ms samples per trial, guest consoles).
- **Safety stop:** before booting N VMs, the runner checks that `MemAvailable` is at least N × 1.2 GiB + 2 GiB, and skips that N otherwise.
- **Effects outside the repo:** jailer chroots `vm1`…`vm8` and `vm1r`…`vm8r` under `/srv/jailer/firecracker/` are deleted and recreated every trial (this deletes E11's base snapshot in `vm1`; its results are already recorded), up to about 8 GiB of snapshot files there per trial (deleted before the next trial), and dropped host page caches.

#### Changes from the original plan, and why

- **N = 1, 2, 4, 8 instead of 1, 2, 4:** the original plan assumed about 7 GiB available. The host now has about 12 GiB, and pmem cut each VM's private memory to about 720 MiB (E9b), so 8 fits. 8 is also the first N whose Diff snapshots (about 5.6 GiB) exceed the dirty limit by a wide margin.
- **pmem + DAX and 1024 MiB instead of the E7 baseline:** E8 measures the setup that will actually be used.
- **The idle check is added after E7's 25 s idle wait:** the check is the actual eviction rule. The 25 s stays so Lean's roughly 17 s refresh tail is over, as in every earlier experiment.
- **Added:** the `Dirty` and `Writeback` time series, `compsize`, swap-out detection and validation restores. The original plan measured only start and end values, which would hide P1 and P2.
- **Not included (possible E8b):** restoring many VMs at the same moment (the reverse problem: many users coming back at once).

#### Sources

- Linux kernel docs, `/proc/sys/vm` (`dirty_ratio`, `dirty_background_ratio`, `dirty_expire_centisecs`, `drop_caches`): https://docs.kernel.org/admin-guide/sysctl/vm.html
- Linux kernel docs, `/proc/meminfo` (`Dirty`, `Writeback`, `MemAvailable`) and `/proc/diskstats`: https://docs.kernel.org/filesystems/proc.html and https://docs.kernel.org/admin-guide/iostats.html
- `sync(1)`: https://man7.org/linux/man-pages/man1/sync.1.html
- btrfs compression and `compsize`: https://btrfs.readthedocs.io/en/latest/Compression.html
- Firecracker v1.18.0 snapshot docs (Diff via `mincore`, swap must be disabled; disk-space provisioning): https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/snapshotting/snapshot-support.md
- Firecracker v1.18.0 API spec (`PATCH /vm`, `PUT /snapshot/create`): https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/src/firecracker/swagger/firecracker.yaml

**Original plan (as written before E7):**

- **Script:** `e8.py <Full|Diff> <vm numbers…>`, run as root. The VMs are booted beforehand with `boot-dev-vm.sh <n>`, `NET=0`.
- **Steps:**
  1. Every VM gets the heavy session in parallel, then 25 s idle.
  2. All VMs are paused and snapshotted **at the same moment** (a barrier), then `sync`.
- **Measured:**
  - per-VM pause time, create time and memory-file sizes;
  - total wall time with and without the final `sync`;
  - MiB written to the host disk (`/proc/diskstats`) and the throughput;
  - host MemAvailable before eviction and after stopping the VMs.
- **Scaling:** run with 1, 2 and 4 VMs. The host has 15 GiB in total, about 7 GiB available, so use the smallest `MEM_SIZE_MIB` that E7 shows works.


### E8 results: many VMs evicted at the same moment (2026-11-26)

**Summary:**
- Evicting 8 VMs at once works and scales smoothly: all 8 snapshots are written in **2.9 s** and are on disk in **4.3 s**.
- Each 1 GiB snapshot reaches the SSD as only **~145 MiB**, because btrfs compression shrinks it **~7×**. That makes D25's wear estimate about 7 times too pessimistic.
- Host memory never dipped during eviction. Each VM gave back **~740 MiB** as soon as its Firecracker process exited.
- **`mincore` Diff brings nothing on this host,** and is sometimes 5× worse on disk. **Full** is the variant to use.
- All 24 trials were valid, and all 84 validation restores answered an edit correctly.

**Setup:** as in "E8 design". 3 rounds × (Full, Diff) × N = 1, 2, 4, 8, interleaved.
- Each VM: 1024 MiB, pmem + DAX, about 720 MiB of private guest memory before eviction (`Private_Dirty` 715–733 MiB in every VM).
- Host: 15.6 GiB RAM, about 11 GiB available at the start; NVMe SSD with btrfs `compress=zstd:1`; `dirty_ratio` 20, `dirty_background_ratio` 10.

**Raw data:** `experiments/results/e8-20261126-011810/`: `report.md` (tables), `trials.jsonl` (everything per trial and VM), `<variant>-n<N>-t<trial>.samples.json` (the 100 ms time series), and guest consoles.

#### Results (median of 3 trials; verified)

| Variant | N | Snapshot time per VM | Barrier → all written (page cache) | Barrier → on SSD (after `sync`) | Snapshot size: apparent / allocated / on disk (sum) | Bytes reaching the SSD | MemAvailable: before → lowest → after stop | Peak `Dirty` | Validation restore: first edit |
|---|---|---|---|---|---|---|---|---|---|
| Full | 1 | 550 ms | 0.55 s | 1.10 s | 1024 / 1024 / **133** MiB | **171 MiB** | 10961 → 10961 → 11703 MiB | 948 MiB | 219 ms |
| Full | 2 | 740 ms | 0.74 s | 1.20 s | 2048 / 2048 / 267 MiB | 313 MiB | 10251 → 10242 → 11707 | 1470 MiB | 219 ms |
| Full | 4 | 1633 ms | 1.68 s | 2.42 s | 4096 / 4096 / 535 MiB | 592 MiB | 8750 → 8705 → 11743 | 1337 MiB | 215 ms |
| Full | 8 | 2882 ms | **2.88 s** | **4.32 s** | 8192 / 8192 / **1073** MiB | **1158 MiB** | 5817 → 5763 → 11735 | 932 MiB | 334 ms |
| Diff | 1 | 446 ms | 0.45 s | 0.94 s | 1024 / 719 / 125 MiB | 160 MiB | 10992 → 10992 → 11736 | 546 MiB | 220 ms |
| Diff | 2 | 606 ms | 0.70 s | 1.24 s | 2048 / 1438 / 718 MiB | 762 MiB (292–879) | 10234 → 10234 → 11708 | 1226 MiB | 220 ms |
| Diff | 4 | 1390 ms | 1.39 s | 2.06 s | 4096 / 2894 / 1676 MiB | 1723 MiB (1054–2205) | 8744 → 8731 → 11690 | 1337 MiB | 220 ms |
| Diff | 8 | 2666 ms | 2.72 s | 4.10 s | 8192 / 5788 / 1008 MiB | 1083 MiB (1082–2837) | 5747 → 5734 → 11701 | 916 MiB | 284 ms |

#### Findings

1. **Compression is the biggest effect: a 1 GiB Full snapshot is ~133 MiB on disk** (P4 confirmed, more strongly than expected).
   - Every Full file compressed to 133–136 MiB (one outlier: 233 MiB). The SSD received about **145 MiB per VM** at N = 8, metadata included.
   - Two things compress: untouched guest memory (about 300 MiB of zeros) and Lean's own ~720 MiB, which still shrinks to roughly 130 MiB.
   - "Bytes reaching the SSD" is measured from `/proc/diskstats`, after compression. It does not include the drive's internal write amplification.
2. **The `mincore` Diff is either as small as Full or about 5× bigger, unpredictably** (P3 refuted).
   - Per VM, Diff files were either **124–134 MiB** or **593–717 MiB** on disk, nothing in between. The second group is about the file's allocated size, i.e. **stored uncompressed**. 9 of the 45 Diff files in the N ≥ 2 trials landed in it.
   - Likely cause (**inferred, not verified**): btrfs's `compress` mount option (not `compress-force`) uses a heuristic, and stops compressing a file once a write does not compress well. A Diff writes only resident pages, so its first writes may happen to look incompressible.
   - Diff's only advantage was speed: snapshots were 6–19% faster. It also requires swap to be off, which the host does not do.
   - **On this host, Full is the better choice:** consistently small on disk, no swap condition, and every restore loads on its own.
3. **No memory dip** (P1 not observed in `MemAvailable`).
   - `MemAvailable` moved by at most about 60 MiB between the barrier and the last snapshot, even with 8 GiB being written.
   - Why (**inferred**): the snapshot data enters the page cache as dirty pages, and `MemAvailable` counts page cache as available. The transient cost is real but small and bounded: `Dirty` peaked at **0.9–1.5 GiB** whatever N was, because the kernel throttles writers to keep dirty data near its limit.
   - **The memory comes back when Firecracker exits, not when the data reaches disk:** about **740 MiB per VM** (8 VMs: 5.8 → 11.7 GiB within about 1.5 s of stopping them). `sync` freed nothing more.
4. **No sharp cliff; throughput saturates instead** (P2 partly confirmed).
   - From N = 2 on, the host turns guest memory into snapshot files at about **2.4–2.8 GiB/s**, so the time per VM grows roughly linearly: **~0.36 s per additional 1 GiB VM**.
   - The SSD itself was far from busy: about **250–290 MiB/s** of compressed writes. The limit is therefore the write path before the disk, most likely zstd compression in writeback or the throttled page-cache copy (**inferred**).
   - Throttling (the `Dirty` plateau around 0.9–1.5 GiB) controls the pace gradually, instead of at one threshold.
5. **Restores after a mass eviction were a little slower:** the first edit took 215–220 ms for N ≤ 4, and **260–356 ms at N = 8** (load 10–16 ms instead of 6–9 ms).
   - Likely cause (**inferred**): 8 GiB of fresh snapshot files plus the 3.4 GiB Lean image filled most of the host page cache, so some pages had to come back from disk and be decompressed. That is still below the cold-cache penalty (+200–420 ms).
6. **Side finding:** opening `import Lean` in all VMs at once got slower with N: 1.6 s alone, 1.8 s with 4, **2.6 s with 8**. 8 VMs × 2 vCPU = 16 vCPUs on a 16-thread host, so this is CPU contention (inferred).

#### What this means for the design

- **Mass eviction is cheap enough to be the response to memory pressure.**
  - Evicting 8 VMs gives back about 5.9 GiB within about 3–4.5 s (2.9 s to write, plus about 1.5 s for the processes to exit).
  - Extrapolating linearly (not measured), evicting 50 VMs would take about 18 s.
- **Evicting under memory pressure does not make things worse first.** The only transient cost is at most about 1.5 GiB of dirty page cache, capped by the kernel. The pressure trigger still needs a margin of that size.
- **Use Full snapshots** (a candidate decision, not recorded yet: on this host they are as small on disk as the Diff, consistent, and need no swap condition).
- **SSD wear is about 7× lower than D25 assumed.** At ~150 MiB per eviction, with the same assumed 300 TBW drive and 50 users:

| Eviction trigger | Evictions per hour (assumed) | Written per day | ~300 TBW drive lasts |
|---|---|---|---|
| ~1 s after idle | 1000 | ~3.5 TiB | ~2.5 months |
| ~47 s after idle (H1 + H2) | 250 | ~0.9 TiB | ~10 months |
| 10 min after idle | 50 | ~0.18 TiB | ~4 years |
| only under memory pressure | load-dependent | less | longer |

  - D25's conclusion still stands: evicting on every idle moment wears the drive in months, while a need-based trigger lasts years.

#### Caveats

- **Compression depends on what is in memory.** These were fresh sessions: one `import Lean` document and a few edits. A long session with more touched memory (heap growth, garbage) would compress less. Wear numbers for long sessions are unmeasured.
- **One host, one drive, one filesystem.** Without btrfs compression (for example ext4 or XFS), Full snapshots would write the full 1 GiB, and the Diff would be the better variant.
- **All N VMs were idle and paused at exactly the same moment.** Real evictions would be staggered, which only makes them easier.
- **The validation restores were sequential, and ran right after the eviction.** Restoring many VMs at once (many users returning together) is still untested: the possible E8b.
- **One Full trial had 2 swapped-out host pages** (Full-n8-t1). Full snapshots do not depend on residency, and its restores passed.

#### Sources

- Linux kernel docs, `/proc/meminfo` (`MemAvailable`, `Dirty`, `Writeback`): https://docs.kernel.org/filesystems/proc.html
- Linux kernel docs, `/proc/sys/vm` dirty settings: https://docs.kernel.org/admin-guide/sysctl/vm.html
- Writeback throttling ("dirty throttling", `balance_dirty_pages`): LWN, "No-I/O dirty throttling", https://lwn.net/Articles/456904/
- btrfs compression (`compress` vs `compress-force`, the heuristic, `compsize`): https://btrfs.readthedocs.io/en/latest/Compression.html
- Firecracker v1.18.0 snapshot docs: https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/snapshotting/snapshot-support.md
- `/proc/diskstats` fields: https://docs.kernel.org/admin-guide/iostats.html

## 11. Decision trail: the questions that drove each step

This section records **the prompts that led to each insight or decision**, quoted verbatim (typos included), in the order they were asked. It is meant to recover the line of thinking at each point: what was being wondered about, and what it changed. Every entry has:

- **Prompt**, the exact words;
- **Context**, what was known or stuck at that moment;
- **Led to**, the outcome, with a pointer to the section or decision where it is documented.

The exchanges come from one Claude Code session spanning 2026-11-21 to 2026-11-26. New entries are added as the project continues.

**What came before:** exercise 1 (the vsock echo server) and the architecture discussion that led from arch 0.1.0 to arch 0.2.0 have their own trail in [early-decision-trail:0.1.0.md](early-decision-trail:0.1.0.md). The idea behind E9 first appeared there (entry 27).

### Phase 1: building `lean-agent` as a byte pipe (sections 1–6)

1. **Prompt:** "So let's get this straight. How many pipes do we have, or how many pipes does the lean agent have access to?"
   - **Context:** starting milestone 1 of the agent, and building a mental model of the process plumbing.
   - **Led to:** the model of 2 pipes to Lean (stdin write end, stdout read end), with stderr inherited, plus 2 sockets (the listener and the current connection). See D3 and D4.
2. **Prompt:** "So should the STD pipe stay open so that the LSP, like maybe there's like a end of session type of thing going on for the LSP protocol? Is that why?"
   - **Context:** the spec said "never close Lean's stdin", and the reason was not yet clear.
   - **Led to:** tying the rule to the earlier observation that `lean --server` exits on stdin EOF ("Stream was closed"), so closing stdin would lose the session. See **D5**.
3. **Prompt:** "I would assume that since there's no place to copy these bytes to, when there's no connection, the lean output should just This is weird. I guess it would just be truncated."
   - **Context:** what should happen to Lean's output while no client is connected.
   - **Led to:** the first decision to *hold* the output instead of dropping it, because dropping can tear LSP frames. It was revisited later (entries 11–13).
4. **Prompt:** "Why don't we do the implementation step by step, and you can run the tests step by step after each implementation or partial implementation."
   - **Context:** milestone 1 was too big to build in one go.
   - **Led to:** steps 1–3, each with its own deterministic tests. See section 6.
5. **Prompt:** "stop testing for invalid paths, we will assume the socket path is always valid"
   - **Context:** argument-validation tests were blocking progress on the core behaviour.
   - **Led to:** invalid paths and ports were made out of scope. See **D2**, and the "dropped cases" in section 6.
6. **Prompt:** "I don't understand why this rust code is causing a deadlock on a single thread."
   - **Context:** the sequential read-request-then-read-response loop hung.
   - **Led to:** the insight that `read` returns 0 only at EOF, and that a stream has no message boundaries, so the agent cannot wait for "the whole request". Each direction needs its own thread. See **D7** and D9.
7. **Prompt:** "I tired of trying, what is the most efficent and standard way to get the bytes from br to new_agent_writer"
   - **Context:** frustration with hand-written copy loops.
   - **Led to:** `std::io::copy`, which in turn exposed the **`splice()` problem**: Lean never acts on bytes delivered via `splice`, verified with gdb and a direct comparison. See **D8**.
8. **Prompt:** "if we did chose B, how would we hand connections to the reader thread ?"
   - **Context:** choosing a single long-lived reader of Lean's stdout (option B) over "nobody reads while disconnected" (option A).
   - **Led to:** the shared slot (`Mutex`) vs channel (`mpsc`) comparison. See **D11**.
9. **Prompt:** "is it better to clone the connection again here so the lock is not hold during write_all ?"
   - **Context:** the reader thread held the lock while writing.
   - **Led to:** `Arc<Mutex<Option<Arc<Stream>>>>`. The lock guards only *which* connection is current, and reads and writes run without it. See **D11**.
10. **Prompt:** "since we review a few approaches my objective now is to get a decent working solution (does not need to be perfect)"
    - **Context:** several reconnect designs had been explored.
    - **Led to:** the relaxed step 3 spec (no pending buffer), which needs the assumption in entries 11–13.

### Phase 2: the "Lean is idle" assumption (section 5)

11. **Prompt:** "We need to explore the assumption "Lean's output is only guaranteed while a client is connected" more because it might hold; what are some cases when this may not be true"
    - **Context:** deciding whether the agent could do without a pending buffer.
    - **Led to:** the list of cases that would break the assumption: long silent elaboration, slow requests, server-initiated messages, bytes in flight, and output before the first client. See "Cases that would break A1".
12. **Prompt:** "it seems like the orchestrators ability to stop the machine and pause the lean process is the root of concern; if the orchestrator snapshots the vm during a long elaboration, why is this an issue ? doesnt the orchestrator start the restore the vm where it left off and the client recieves the result ?"
    - **Context:** questioning why a pause would be harmful.
    - **Led to:** separating **computation** (safe across a snapshot) from **delivery** (the vsock reset gap, and wake-up only on client input). See "Why the pause itself is not the problem".
13. **Prompt:** "so under the assumption that the orchestrator only snapshots the VM when lean is idle, this means that we dont need a pending buffer right ?"
    - **Led to:** assumption **A1** and the slot-before-forwarding rule **D12**.
14. **Prompt:** "it is absolutly vital that we persist the decisions, assumptions, and rationals of them as mark down"
    - **Led to:** this document.
15. **Prompt:** "be sure to provide a comprehensive definition of what we decide "Lean is idle" means"
    - **Led to:** the formal definition **I1–I5** and its approximation by the orchestrator, **C1–C3**.

### Phase 3: Lean inside the VM (section 4b)

16. **Prompt:** "is simple to get a snapshot of the lean-agent unitialized state ?"
    - **Context:** vsock worked on the host. The next goal was a base snapshot.
    - **Led to:** the snapshot API was found to be simple (pause, create, load). The real prerequisite was getting Lean into the guest.
17. **Prompt:** "why dont we just get the binary from here https://github.com/leanprover/lean4/releases/tag/v4.36.0"
    - **Led to:** a pinned, checksum-verified release tarball instead of copying the toolchain elan had installed on the host. See **D16**.
18. **Prompt:** "since the lean-agent starts lean via "lean --server" does this make the setup more difficult since lean has to be on the path ?"
    - **Led to:** setting `PATH` in the systemd unit, with no code change. See **D17**.
19. **Prompt:** "seperatly read only disk image, just like how the agent binary will get in to the VM"
    - Follow-ups: "lean-4.36.0.ext4 should be in shard with app.ext4 update the script to make this change" and "/srv/jailer/images should be /srv/jailer/shared".
    - **Led to:** shared read-only images in `/srv/jailer/shared/`, hard-linked into each chroot. See **D18**.
20. **Prompt:** "I didn't set mem_size_mib"
    - **Context:** Lean crashed with `failed to create thread` in the VM.
    - **Led to:** the discovery that Firecracker's default is 128 MiB, so the VM needs an explicit `machine-config`. See **D19**.

### Phase 4: idle detection (sections 7–9)

21. **Prompt:** "yes we need to Measure Lean's memory by doing some experiments and recording the results to the md file"
    - **Led to:** section 7, memory per session stage.
22. **Prompt:** "this experiment feel pointless; arent we supposed to be determine a way to deterministically tell if a lean process on a vm is idel so we can snap shot it ?"
    - **Context:** the memory runs felt off-target.
    - **Led to:** refocusing on idle detection. The memory numbers were later reused for snapshot sizing. See section 8, E1–E3.
23. **Prompt:** "why does the idel rebooter need to be in the guest ?"
    - **Context:** the proposed idle reporter lived in the guest.
    - **Led to:** the **trust argument**: the guest runs untrusted code and could lie about being idle. That motivated host-side signals. See section 9.
24. **Prompt:** "yes lets to expierments purely using the Firecracker API so we can see expore all the host side signals"
    - Follow-up: "did you use context7 and tavily to fully explore the Firecracker API for signals ?"
    - **Led to:** E4 and the full inventory of host-side signals. Finding: the API alone cannot see silent computation, but the vCPU threads' CPU time in `/proc` can. See section 9.
25. **Prompt:** "from the host side and guest side signals which do you think are more accurate ?"
    - Follow-ups: "how much more complex will the lean-agent get if we give it the ability to determine if its idle or not and report its status ?" and "yes it seems like from the maintainability and complexity perspective the host side wins because of the already established and well mainted API"
    - **Led to:** **D20**, idle detection on the host, with the correction that the key signal comes from `/proc`, not from the Firecracker API.
26. **Prompt:** "lets compare the best host signals to the best guest signals to determine how we could deterministically decide if the lean process is idle from each side"
    - **Led to:** E5. Its host side was invalidated by the logger's own CPU use, which taught that anything observing the guest from inside it is visible to host CPU signals. It also found the start-of-job blind spot of CPU windows, which connection silence closes.

### Phase 5: reframing around cost and users (section 10)

27. **Prompt:** "using wait time as a metric 'H3 = 0 bytes read from block_lean in the last 5 s' is not trivial because the main objective is minimize the amount of wasted compute i.e. a idle VM without hurting user experience i.e. VM restore wait time delaying a users lean result; ideally the VM would only be on when it needed to work"
    - **Context:** the idle rule had grown complicated.
    - **Led to:** the reframing that an idle VM wastes **memory, not CPU**, so **restore latency** is what decides how fast to evict. See E6.
28. **Prompt:** "why do we have to wait 30s to stop the VM ?"
    - **Led to:** an explanation of Lean's roughly 17 s refresh tail and the torn-frame risk.
29. **Prompt:** "is snapshoting even worth the disk load ?"
    - **Led to:** SSD-wear arithmetic and the recommendation to **evict under memory pressure** rather than on an idle timer.
30. **Prompt:** "lets base our design around 50 concurrent users"
    - **Led to:** the capacity sizing: about 55–100 GiB of RAM for VMs with block devices.
31. **Prompt:** "how about we make the VMs smaller, if we reduce the amount written to disk we it makes the snapshot less taxing on the ssd"
    - **Led to:** the VM-size-floor runs in E7.
32. **Prompt:** "just reducing mem_size_mib is straight forward, but we could also cut size by keeping read only libraries in ram and allowing the vms to share the memory"
    - Follow-up: "you should use talivy and context7 to research if this is possible"
    - **Led to:** the virtio-pmem + DAX research, including the source-level confirmation that pmem content is **not** in the snapshot memory file. See "Research: sharing read-only libraries…".

### Phase 6: the baseline and the shared library (E7, E9)

33. **Prompt:** "make a bashscript for E7 and I'll run it"
    - **Led to:** `experiments/run-e7.sh`, with the experiment files moved into the repository.
34. **Prompt:** "the 1024 VM is booted, check the journal"
    - **Context:** the 1024 and 768 MiB runs never started.
    - **Led to:** the 1 GiB address-space reservation refused by heuristic overcommit. See **D21**.
35. **Prompt:** "what is the purpose of E7 again ?"
    - Follow-up: "nice I didn't think of it as a "base line" thats a good purpose, make sure the documentation is explicit about the different specs we used as a baseline"
    - **Led to:** E7 reframed as **the baseline**, with a full specification table that later experiments change one item at a time.
36. **Prompt:** "so how exactly does pmem and DAX work together to allow the host to load files into ram that the VMS can use ?"
    - Follow-up: "what is a KVM page fault and how significiant is it ?"
    - **Led to:** the step-by-step mechanism (host `mmap` → KVM memory slot → `nd_pmem` → DAX mapping), and the cost of first-touch faults.
37. **Prompt:** "so with virtio-pmem + DAX the VM break down the actual memory the VM must be persisted when snapshoted to be restored correctly"
    - **Led to:** the design note on snapshot contents, and **D22**: library images are immutable, versioned, and checksummed in snapshot metadata.
38. **Prompt:** "would skipping systemd and making my own init be a validation solution to the /opt/lean issue ?"
    - Follow-up: "yeah lets go with "E9 fix the mount with the small lean-mount.service" because its a good idea to keep these seperate so we can compare the performance gains before and after"
    - **Led to:** **D23** (`lean-mount.service`), and a minimal init planned as its own experiment against the same baseline.
39. **Prompts:** "keep in mind that I manually need to go through a and turn all of our notes and experimental findings into easy to understand documentation for my portfolio …", "ensure to provide context as much as possible and link sources so I can dive deeper …", and "also try to tie in the prompts I sent that lead to the insights and decisions so I can relive the state of mind I was in"
    - **Led to:** the E9b write-up style (definitions, sources, takeaways) and this section.
40. **Prompt:** "so what did E9 show us ?"
    - **Led to:** the E9 summary:
      - small VMs became fast;
      - a heavy session's own working set is about 0.7 GiB;
      - snapshots shrank;
      - the library is stored once on the host, cutting the estimate for 50 users from about 100 GiB to about 38 GiB;
      - the side-channel decision is still open.
41. **Prompt:** "First lets discuss the what we can do with the host cache to improve performance; explain how the guest VMs intereact with the host cache and what causes them to be slow"
    - **Led to:** the four places where VMs touch the host page cache (pmem library, block library, snapshot restore, snapshot creation), and the five causes of slowness:
      1. a cold cache;
      2. copies into guest RAM;
      3. first-touch KVM faults;
      4. eviction under pressure;
      5. copy-on-write after a restore.
42. **Prompts:** "for "Keep the right files cached" are suggesting that as a initialization step we load the entire lean library into RAM ?" and "yes design E10 so it tests Pin (lock) in isolation"
    - **Led to:** the distinction between **warming** (can still be evicted) and **pinning** (locked), and the E10 design. It isolates pinning by comparing warmed and pinned states under identical scripted memory pressure. See "Planned: E10".
43. **Prompts:** "yes build E10 so I can run it", then the quick run's report (`experiments/results/e10-20261126-002433/report.md`)
    - **Led to:** E10 results. Pinning kept the whole image cached under the same pressure that evicted the warmed image (3438 vs 194 MiB), and saved about 0.67 s (31%) on the next `import Lean`, at no cost without pressure. See "E10 results".
44. **Prompt:** "I would like to run an experiment where we record the performance benefits of restoring the VM vs cold booting, or have we already done this ?"
    - **Led to:** an inventory of what had and had not been measured.
      - Measured: warm-session restores (E6, E7, E9a) and one hand-timed guest boot (1.42 s).
      - **Never measured:** the end-to-end time from "a session is needed" to the first result, for a cold boot vs a base-snapshot restore. The arch 0.2.0 base snapshot (Lean started but not initialized) has never been taken or restored.
    - Proposed as **E11**; not yet designed in detail.
45. **Prompts:** "results are in for E10 …", then "I'm done with E10 is showed the results we wanted persist it"
    - **Led to:** the full-run results and the conclusion: pinning keeps the library cached under pressure, about 0.63 s (29%) faster, with no cost without pressure.
    - Also the finding that two C3 trials were invalid because the pressure tool's data was compressible and zram absorbed it. See "E10 results: full run".
46. **Prompts:** "yes design E11 around cold vs restor only and the snapshot for restore should be an unitialized idle lean process i.e. the lean-agent shortly after systemd starts the binary"
    - **Led to:** the E11 design.
      - Two paths only: cold boot, and restore from a **base snapshot** taken just after systemd starts the agent, with Lean idle and uninitialized.
      - Six host-timed phases, with "time to first result" as the headline number.
      - The Lean image pinned (E10) so the library is not a variable.
    - See "E11 design".
47. **Prompts:** "yes build E11 so I can run it", then the report (`experiments/results/e11-20261126-004247/report.md`)
    - **Led to:** E11 results. A restore from the uninitialized, idle base snapshot cut time to first result from 3.49 s to 1.84 s (1.65 s, about 1.9× faster). Time to ready fell from 1.7 s to 19 ms, and steady-state speed was identical.
    - It also showed that `import Lean` is now 98% of a restored session's wait. See "E11 results".
48. **Prompts:** "is 1024 MiB enought under heavy usage ?", then "we are making the assumption that 1 VM maps to 1 lean file seassion"
    - **Context:** the sizing data covered only one `import Lean` document per VM, and Lean starts one worker per open file, so several heavy files in one VM were an open risk for 1024 MiB.
    - **Led to:** assumption **A2** (one VM per Lean file session). Under A2, 1024 MiB is enough for an `import Lean` session, with about 300 MiB of headroom, and the multi-file sizing test is no longer needed. A2 is not enforced by the agent (D1), so it is a client and orchestrator contract. See "A2" in section 5.
49. **Prompts:** "why does the Lean worker crash I thought the VM would just thrash ?", then "lets stick with failure for now"
    - **Context:** the expectation was that a guest short on memory would slow down. But the guest has no swap, and with pmem + DAX almost none of its memory can be evicted, so it would quickly reach the OOM killer instead.
    - **Led to:** **D24**. No swap in the guest, so running out of memory fails fast (the Lean worker is killed), and thrashing can only happen on the host. Guest swap was rejected for now, partly because it would likely rule out the `mincore` Diff snapshot. See "D24" in section 5.
50. **Prompts:** "what is left to test ?", then "yes design E8"
    - **Context:** every snapshot so far had evicted one VM on a quiet host, so E8 (concurrent eviction) was the only remaining test that could change the capacity estimate.
    - **Led to:** the E8 design, updated from the original plan to the current baseline (pmem + DAX, 1024 MiB, idle check). N = 1, 2, 4 and 8 VMs, Full vs `mincore` Diff, a barrier so all snapshots start together, and validation restores.
      - Four predictions were written down before running. The main one is that eviction temporarily *costs* host memory, because snapshots pass through the page cache, and that Linux's dirty-page throttling (about 2.4 GiB on this host) makes snapshot time jump once the combined snapshots exceed it.
    - See "E8 design".
51. **Prompts:** "yes build E8 so I can run it", then (while it ran) "ok while the full experiment runs; break down how long it takes for the host to determine if the lean process is idle and is safe the snapshot"
    - **Led to:** E8's scripts (`experiments/run-e8.sh`, `experiments/e8.py`), and the breakdown of the ~47 s from last result to "safe to snapshot": 30 s of H2 silence after Lean's ~17 s refresh tail, with H1 adding nothing in the normal case. See D25.
52. **Prompts:** "if we detected the signals guest side would we be able to detect idle state faster ?", "what do you mena by "LSP-aware tracking to the orchestrator's relay"", "so it basically keeps a count of message its recieved and messages its sent back and when it reaches 0 it can safely snapshot"
    - **Led to:** the insight that location doesn't matter much; **LSP awareness** does. That means tracking open request ids in both directions (not raw message counts, because notifications get no reply), plus Lean's progress messages for finished files, CPU and a short quiet gap. Also that it only helps if snapshotting during the refresh tail is safe (untested). See D25.
53. **Prompts:** "I think its a better design decision to keep the idle detection on the lean-agent so the orchestrator only needs to know how to manage firecracker VMs and not worry about LSP; could we make the detection secure on the lean-agent or is it still vulunerable", then "so the delimia is balancing security / attack surface with seperation of concerns"
    - **Led to:** the threat analysis. The agent's signal can't be made trustworthy, because user code controls Lean's output, but it can be made safe as an **advisory** signal backed by host limits.
      - The trade-off became separation of concerns and capability (a cooperative snapshot that closes A1's loss window) vs agent complexity and guest-coupled policy updates.
      - Also the idea to have the agent report facts and let the host keep the policy. See D25.
54. **Prompts:** "but you are ignoring the cost of constantly starting and stopping a VM, what is the cost here", then "yeah when we consider the cost of large amounts of memory to disk we the 47s eviction approach doesnt seem bad"
    - **Context:** the discussion had treated faster detection as purely good. The cost of each eviction-and-restore cycle had been left out.
    - **Led to:** **D25**.
      - D20 is kept, and 47 s detection is acceptable. "Safe to evict" (detection) is separated from "worth evicting" (policy).
      - Section 10's "evict as soon as the idle rule passes" is revised.
      - E8's SSD-bytes measurement becomes the key input to the eviction trigger, which is still undecided.
55. **Prompts:** "whats next", then the E8 report (`experiments/results/e8-20261126-011810/report.md`)
    - **Led to:** E8 results.
      - Evicting 8 VMs at once took 2.9 s to write and 4.3 s to reach disk.
      - btrfs compression shrinks a 1 GiB Full snapshot to about 133 MiB, so D25's wear estimate was about 7× too pessimistic.
      - There was no memory dip: memory returns about 740 MiB per VM as soon as Firecracker exits.
      - The `mincore` Diff was sometimes stored uncompressed (about 5× bigger), so Full is preferred.
    - See "E8 results".
56. **Prompts:** "so the actual size writen to the SSD is 145 MB not 1GB ?", "this insight definitly reduces the expected cost of faster eviction", then "yes record the observation and your 3 costs the persisted"
    - **Context:** E8 had just shown that a 1 GiB snapshot reaches the SSD as about 145 MiB (about 133 MiB stored, plus metadata).
      - The three sizes were distinguished: apparent 1024 MiB, stored after compression about 133 MiB, and written to the SSD about 145–171 MiB.
      - That number leaves out the drive's internal write amplification, longer sessions that may compress less, and filesystems without compression.
    - **Observation:** the 7× smaller writes reduce the expected cost of evicting faster.
    - **Led to:** D25 re-weighed.
      - Wear is no longer the main cost, and the 47 s rule is defensible as the eviction trigger itself.
      - Three costs remain: restore latency on return, unmeasured host CPU for compression, and memory that is only briefly freed if the user returns soon.
      - The trigger choice stays open as a value judgment. See D25, "Re-weighed after E8".

## Exercise 1 facts that these decisions rely on

- Firecracker's host-initiated vsock connections need `CONNECT <port>\n` as the first line. An invalid first line gets the connection reset, and Firecracker logs `InvalidPortRequest`. Plain curl therefore cannot be a vsock client (**verified**).
- `uds_path` is resolved inside the jailer chroot, and must not collide with the API socket (**verified**).
- vsock connections are reset when a snapshot is restored (Firecracker `docs/snapshotting/snapshot-support.md`). This still needs checking against v1.18.0.

# Orchestrator M1: one VM, one pipe

Version 0.2.0, written 2026-11-30. This is milestone 1 of [RFC 0001](rfcs/0001.md), "Build order": a websocket client gets its own VM, restored from the base snapshot, and LSP messages flow both ways. There is no idle detection and no eviction yet (those are M2 and M3).

M1 is built in three parts, each with its own tests:

| Part | What you write | Tests |
|---|---|---|
| **M1a** | `scripts/build-base-snapshot.py`, the build step that produces the base snapshot | part `a` |
| **M1b** | the orchestrator up to a working session: startup, restoring a VM for each websocket, relaying messages | part `b` |
| **M1c** | the orchestrator's teardown: ending sessions, cleaning up, shutting down | part `c` |

You write every part. The tests were written before you started and are run against your script or binary from the command line. Only failing cases are reported, each with its input, the expected result and the actual result. Part `b` needs a base snapshot from part `a`, and part `c` runs the same binary as part `b`.

Version 0.1.0 had the build script ready made as a prerequisite. It is now part M1a, written by hand (trail entry 83).

## Official resources this milestone draws on

| Topic | Resource | Sections | Part |
|---|---|---|---|
| Firecracker API | Firecracker v1.18.0 swagger: https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/src/firecracker/swagger/firecracker.yaml | `PUT /machine-config`, `/boot-source`, `/drives/{drive_id}`, `/pmem/{id}`, `/vsock`, `/balloon`, `/actions`, `PATCH /vm`, `PUT /snapshot/create`, `PUT /snapshot/load`, `Error` | a, b |
| Booting a VM through the API | Firecracker v1.18.0, `docs/getting-started.md`: https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/getting-started.md | "Running Firecracker" (configure, then `InstanceStart`) | a |
| Snapshots | Firecracker v1.18.0, `docs/snapshotting/snapshot-support.md`: https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/snapshotting/snapshot-support.md | "Creating snapshots" (pause first, Full snapshot), "Loading snapshots" (fresh process, same resource paths) | a, b |
| Jailer | Firecracker v1.18.0, `docs/jailer.md`: https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/jailer.md | arguments, chroot layout, `--` passthrough | a, b |
| vsock from the host | Firecracker v1.18.0, `docs/vsock.md`: https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/vsock.md | host-initiated connections, `CONNECT <port>\n` and `OK <port>\n` | a, b |
| Thread CPU time | `proc(5)`: https://man7.org/linux/man-pages/man5/proc_pid_stat.5.html | `/proc/<pid>/task/<tid>/stat` fields 14 (`utime`) and 15 (`stime`), and why to split after the last `)` | a |
| HTTP over a Unix socket in Python | Python `socket` docs: https://docs.python.org/3/library/socket.html | `AF_UNIX`, `sendall`, `recv` (`http.client` has no Unix socket support) | a |
| Websocket protocol | RFC 6455, The WebSocket Protocol: https://www.rfc-editor.org/rfc/rfc6455 | §1.3 and §4 (opening handshake), §5.2 (framing), §5.6 (text vs binary), §5.5.1 and §7.4.1 (close frames, codes 1003 and 1011) | b, c |
| LSP framing | LSP 3.17, Base Protocol: https://microsoft.github.io/language-server-protocol/specifications/lsp/3.17/specification/#baseProtocol | header part (`Content-Length` counts **bytes**), content part (UTF-8) | b |
| Async runtime | Tokio tutorial: https://tokio.rs/tokio/tutorial | Spawning, Shared state, I/O, Framing, Select, Graceful shutdown (https://tokio.rs/tokio/topics/shutdown) | b, c |
| Websocket in Rust | `tokio-tungstenite` docs: https://docs.rs/tokio-tungstenite | `accept_async`, `WebSocketStream`, `Message` | b, c |
| Our decisions | D24, D25, D27, D28 (H1), D30 (framing), D31 (tokio), D32 (Firecracker client) in [the decisions doc](lean-agent-decisions:0.1.0.md); arch 0.2.0 constraints 4 and 5; E11 (how the experiments built and restored a snapshot) | | all |

## M1a: the base snapshot build script

```
sudo python3 -I scripts/build-base-snapshot.py
```

No arguments. It boots one VM, waits until Lean is up and the VM is idle, snapshots it, and publishes the snapshot for the orchestrator.

### Inputs

| File                                                  | What it is                                                      |
| ----------------------------------------------------- | --------------------------------------------------------------- |
| `/usr/local/bin/jailer`, `/usr/local/bin/firecracker` | Firecracker v1.18.0                                             |
| `/srv/jailer/shared/vmlinux`                           | the guest kernel                                                |
| `/srv/jailer/shared/rootfs.ext4`                       | the guest root filesystem, with `lean-agent` started by systemd (copy it, never link it) |
|  `/srv/jailer/shared/lean.ext4` (hard link to the pinned version)| the Lean toolchain image                                        |
| `/srv/jailer/shared/app.ext4`                         | the image holding `lean-agent`                                  |

### What it must do

1. **Refuse to run without root:** exit with a nonzero code and change nothing.
2. **Clear a leftover build jail:** a crashed earlier build can leave `/srv/jailer/firecracker/base/` behind. The build must still succeed.
3. **Prepare the jail** `base` with uid and gid `19999`. Its chroot `/srv/jailer/firecracker/base/root/` holds a copy of the kernel as `vmlinux`, a copy of the root filesystem as `rootfs.ext4` (the VM writes to it), hard links `lean.ext4` and `app.ext4` to the shared images, and an empty directory `run/`. The files the VM writes to, and `run/`, belong to uid `19999`.
4. **Start the jailer** exactly as the orchestrator will: `/usr/local/bin/jailer --id base --exec-file /usr/local/bin/firecracker --uid 19999 --gid 19999 --cgroup-version 2 -- --enable-pci`.
5. **Configure and boot the VM** through the API socket `run/firecracker.socket`, with exactly this configuration, then send `InstanceStart`:

   | Resource | Configuration |
   |---|---|
   | machine | 2 vCPUs, 1024 MiB, no dirty page tracking (A2, D24) |
   | kernel | `/vmlinux`, boot args `console=ttyS0 reboot=k panic=1` |
   | drive `rootfs` | `/rootfs.ext4`, root device, read and write |
   | drive `app` | `/app.ext4`, not root, read only |
   | pmem `lean` | `/lean.ext4`, not root, read only (D24, E9) |
   | vsock | guest CID 3, Unix socket `/run/app.socket` |
   | balloon | 0 MiB, deflate on OOM, statistics every 1 s (only for memory statistics, D24) |
   | network | none (D27) |

   Metrics and a log file are allowed but not required.
6. **Wait for lean-agent:** connect to the chroot's `run/app.socket`, send `CONNECT 5000\n`, and retry until a line starting with `OK ` comes back (give up after 120 s).
7. **Wait until the VM is idle:** the summed `utime` and `stime` of Firecracker's `fc_vcpu` threads grow by at most 50 ticks over a 5 s window (H1, D28). Give up after 120 s.
8. **Snapshot:** pause the VM, then take a **Full** snapshot to `/snap.state` and `/snap.mem` inside the chroot.
9. **Stop Firecracker.**
10. **Publish** to `/srv/jailer/shared/base/` (next to the other read-only files every VM hard links, so on the same filesystem as the jails), replacing what was there, exactly five files, owned by root, mode `0444`:

    | File | What it is |
    |---|---|
    | `snap.state` | the microVM state |
    | `snap.mem` | the guest memory (1024 MiB) |
    | `rootfs.ext4` | the build VM's root filesystem, as it was at snapshot time |
    | `lean.ext4` | a hard link to the Lean image the snapshot captured |
    | `app.ext4` | a hard link to the `lean-agent` image the snapshot captured |

    The root filesystem is part of the snapshot: the restored guest's memory expects the disk exactly as it was when the VM was paused, so it is never the clean `/srv/jailer/shared/rootfs.ext4`. The two images are hard links for the same reason: the snapshot only works with the images it captured, so `base/` holds everything a restore needs, and repointing `shared/lean.ext4` for a Lean bump can't pair an old snapshot with a new image (D35).
11. **Delete the build jail** `/srv/jailer/firecracker/base/` and exit with code 0.

If any step fails, exit with a nonzero code and leave no build VM running. An earlier base snapshot is replaced only once the new one is complete.

Rebuild the snapshot whenever the kernel, root filesystem, agent, Lean or Firecracker change.

## The paths every restore must reproduce

The snapshot remembers its resources by their paths inside the chroot, so a restore must provide the **same paths** (Firecracker: "Loading snapshots"; arch 0.2.0 constraint 4): `/rootfs.ext4`, `/app.ext4`, `/lean.ext4`, and the vsock socket `/run/app.socket`. The build started Firecracker with `--enable-pci`, so every restore must too. This is the contract between M1a and M1b.

## M1b: restore and relay

```
sudo orchestrator <port> <base-dir>
```

For example `sudo target/debug/orchestrator 8080 /srv/jailer/shared/base`. `<base-dir>` holds everything a restore needs (D35). Arguments are assumed valid (as D2 did for the agent).

### Startup

1. Listen for websocket connections on **`127.0.0.1:<port>`** only (no authentication exists yet, so never on other interfaces).
2. Once it accepts connections, print exactly one line to stdout: `listening on 127.0.0.1:<port>`. The tests wait for this line.

Any request path is accepted (the tests use `/`).

### For every websocket connection (one session)

1. **Pick a jail id and uid** that no live session uses: jail id `<n>` (the number itself), uid and gid `20000 + n`, where `n` starts at 1, so the first session of a fresh orchestrator is jail `1`. (Experiments use `vm<n>` and uid `10000 + n`, and the build uses `base` and `19999`, so neither the ids nor the uids collide.)
2. **Prepare the chroot** `/srv/jailer/firecracker/<n>/root/`:
   - hard links: `snap.state`, `snap.mem`, `lean.ext4` and `app.ext4`, all from `<base-dir>`;
   - a copy of `<base-dir>/rootfs.ext4` as `rootfs.ext4` (`cp --reflink=auto`, because the VM writes to it). The base file is mode `0444`, and a copy keeps that mode, so make the copy writable for its owner;
   - `rootfs.ext4` owned by the session's uid and gid.
   - Not `run/`: the jailer creates `/run` inside the chroot itself, mode `0700`, owned by the jail's uid and gid (Firecracker v1.18.0 `src/jailer/src/env.rs`, `FOLDER_HIERARCHY`), because Firecracker's default API socket is `/run/firecracker.socket`.
3. **Start the jailer:** `/usr/local/bin/jailer --id <n> --exec-file /usr/local/bin/firecracker --uid <uid> --gid <uid> --cgroup-version 2 -- --enable-pci`, then wait until `run/firecracker.socket` exists in the chroot.
4. **Restore:** `PUT /snapshot/load` with `snapshot_path` `/snap.state`, `mem_backend` `{"backend_type": "File", "backend_path": "/snap.mem"}` and `resume_vm` `true`. Success is status `204`; anything else is an error carrying Firecracker's `fault_message` (D32).
5. **Connect to the agent:** connect to the chroot's `run/app.socket`, send `CONNECT 5000\n`, and expect a line starting with `OK `. Retry briefly if the socket isn't ready.
6. **Relay** until the session ends (M1c).

### Relaying (D30)

- **Client → Lean:** every websocket **text** message is one LSP message body (JSON, without a header). Write `Content-Length: <length of the body in bytes>\r\n\r\n` followed by the body to vsock. The length counts UTF-8 bytes, not characters.
- **Lean → client:** read Lean's header up to `\r\n\r\n`, take `Content-Length` and ignore any other header, read exactly that many bytes, and send them as **one** text message. A message can be much larger than one read from vsock, and a read can hold the end of one message and the start of the next.
- The orchestrator never parses or changes the JSON.

### One example

What the test client sees, one websocket message per line (`→` sent by the client, `←` received):

```
→ {"jsonrpc":"2.0","id":1,"method":"initialize","params":{"processId":null,"rootUri":null,"capabilities":{}}}
← {"jsonrpc":"2.0","id":1,"result":{"capabilities":{...},"serverInfo":{"name":"Lean 4 Server","version":"0.3.0"}}}
→ {"jsonrpc":"2.0","method":"initialized","params":{}}
```

Each line is exactly one text message, with no `Content-Length` in it.

The part `b` tests stop the orchestrator with `SIGKILL` and clean up its jails themselves, so M1b needs no teardown yet.

## M1c: teardown

### When a session ends

| Event | What the orchestrator does |
|---|---|
| the client sends a close frame, or the TCP connection drops | stop that session's Firecracker and delete `/srv/jailer/firecracker/<n>/` entirely, within 5 s |
| the client sends a **binary** message | send a close frame with code **1003** (RFC 6455 §7.4.1, "cannot accept" this type of data), then clean up as above |
| restoring or connecting to the agent fails, Lean sends a header without `Content-Length`, or the vsock connection ends (for example because Firecracker died) | send a close frame with code **1011** (unexpected condition), then clean up as above |

One session must never affect another session or the orchestrator: after any of these, the orchestrator keeps accepting new connections, and each new connection gets a **fresh** VM from the base snapshot (no state from earlier sessions).

### Shutdown

On `SIGTERM` (and `SIGINT`), stop every live session's Firecracker, delete their jails, and exit with code **0** within 10 s.

## Not in M1

Idle detection and eviction (M2, M3); the message size limit and the restore timeout (still to be chosen); several sessions **at the same time** (M4: the tests open one session at a time); cleaning up jails left behind by an earlier crash of the orchestrator (M4); authentication.

Per-VM cgroups are not in M1 either. The jailer creates none, because it gets `--cgroup-version 2` and no `--cgroup` (Firecracker `docs/jailer.md`, "Jailer Usage"). Adding `--cgroup` limits later, such as a memory cap per VM, makes the jailer create `/sys/fs/cgroup/<parent-cgroup>/<id>`, and cleanup must then remove that directory before the id is freed.

## What the tests check

The cases themselves stay hidden until M1 passes. This is what they cover, and where each requirement comes from.

| Part | Behaviour | Source |
|---|---|---|
| a | refuses to run without root, and changes nothing | this spec |
| a | succeeds with a leftover build jail, and a second build replaces the first | this spec |
| a | exactly the five published files (the two images as hard links to the shared ones), root owned, `0444`, with the right sizes; no build jail or build VM left | this spec |
| a | the published snapshot restores into a fresh jail with the orchestrator's layout, with 2 vCPUs, an agent that answers at once, an idle VM (H1), and a working Lean | Firecracker "Loading snapshots"; D28; E11 |
| b | the ready line, listening on `127.0.0.1` only, and a valid opening handshake (`101`) | this spec; RFC 6455 §4 |
| b | the first session's jail: id, hard links, the root filesystem copy, owners, and the uid Firecracker runs as | this spec; Firecracker `jailer.md` |
| b | a full session: `initialize`, `didOpen` and diagnostics with the correct `#eval` results, hover, two requests in one TCP write | LSP 3.17 lifecycle; D30 |
| b | text with multi-byte UTF-8 characters reaches Lean intact and comes back intact | LSP 3.17 base protocol (`Content-Length` in bytes) |
| b | a message from Lean far larger than 64 KiB arrives whole | D30; LSP 3.17 base protocol |
| b | every message from the orchestrator is one text message holding exactly one JSON object | D30; RFC 6455 §5.6 |
| c | cleanup within 5 s after a close frame, a dropped TCP connection, a binary message (code 1003) and a dead VM (code 1011) | this spec; RFC 6455 §7.4.1 |
| c | a later session is a fresh VM, and the orchestrator keeps serving after all of the above | RFC 0001 (one websocket, one session); arch 0.2.0 |
| c | `SIGTERM` with a live session: exit code 0 within 10 s, nothing left behind | this spec; Tokio "Graceful shutdown" |

"Nothing left behind" means no directory in `/srv/jailer/firecracker/` whose name is a number, and no running `firecracker` process whose `--id` is a number.

## How to run the tests

The tests need root, like every VM script here. For M1a, write the script and ask for part `a`. For M1b and M1c, build first and ask for part `b` or `c` against `target/debug/orchestrator`:

```
cargo build -p orchestrator
```

Part `a` takes a few minutes, because it builds the snapshot twice. Parts `b` and `c` take a minute or two, mostly Lean processing the test files.

## After M1 passes

- The test cases are added to this document (as in section 6 of the decisions doc), and the test script is committed.
- **Delayed retest:** a few days later, rebuild each part from a blank file without AI or notes and run the same tests again. Failures there are the next things to study.

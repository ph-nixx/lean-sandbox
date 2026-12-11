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

The cases were hidden until M1 passed (2026-12-11); they are listed in full under "Test cases" below. This is what they cover, and where each requirement comes from.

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

## Test cases

All three parts run as root against the real jailer and Firecracker (`/usr/local/bin`), with the base snapshot in `/srv/jailer/shared/base`. Only failing checks are printed, each with its input, expected and actual result, followed by `N cases run, M failing checks`. A case that later cases depend on stops the run when it fails (A1, A3, A4, B1 to B3, C0, and opening session 1 in C1).

**Shared definitions:**

- **"Nothing left behind":** no directory in `/srv/jailer/firecracker/` whose name is a number, and no `firecracker` process whose `--id` is a number.
- **The LSP messages:** `initialize` (id 1) with `{"processId": null, "rootUri": null, "capabilities": {}}`, then `initialized`. The test client answers every request from Lean (such as `workspace/semanticTokens/refresh`) with a `null` result, as an editor would.
- **The websocket client:** a minimal RFC 6455 client written for the tests. It masks every frame it sends, answers pings, and checks `Sec-WebSocket-Accept`.

### Part a: the base snapshot build script

| Case | Input | Expected |
|---|---|---|
| A1 build script exists | `scripts/build-base-snapshot.py` | the file exists |
| A2 refuses to run without root | the script run as the invoking user (`SUDO_UID`) | a nonzero exit code within 60 s; `base/` unchanged; no build VM started |
| A3 first build, with a jail left behind by a crashed build | a leftover `/srv/jailer/firecracker/base/root/leftover`, then the script as root | exit code 0 within 900 s; `base/` holds exactly the five files, each a regular file, `root:root`, mode `0444`; `snap.mem` is 1024 MiB; `rootfs.ext4` has the size of the shared rootfs; `snap.state` is not empty; `lean.ext4` and `app.ext4` are hard links to the shared images; no build jail and no `--id base` Firecracker left |
| A4 second build replaces the first | the script again | the same checks as A3, and the files are new (a different inode or modification time) |
| A5 the published snapshot restores into a fresh jail | the five files linked or copied into jail `m1a-check` (uid 29999) the way the orchestrator does it, the jailer with `--enable-pci`, then `PUT /snapshot/load` with `resume_vm: true` | status `204`; 2 `fc_vcpu` threads; `CONNECT 5000` answers `OK` within 3 s; at most 50 vCPU ticks over 5 s, starting 1 s after the restore (H1); `initialize` over vsock answers within 15 s; `#eval (2 + 12 : Nat)` gives a diagnostic containing `14` within 60 s |

### Part b: restore and relay

All cases share one orchestrator and one websocket session, in order.

| Case | Input | Expected |
|---|---|---|
| B1 startup | `orchestrator <free port> /srv/jailer/shared/base` | first stdout line `listening on 127.0.0.1:<port>` within 15 s; `ss -ltn` shows the port on `127.0.0.1` only |
| B2 opening handshake | `GET /` with `Upgrade: websocket` and a random `Sec-WebSocket-Key` | a `101` status line and the matching `Sec-WebSocket-Accept` (RFC 6455 §4.2.2) |
| B3 initialize | `initialize` | a response with id 1 and a `result` within 30 s |
| B4 the session's jail | the first session of a fresh orchestrator | exactly one jail, `/srv/jailer/firecracker/1`; `snap.state`, `snap.mem`, `lean.ext4` and `app.ext4` in its `root/` are hard links to the base files; `rootfs.ext4` is a copy, not a link; `rootfs.ext4` and `run/` are owned by `20001:20001`; one Firecracker with `--id 1`, running as uid 20001 |
| B5 didOpen with multi-byte UTF-8, `#eval` results | `didOpen file:///m1/utf8.lean` with `-- grüße, ∀ x ∈ ℕ ✓ 🦀`, `#eval (2 + 12 : Nat)` and `#eval "héllo ∀ 🦀"` | `publishDiagnostics` containing `14` and `"héllo ∀ 🦀"` within 60 s |
| B6 hover | hover (id 3) on `Nat`, line 1, character 16 | a response with id 3 and a non-null `result` within 30 s |
| B7 two requests in one TCP write | hovers with ids 4 and 5, both websocket frames in one `send` | a response with a `result` for each, within 30 s |
| B8 a message from Lean larger than 64 KiB | `didOpen file:///m1/big.lean` with 1500 lines of `#check Nat` | one `publishDiagnostics` with at least 1500 diagnostics within 120 s, larger than 65 536 bytes |
| B9 framing of every message received | every message the orchestrator sent during B1 to B8 | text messages only; each one exactly one JSON object with no `Content-Length` header; the orchestrator is still running |

### Part c: teardown

All cases share one orchestrator. Each numbered session is a new websocket, followed by `initialize` and `initialized`.

| Case | Input | Expected |
|---|---|---|
| C0 startup | as B1 | the ready line within 15 s |
| C1 close frame | session 1: `didOpen file:///m1/first.lean` with `#eval (2 + 12 : Nat)`, then a close frame with code 1000 | a diagnostic containing `14` within 60 s; nothing left behind within 5 s of the close |
| C2 a later session is a fresh VM | session 2: hover (id 3) on `file:///m1/first.lean`, which only session 1 opened | an error or a `null` result |
| C3 binary message | session 3: a binary message | a close frame with code **1003** within 5 s; nothing left behind within 5 s |
| C4 TCP connection dropped without a close frame | session 4: the client closes its TCP socket | nothing left behind within 5 s |
| C5 the VM dies | session 5: `SIGKILL` to its Firecracker, so the vsock connection ends | a close frame with code **1011** within 5 s; nothing left behind within 5 s |
| C6 still serving | session 6: `didOpen` with `#eval (2 + 12 : Nat)` | the orchestrator is still running; a diagnostic containing `14` within 60 s |
| C7 SIGTERM with a live session | `SIGTERM` to the orchestrator while session 6 is open | exit code 0 within 10 s; nothing left behind |

**Results:** part a 5 of 5, part b 9 of 9, part c 8 of 8 cases passing (2026-12-11).

## How to run the tests

The tests need root, like every VM script here. For M1a, write the script and ask for part `a`. For M1b and M1c, build first and ask for part `b` or `c` against `target/debug/orchestrator`:

```
cargo build -p orchestrator
```

Part `a` takes a few minutes, because it builds the snapshot twice. Parts `b` and `c` take a minute or two, mostly Lean processing the test files.

## After M1 passes

- The test cases are added to this document (as in section 6 of the decisions doc), with the test script in the appendix. Done 2026-12-11.
- **Delayed retest:** a few days later, rebuild each part from a blank file without AI or notes and run the same tests again. Failures there are the next things to study.

## Appendix: the test script

The complete script behind "Test cases", as it ran on 2026-12-11. To run it, save it as `m1_test.py` and use the commands in its header. `REPO` at the top is the path of the repository on the test machine.

```python
#!/usr/bin/env python3
# Hidden tests for orchestrator M1 (docs/orchestrator-m1:0.2.0.md). Run as root:
#
#   sudo python3 -I m1_test.py a                        M1a  the base snapshot build script
#   sudo python3 -I m1_test.py b target/debug/orchestrator   M1b  restore and relay
#   sudo python3 -I m1_test.py c target/debug/orchestrator   M1c  teardown
#
# Only failing checks are printed (case, input, expected, actual), then "N cases run, M failing checks".
import base64, hashlib, json, os, shutil, signal, socket, struct, subprocess, sys, tempfile, threading, time

REPO = "/home/ink/projects/lean-sandbox"
BASE = "/srv/jailer/shared/base"
JAILS = "/srv/jailer/firecracker"
SHARED = "/srv/jailer/shared"
LEAN_IMG, APP_IMG = f"{SHARED}/lean.ext4", f"{SHARED}/app.ext4"
SRC_ROOTFS = f"{SHARED}/rootfs.ext4"
JAILER, FC = "/usr/local/bin/jailer", "/usr/local/bin/firecracker"
BUILD_SCRIPT = f"{REPO}/scripts/build-base-snapshot.py"
BASE_FILES = {"snap.state", "snap.mem", "rootfs.ext4", "lean.ext4", "app.ext4"}

FAILS = []
CASES = [0]
CUR = [""]

def case(name):
    CASES[0] += 1; CUR[0] = name

def fail(inp, exp, act):
    FAILS.append(CUR[0])
    print(f"FAIL  {CUR[0]}\n  input:    {inp}\n  expected: {exp}\n  actual:   {act}\n", flush=True)

def check(cond, inp, exp, act):
    if not cond: fail(inp, exp, act() if callable(act) else act)
    return cond

def finish():
    print(f"{CASES[0]} cases run, {len(FAILS)} failing checks")
    sys.exit(1 if FAILS else 0)

# ---------------------------------------------------------------- processes and jails

ORCH = None  # selector for orchestrator jails: ids that are plain numbers (1, 2, ...)

def id_matches(sel, jid):
    return jid.isdigit() if sel is ORCH else jid.startswith(sel)

def fc_procs(prefix):
    """{jail id: pid} for every firecracker process whose --id matches the selector."""
    out = {}
    for pid in os.listdir("/proc"):
        if not pid.isdigit(): continue
        try: argv = open(f"/proc/{pid}/cmdline", "rb").read().split(b"\0")
        except OSError: continue
        if not argv or os.path.basename(argv[0]) != b"firecracker": continue
        for i, a in enumerate(argv):
            # the jailer execs firecracker with --id=<id>; accept "--id <id>" too
            if a.startswith(b"--id="): jid = a[5:].decode(errors="replace")
            elif a == b"--id" and i + 1 < len(argv): jid = argv[i + 1].decode(errors="replace")
            else: continue
            if id_matches(prefix, jid): out[jid] = int(pid)
    return out

def jail_dirs(prefix):
    try: return sorted(d for d in os.listdir(JAILS) if id_matches(prefix, d))
    except FileNotFoundError: return []

def leftovers(prefix):
    return jail_dirs(prefix), sorted(fc_procs(prefix))

def wait_clean(prefix, timeout):
    dl = time.time() + timeout
    while time.time() < dl:
        d, p = leftovers(prefix)
        if not d and not p: return True
        time.sleep(0.1)
    return False

def force_clean(prefix):
    for jid, pid in fc_procs(prefix).items():
        try: os.kill(pid, signal.SIGKILL)
        except ProcessLookupError: pass
    time.sleep(0.3)
    for d in jail_dirs(prefix): shutil.rmtree(f"{JAILS}/{d}", ignore_errors=True)

def proc_uid(pid):
    for line in open(f"/proc/{pid}/status"):
        if line.startswith("Uid:"): return int(line.split()[1])

def vcpu_threads(pid):
    n, t = 0, 0
    for tid in os.listdir(f"/proc/{pid}/task"):
        try:
            if open(f"/proc/{pid}/task/{tid}/comm").read().startswith("fc_vcpu"):
                f = open(f"/proc/{pid}/task/{tid}/stat").read().rsplit(")", 1)[1].split()
                n += 1; t += int(f[11]) + int(f[12])
        except FileNotFoundError: pass
    return n, t

# ---------------------------------------------------------------- LSP over a raw vsock socket (part a)

def frame(obj):
    b = json.dumps(obj, ensure_ascii=False).encode()
    return b"Content-Length: %d\r\n\r\n" % len(b) + b

INIT = {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"processId": None, "rootUri": None, "capabilities": {}}}
INITED = {"jsonrpc": "2.0", "method": "initialized", "params": {}}

def did_open(uri, text):
    return {"jsonrpc": "2.0", "method": "textDocument/didOpen",
            "params": {"textDocument": {"uri": uri, "languageId": "lean4", "version": 1, "text": text}}}

def hover(i, uri, line, ch):
    return {"jsonrpc": "2.0", "id": i, "method": "textDocument/hover",
            "params": {"textDocument": {"uri": uri}, "position": {"line": line, "character": ch}}}

def diag_text(m, uri):
    if m.get("method") != "textDocument/publishDiagnostics" or m["params"].get("uri") != uri: return None
    return "\n".join(d.get("message", "") for d in m["params"].get("diagnostics", []))

class VsockLsp:
    def __init__(self, sock): self.s = sock; self.buf = b""
    def send(self, obj): self.s.sendall(frame(obj))
    def until(self, pred, timeout):
        dl = time.time() + timeout
        while True:
            i = self.buf.find(b"\r\n\r\n")
            if i >= 0:
                n = None
                for line in self.buf[:i].decode(errors="replace").split("\r\n"):
                    if line.lower().startswith("content-length:"): n = int(line.split(":")[1])
                if n is None: return None, "header without Content-Length"
                if len(self.buf) >= i + 4 + n:
                    m = json.loads(self.buf[i + 4:i + 4 + n]); self.buf = self.buf[i + 4 + n:]
                    if "method" in m and "id" in m: self.send({"jsonrpc": "2.0", "id": m["id"], "result": None})
                    if pred(m): return m, None
                    continue
            left = dl - time.time()
            if left <= 0: return None, f"nothing matching within {timeout} s"
            self.s.settimeout(left)
            try: c = self.s.recv(65536)
            except socket.timeout: return None, f"nothing matching within {timeout} s"
            if not c: return None, "vsock connection closed"
            self.buf += c

def http_unix(path, method, url, body):
    s = socket.socket(socket.AF_UNIX); s.settimeout(60); s.connect(path)
    b = json.dumps(body).encode()
    s.sendall(f"{method} {url} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\n"
              f"Content-Length: {len(b)}\r\n\r\n".encode() + b)
    r = b""
    while True:
        c = s.recv(65536)
        if not c: break
        r += c
        if b"\r\n\r\n" in r:
            head, _, rest = r.partition(b"\r\n\r\n")
            cl = 0
            for line in head.split(b"\r\n")[1:]:
                if line.lower().startswith(b"content-length:"): cl = int(line.split(b":")[1])
            if len(rest) >= cl: break
    s.close()
    return r.split(b"\r\n")[0].decode(errors="replace"), r.partition(b"\r\n\r\n")[2].decode(errors="replace")

# ---------------------------------------------------------------- part a

def file_state(d):
    if not os.path.isdir(d): return None
    out = {}
    for f in sorted(os.listdir(d)):
        st = os.stat(f"{d}/{f}"); out[f] = (st.st_ino, st.st_mtime_ns, st.st_size)
    return out

def run_build():
    t = time.time()
    try:
        r = subprocess.run(["python3", "-I", BUILD_SCRIPT], cwd=REPO, capture_output=True, text=True, timeout=900)
        return r.returncode, (r.stdout + r.stderr), time.time() - t
    except subprocess.TimeoutExpired as e:
        return "timeout", str(e.stdout or "") + str(e.stderr or ""), time.time() - t

def tail(text, n=12):
    lines = text.strip().splitlines()
    return "\n            ".join(lines[-n:]) if lines else "(no output)"

def check_outputs(inp):
    names = set(os.listdir(BASE)) if os.path.isdir(BASE) else None
    if not check(names == BASE_FILES, inp, f"{BASE} holds exactly {sorted(BASE_FILES)}",
                 f"{sorted(names)}" if names is not None else "directory missing"):
        return
    for f in sorted(BASE_FILES):
        st = os.lstat(f"{BASE}/{f}")
        check(os.path.isfile(f"{BASE}/{f}") and not os.path.islink(f"{BASE}/{f}"), inp, f"{f} is a regular file", "not a regular file")
        check((st.st_uid, st.st_gid) == (0, 0), inp, f"{f} owned by root:root", f"owned by {st.st_uid}:{st.st_gid}")
        check(st.st_mode & 0o7777 == 0o444, inp, f"{f} mode 0444", f"mode {oct(st.st_mode & 0o7777)}")
    check(os.path.getsize(f"{BASE}/snap.mem") == 1024 * 1024 * 1024, inp, "snap.mem is 1024 MiB (guest memory)",
          f"{os.path.getsize(f'{BASE}/snap.mem')} bytes")
    check(os.path.getsize(f"{BASE}/rootfs.ext4") == os.path.getsize(SRC_ROOTFS), inp,
          f"rootfs.ext4 has the size of {SRC_ROOTFS}", f"{os.path.getsize(f'{BASE}/rootfs.ext4')} bytes")
    check(os.path.getsize(f"{BASE}/snap.state") > 0, inp, "snap.state is not empty", "0 bytes")
    for f, src in (("lean.ext4", LEAN_IMG), ("app.ext4", APP_IMG)):
        check(os.stat(f"{BASE}/{f}").st_ino == os.stat(src).st_ino, inp, f"{f} is a hard link to {src} (the image the snapshot captured)",
              "a different file")

def check_no_build_jail(inp):
    check(not os.path.exists(f"{JAILS}/base"), inp, f"{JAILS}/base no longer exists", "it still exists")
    check(not fc_procs("base"), inp, "no firecracker process with --id base", f"pids {list(fc_procs('base').values())}")

def restore_check():
    jid, uid = "m1a-check", 29999
    jd = f"{JAILS}/{jid}"; root = f"{jd}/root"
    inp = f"restore {BASE} into jail {jid} (jailer ... -- --enable-pci, PUT /snapshot/load resume_vm true)"
    force_clean(jid)
    os.makedirs(f"{root}/run")
    os.link(f"{BASE}/snap.state", f"{root}/snap.state"); os.link(f"{BASE}/snap.mem", f"{root}/snap.mem")
    subprocess.run(["cp", "--reflink=auto", f"{BASE}/rootfs.ext4", f"{root}/rootfs.ext4"], check=True)
    os.chmod(f"{root}/rootfs.ext4", 0o644)
    os.link(f"{BASE}/lean.ext4", f"{root}/lean.ext4"); os.link(f"{BASE}/app.ext4", f"{root}/app.ext4")
    for p in (f"{root}/rootfs.ext4", f"{root}/run"): os.chown(p, uid, uid)
    log = open(f"{jd}.console.log", "w")
    p = subprocess.Popen([JAILER, "--id", jid, "--exec-file", FC, "--uid", str(uid), "--gid", str(uid),
                          "--cgroup-version", "2", "--", "--enable-pci"], stdout=log, stderr=subprocess.STDOUT, stdin=subprocess.DEVNULL)
    try:
        api = f"{root}/run/firecracker.socket"; t = time.time()
        while not os.path.exists(api) and time.time() - t < 10 and p.poll() is None: time.sleep(0.01)
        if not check(os.path.exists(api), inp, "the Firecracker API socket appears", "it never appeared (test harness problem)"): return
        status, body = http_unix(api, "PUT", "/snapshot/load", {"snapshot_path": "/snap.state",
                                 "mem_backend": {"backend_type": "File", "backend_path": "/snap.mem"}, "resume_vm": True})
        if not check(" 204 " in status + " ", inp, "status 204", f"{status} {body[:300]}"): return
        n, _ = vcpu_threads(p.pid)
        check(n == 2, inp, "2 vCPU threads (fc_vcpu) in the restored VM", f"{n}")
        t = time.time(); s = None; last = None
        while time.time() - t < 3:
            try:
                s = socket.socket(socket.AF_UNIX); s.settimeout(1); s.connect(f"{root}/run/app.socket")
                s.sendall(b"CONNECT 5000\n"); line = b""
                while not line.endswith(b"\n"):
                    c = s.recv(1)
                    if not c: break
                    line += c
                if line.startswith(b"OK "): break
                last = repr(line); s.close(); s = None
            except OSError as e:
                last = repr(e); s = None
            time.sleep(0.05)
        if not check(s is not None, "CONNECT 5000 on run/app.socket after the restore",
                     "a line starting with OK within 3 s (lean-agent was already listening at snapshot time)", f"{last}"): return
        time.sleep(1)
        _, a = vcpu_threads(p.pid); time.sleep(5); _, b = vcpu_threads(p.pid)
        check(b - a <= 50, "vCPU ticks of the restored VM over 5 s, starting 1 s after the restore, no LSP traffic",
              "at most 50 (the VM was idle when the snapshot was taken, H1)", f"{b - a}")
        lsp = VsockLsp(s)
        lsp.send(INIT)
        m, err = lsp.until(lambda m: m.get("id") == 1, 15)
        if not check(m is not None and "result" in m, "initialize over vsock", "a result within 15 s", err or m): return
        lsp.send(INITED)
        uri = "file:///m1a.lean"
        lsp.send(did_open(uri, "#eval (2 + 12 : Nat)\n"))
        m, err = lsp.until(lambda m: "14" in (diag_text(m, uri) or ""), 60)
        check(m is not None, "didOpen with #eval (2 + 12 : Nat)", "publishDiagnostics containing 14 within 60 s", err)
    finally:
        p.terminate()
        try: p.wait(10)
        except subprocess.TimeoutExpired: p.kill(); p.wait()
        force_clean(jid)
        try: os.remove(f"{jd}.console.log")
        except FileNotFoundError: pass

def part_a():
    case("A1 build script exists")
    if not check(os.path.isfile(BUILD_SCRIPT), BUILD_SCRIPT, "the file exists", "missing"): finish()

    case("A2 refuses to run without root")
    before = file_state(BASE)
    uid = int(os.environ.get("SUDO_UID", "1000")); gid = int(os.environ.get("SUDO_GID", "1000"))
    inp = f"python3 -I scripts/build-base-snapshot.py as uid {uid}"
    try:
        r = subprocess.run(["python3", "-I", BUILD_SCRIPT], cwd=REPO, user=uid, group=gid, capture_output=True, text=True, timeout=60)
        rc = r.returncode
    except subprocess.TimeoutExpired:
        rc = "still running after 60 s"
    check(rc != 0 and rc != "still running after 60 s", inp, "a nonzero exit code", f"exit {rc}")
    check(file_state(BASE) == before, inp, f"{BASE} unchanged", "it changed")
    check(not fc_procs("base"), inp, "no build VM started", "a base firecracker is running")

    case("A3 first build, with a jail left behind by a crashed build")
    force_clean("base")
    os.makedirs(f"{JAILS}/base/root/run", exist_ok=True)
    open(f"{JAILS}/base/root/leftover", "w").write("left by a crashed build\n")
    inp = f"sudo python3 -I scripts/build-base-snapshot.py, with {JAILS}/base/root/leftover present"
    rc, out, secs = run_build()
    ok = check(rc == 0, inp, "exit code 0 within 900 s", f"exit {rc} after {secs:.0f} s, last output:\n            {tail(out)}")
    if ok: check_outputs(inp)
    check_no_build_jail(inp)
    if not ok: force_clean("base"); finish()
    first = file_state(BASE)

    case("A4 second build replaces the first")
    inp = "sudo python3 -I scripts/build-base-snapshot.py again"
    rc, out, secs = run_build()
    ok = check(rc == 0, inp, "exit code 0 within 900 s", f"exit {rc} after {secs:.0f} s, last output:\n            {tail(out)}")
    if ok:
        check_outputs(inp)
        check(file_state(BASE) != first, inp, "new files (different inode or modification time)", "the files of the first build are unchanged")
    check_no_build_jail(inp)
    if not ok: force_clean("base"); finish()

    case("A5 the published snapshot restores into a fresh jail")
    restore_check()
    finish()

# ---------------------------------------------------------------- websocket client (RFC 6455)

GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"

class WS:
    def __init__(self, port, timeout=10):
        self.s = socket.create_connection(("127.0.0.1", port), timeout=timeout)
        key = base64.b64encode(os.urandom(16)).decode()
        self.s.sendall((f"GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
                        f"Sec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n").encode())
        buf = b""
        while b"\r\n\r\n" not in buf:
            c = self.s.recv(4096)
            if not c: break
            buf += c
        head, _, self.buf = buf.partition(b"\r\n\r\n")
        lines = head.decode(errors="replace").split("\r\n")
        self.status = lines[0] if lines else ""
        hdr = {l.split(":", 1)[0].strip().lower(): l.split(":", 1)[1].strip() for l in lines[1:] if ":" in l}
        want = base64.b64encode(hashlib.sha1((key + GUID).encode()).digest()).decode()
        self.accept_ok = hdr.get("sec-websocket-accept") == want
        self.upgraded = " 101 " in self.status + " "
        self.texts = []          # raw text messages, in order
        self.binary = 0          # binary messages received
        self.close_code = None   # code of the close frame received
        self.close_t = None
        self.eof = False
        self.lock = threading.Lock(); self.cv = threading.Condition(self.lock); self.wlock = threading.Lock()
        self.sent_close = False
        if self.upgraded:
            self.s.settimeout(None)
            threading.Thread(target=self._read, daemon=True).start()

    def _frame(self, op, payload):
        h = bytes([0x80 | op]); n = len(payload)
        if n < 126: h += bytes([0x80 | n])
        elif n < 65536: h += bytes([0x80 | 126]) + struct.pack(">H", n)
        else: h += bytes([0x80 | 127]) + struct.pack(">Q", n)
        mk = os.urandom(4)
        return h + mk + bytes(b ^ mk[i % 4] for i, b in enumerate(payload))

    def raw(self, data):
        with self.wlock: self.s.sendall(data)
    def send_text(self, s): self.raw(self._frame(1, s.encode()))
    def send_json(self, obj): self.send_text(json.dumps(obj, ensure_ascii=False))
    def send_binary(self, b): self.raw(self._frame(2, b))
    def send_close(self, code=1000):
        self.sent_close = True; self.raw(self._frame(8, struct.pack(">H", code)))
    def drop(self):
        try: self.s.close()
        except OSError: pass

    def _recvn(self, n):
        while len(self.buf) < n:
            c = self.s.recv(65536)
            if not c: raise EOFError
            self.buf += c
        out, self.buf = self.buf[:n], self.buf[n:]
        return out

    def _read(self):
        parts, kind = [], None
        try:
            while True:
                b0, b1 = self._recvn(2); fin, op = b0 & 0x80, b0 & 0x0F; n = b1 & 0x7F
                if n == 126: n = struct.unpack(">H", self._recvn(2))[0]
                elif n == 127: n = struct.unpack(">Q", self._recvn(8))[0]
                mk = self._recvn(4) if b1 & 0x80 else None
                p = self._recvn(n)
                if mk: p = bytes(b ^ mk[i % 4] for i, b in enumerate(p))
                if op == 8:
                    with self.cv:
                        self.close_code = struct.unpack(">H", p[:2])[0] if len(p) >= 2 else 1005
                        self.close_t = time.time(); self.cv.notify_all()
                    if not self.sent_close:
                        try: self.send_close(self.close_code if self.close_code not in (1005, 1006) else 1000)
                        except OSError: pass
                    continue
                if op == 9:
                    try: self.raw(self._frame(10, p))
                    except OSError: pass
                    continue
                if op == 10: continue
                if op in (1, 2): parts, kind = [p], op
                elif op == 0: parts.append(p)
                if fin and kind is not None:
                    data = b"".join(parts); parts = []
                    with self.cv:
                        if kind == 2: self.binary += 1
                        else: self.texts.append(data.decode("utf-8", errors="replace"))
                        self.cv.notify_all()
                    if kind == 1: self._answer_requests(self.texts[-1])
                    kind = None
        except (EOFError, OSError):
            with self.cv: self.eof = True; self.cv.notify_all()

    def _answer_requests(self, t):
        try: m = json.loads(t)
        except ValueError: return
        if isinstance(m, dict) and "method" in m and "id" in m:
            try: self.send_json({"jsonrpc": "2.0", "id": m["id"], "result": None})
            except OSError: pass

    def wait_json(self, pred, timeout):
        """First message matching pred, as (parsed, raw). Scans every message received so far."""
        dl = time.time() + timeout
        with self.cv:
            i = 0
            while True:
                while i < len(self.texts):
                    raw = self.texts[i]; i += 1
                    try: m = json.loads(raw)
                    except ValueError: continue
                    if isinstance(m, dict) and pred(m): return m, raw
                left = dl - time.time()
                if left <= 0 or (self.eof and i >= len(self.texts)): return None, None
                self.cv.wait(min(left, 0.5))

    def wait_close(self, timeout):
        dl = time.time() + timeout
        with self.cv:
            while self.close_code is None and not self.eof and time.time() < dl: self.cv.wait(dl - time.time())
            return self.close_code

    def why(self):
        if self.close_code is not None: return f"the orchestrator closed the websocket with code {self.close_code}"
        if self.eof: return "the TCP connection ended without a close frame"
        return "no matching message arrived"

# ---------------------------------------------------------------- orchestrator under test

class Orch:
    def __init__(self, binary, port):
        force_clean(ORCH)
        self.port = port
        self.err = tempfile.NamedTemporaryFile(prefix="m1-orchestrator-", suffix=".stderr", delete=False)
        self.lines = []; self.cv = threading.Condition()
        self.p = subprocess.Popen([binary, str(port), BASE], stdout=subprocess.PIPE, stderr=self.err, stdin=subprocess.DEVNULL)
        threading.Thread(target=self._read, daemon=True).start()
    def _read(self):
        for line in self.p.stdout:
            with self.cv: self.lines.append(line.decode(errors="replace").rstrip("\n")); self.cv.notify_all()
    def wait_line(self, timeout):
        dl = time.time() + timeout
        with self.cv:
            while not self.lines and time.time() < dl and self.p.poll() is None: self.cv.wait(0.1)
            return self.lines[0] if self.lines else None
    def alive(self): return self.p.poll() is None
    def kill(self):
        if self.alive(): self.p.kill(); self.p.wait()
        force_clean(ORCH)

def free_port():
    s = socket.socket(); s.bind(("127.0.0.1", 0)); p = s.getsockname()[1]; s.close(); return p

def start(binary):
    port = free_port()
    o = Orch(binary, port)
    line = o.wait_line(15)
    want = f"listening on 127.0.0.1:{port}"
    ok = check(line == want, f"{binary} {port} {BASE}", f"first stdout line '{want}' within 15 s",
               f"'{line}'" if line is not None else ("the process exited with code %s" % o.p.returncode if not o.alive() else "no line"))
    return o, ok

def open_session(o, label):
    """Websocket plus initialize/initialized. Returns ws, or None after reporting a failure."""
    try: ws = WS(o.port)
    except OSError as e:
        fail(f"{label}: connect to 127.0.0.1:{o.port}", "a websocket connection", repr(e)); return None
    if not check(ws.upgraded and ws.accept_ok, f"{label}: opening handshake", "HTTP 101 with a correct Sec-WebSocket-Accept",
                 f"'{ws.status}', accept {'correct' if ws.accept_ok else 'wrong or missing'}"):
        return None
    ws.send_json(INIT)
    m, _ = ws.wait_json(lambda m: m.get("id") == 1 and ("result" in m or "error" in m), 30)
    if not check(m is not None and "result" in m, f"{label}: {json.dumps(INIT)}", "a response with id 1 and a result within 30 s",
                 m if m is not None else ws.why()):
        ws.drop(); return None
    ws.send_json(INITED)
    return ws

def session_jail(timeout=5):
    dl = time.time() + timeout
    while time.time() < dl:
        d = jail_dirs(ORCH)
        if d: return d[0]
        time.sleep(0.1)
    return None

# ---------------------------------------------------------------- part b: restore and relay

UTF8_TEXT = "-- grüße, ∀ x ∈ ℕ ✓ 🦀\n#eval (2 + 12 : Nat)\n#eval \"héllo ∀ 🦀\"\n"

def part_b(binary):
    case("B1 startup")
    o, ok = start(binary)
    if not ok: o.kill(); finish()
    try:
        out = subprocess.run(["ss", "-Hltn"], capture_output=True, text=True).stdout
        mine = [l.split()[3] for l in out.splitlines() if len(l.split()) > 3 and l.split()[3].rsplit(":", 1)[-1] == str(o.port)]
        check(mine and all(a == f"127.0.0.1:{o.port}" for a in mine), f"ss -ltn, port {o.port}",
              f"listening on 127.0.0.1:{o.port} only", f"{mine or 'not listening'}")

        case("B2 opening handshake")
        try: ws = WS(o.port)
        except OSError as e: fail(f"connect to 127.0.0.1:{o.port}", "a TCP connection", repr(e)); finish()
        check(ws.upgraded, "GET / with Upgrade: websocket", "status line with 101", f"'{ws.status}'")
        check(ws.accept_ok, "Sec-WebSocket-Key", "the matching Sec-WebSocket-Accept (RFC 6455 §4.2.2)", "wrong or missing")
        if not ws.upgraded: finish()

        case("B3 initialize")
        ws.send_json(INIT)
        m, _ = ws.wait_json(lambda m: m.get("id") == 1, 30)
        if not check(m is not None and "result" in m, json.dumps(INIT), "a response with id 1 and a result within 30 s",
                     m if m is not None else ws.why()): finish()
        ws.send_json(INITED)

        case("B4 the session's jail")
        jid = session_jail()
        if check(jid == "1", "the first session of a fresh orchestrator", f"one jail {JAILS}/1", f"{jail_dirs(ORCH)}"):
            root, uid = f"{JAILS}/{jid}/root", 20001
            def ino(p):
                try: return os.stat(p).st_ino
                except FileNotFoundError: return None
            for name, src in (("snap.state", f"{BASE}/snap.state"), ("snap.mem", f"{BASE}/snap.mem"), ("lean.ext4", f"{BASE}/lean.ext4"), ("app.ext4", f"{BASE}/app.ext4")):
                check(ino(f"{root}/{name}") == ino(src) and ino(src) is not None, f"{root}/{name}", f"a hard link to {src}",
                      "missing" if ino(f"{root}/{name}") is None else "a different file")
            rf = f"{root}/rootfs.ext4"
            check(ino(rf) is not None and ino(rf) != ino(f"{BASE}/rootfs.ext4"), rf, f"a copy of {BASE}/rootfs.ext4 (not a link)",
                  "missing" if ino(rf) is None else "a hard link to the base file")
            for pth in (rf, f"{root}/run"):
                if os.path.exists(pth):
                    st = os.stat(pth)
                    check((st.st_uid, st.st_gid) == (uid, uid), pth, f"owned by {uid}:{uid}", f"{st.st_uid}:{st.st_gid}")
            procs = fc_procs(jid)
            if check(jid in procs, f"firecracker processes", f"one with --id {jid}", "none"):
                check(proc_uid(procs[jid]) == uid, f"firecracker --id {jid}", f"runs as uid {uid}", f"uid {proc_uid(procs[jid])}")

        case("B5 didOpen with multi-byte UTF-8, #eval results")
        uri = "file:///m1/utf8.lean"
        ws.send_json(did_open(uri, UTF8_TEXT))
        m, _ = ws.wait_json(lambda m: "14" in (diag_text(m, uri) or "") and "héllo ∀ 🦀" in (diag_text(m, uri) or ""), 60)
        check(m is not None, f"didOpen {uri} with text {UTF8_TEXT!r}",
              "publishDiagnostics with 14 and \"héllo ∀ 🦀\" within 60 s", ws.why())

        case("B6 hover")
        ws.send_json(hover(3, uri, 1, 16))
        m, _ = ws.wait_json(lambda m: m.get("id") == 3, 30)
        check(m is not None and isinstance(m.get("result"), dict), f"hover id 3 on Nat (line 1, character 16) of {uri}",
              "a response with id 3 and a non-null result within 30 s", m if m is not None else ws.why())

        case("B7 two requests in one TCP write")
        ws.raw(ws._frame(1, json.dumps(hover(4, uri, 1, 16)).encode()) + ws._frame(1, json.dumps(hover(5, uri, 2, 1)).encode()))
        for i in (4, 5):
            m, _ = ws.wait_json(lambda m, i=i: m.get("id") == i, 30)
            check(m is not None and "result" in m, f"hover ids 4 and 5, both frames in one write",
                  f"a response with id {i} and a result within 30 s", m if m is not None else ws.why())

        case("B8 a message from Lean larger than 64 KiB")
        uri2 = "file:///m1/big.lean"
        ws.send_json(did_open(uri2, "\n".join(["#check Nat"] * 1500) + "\n"))
        m, raw = ws.wait_json(lambda m: m.get("method") == "textDocument/publishDiagnostics" and m["params"].get("uri") == uri2
                              and len(m["params"].get("diagnostics", [])) >= 1500, 120)
        if check(m is not None, f"didOpen {uri2} with 1500 lines of #check Nat", "one publishDiagnostics with 1500 diagnostics within 120 s",
                 ws.why()):
            check(len(raw.encode()) > 65536, "that publishDiagnostics", "larger than 65536 bytes (so the test means something)",
                  f"{len(raw.encode())} bytes")

        case("B9 framing of every message received")
        with ws.cv: texts = list(ws.texts); nbin = ws.binary
        check(nbin == 0, "every message the orchestrator sent", "text messages only", f"{nbin} binary messages")
        bad = []
        for t in texts:
            try: ok = isinstance(json.loads(t), dict)
            except ValueError: ok = False
            if not ok or t.lstrip().lower().startswith("content-length"): bad.append(t[:120])
        check(not bad, f"{len(texts)} text messages", "each one exactly one JSON object, with no Content-Length header",
              f"{len(bad)} bad, first: {bad[0]!r}" if bad else "")
        check(o.alive(), "the whole of part b", "the orchestrator is still running", f"it exited with code {o.p.returncode}")
    finally:
        o.kill()
    finish()

# ---------------------------------------------------------------- part c: teardown

def cleaned(label, timeout=5):
    ok = wait_clean(ORCH, timeout)
    d, p = leftovers(ORCH)
    return check(ok, label, f"no numeric jail in {JAILS} and no firecracker with a numeric --id within {timeout} s",
                 f"directories {d}, processes {p}")

def part_c(binary):
    case("C0 startup")
    o, ok = start(binary)
    if not ok: o.kill(); finish()
    try:
        case("C1 close frame")
        ws = open_session(o, "session 1")
        if ws is None: finish()
        uri = "file:///m1/first.lean"
        ws.send_json(did_open(uri, "#eval (2 + 12 : Nat)\n"))
        m, _ = ws.wait_json(lambda m: "14" in (diag_text(m, uri) or ""), 60)
        check(m is not None, f"session 1: didOpen {uri}", "publishDiagnostics with 14 within 60 s", ws.why())
        ws.send_close(1000)
        cleaned("session 1: client sends a close frame (code 1000)")
        ws.drop()

        case("C2 a later session is a fresh VM")
        ws = open_session(o, "session 2")
        if ws is not None:
            ws.send_json(hover(3, uri, 0, 16))
            m, _ = ws.wait_json(lambda m: m.get("id") == 3, 30)
            check(m is not None and ("error" in m or m.get("result") is None),
                  f"session 2: hover id 3 on {uri}, which only session 1 opened",
                  "an error or a null result (the file is not open in a fresh VM)", m if m is not None else ws.why())
            ws.send_close(1000); wait_clean(ORCH, 5); ws.drop()

        case("C3 binary message")
        ws = open_session(o, "session 3")
        if ws is not None:
            ws.send_binary(b"\x00\x01binary")
            code = ws.wait_close(5)
            check(code == 1003, "session 3: a binary message", "a close frame with code 1003 within 5 s",
                  f"code {code}" if code is not None else ws.why())
            cleaned("session 3: after the binary message")
            ws.drop()

        case("C4 TCP connection dropped without a close frame")
        ws = open_session(o, "session 4")
        if ws is not None:
            ws.drop()
            cleaned("session 4: client closes its TCP socket without a close frame")

        case("C5 the VM dies")
        ws = open_session(o, "session 5")
        if ws is not None:
            procs = fc_procs(ORCH)
            if check(len(procs) == 1, "session 5", "exactly one firecracker with a numeric --id", f"{sorted(procs)}"):
                os.kill(next(iter(procs.values())), signal.SIGKILL)
                code = ws.wait_close(5)
                check(code == 1011, "session 5: SIGKILL the session's firecracker (the vsock connection ends)",
                      "a close frame with code 1011 within 5 s", f"code {code}" if code is not None else ws.why())
                cleaned("session 5: after its firecracker was killed")
            ws.drop()

        case("C6 still serving")
        check(o.alive(), "after sessions 1 to 5", "the orchestrator is still running", f"it exited with code {o.p.returncode}")
        ws = open_session(o, "session 6")
        if ws is not None:
            uri6 = "file:///m1/sixth.lean"
            ws.send_json(did_open(uri6, "#eval (2 + 12 : Nat)\n"))
            m, _ = ws.wait_json(lambda m: "14" in (diag_text(m, uri6) or ""), 60)
            check(m is not None, f"session 6: didOpen {uri6}", "publishDiagnostics with 14 within 60 s", ws.why())

        case("C7 SIGTERM with a live session")
        live = leftovers(ORCH)
        o.p.send_signal(signal.SIGTERM)
        try: rc = o.p.wait(10)
        except subprocess.TimeoutExpired: rc = None
        inp = f"SIGTERM to the orchestrator while {live[0]} is live"
        check(rc == 0, inp, "exit code 0 within 10 s", "still running after 10 s" if rc is None else f"exit code {rc}")
        d, p = leftovers(ORCH)
        check(not d and not p, inp, "no numeric jail directory or firecracker process left", f"directories {d}, processes {p}")
    finally:
        o.kill()
    finish()

# ---------------------------------------------------------------- main

if __name__ == "__main__":
    if os.geteuid() != 0: sys.exit("run as root: sudo python3 -I m1_test.py a|b|c [binary]")
    if len(sys.argv) < 2 or sys.argv[1] not in ("a", "b", "c") or (sys.argv[1] != "a" and len(sys.argv) < 3):
        sys.exit("usage: m1_test.py a | b <binary> | c <binary>")
    if sys.argv[1] == "a":
        part_a()
    binary = os.path.abspath(sys.argv[2])
    if not os.path.isfile(binary): sys.exit(f"no such binary: {binary}")
    if not all(os.path.isfile(f"{BASE}/{f}") for f in BASE_FILES): sys.exit(f"no base snapshot in {BASE}: pass part a first")
    part_b(binary) if sys.argv[1] == "b" else part_c(binary)
```

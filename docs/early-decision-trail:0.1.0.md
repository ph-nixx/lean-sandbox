# Decision trail: exercise 1 (vsock echo) and the Lean-over-vsock architecture

This document records **the prompts that led to each insight or decision** before the `lean-agent` implementation began. It is meant to recover the line of thinking at each step. The implementation that followed has its own trail in section 11 of [lean-agent-decisions:0.1.0.md](lean-agent-decisions:0.1.0.md).

Every entry has:

- **Prompt**: the exact words, quoted verbatim with typos included;
- **Context**: what was known, assumed or stuck at that moment;
- **Led to**: the outcome, and where it is documented now.

The conversation took place in one Claude Code session, run as a self-study exercise. The rule for that format: the learner writes all the code, and only deterministic tests decide whether something works.

- Exercise 1: 2026-11-19 to 2026-11-20.
- Exercise 2 architecture: 2026-11-20 to 2026-11-23.

**Related documents:**

- [lean-agent-arch:0.1.0.md](lean-agent-arch:0.1.0.md): the first architecture. The browser skips the LSP handshake.
- [lean-agent-arch:0.2.0.md](lean-agent-arch:0.2.0.md): the architecture that was built. Plain LSP, with a pre-started Lean.
- [design-notes:0.1.0.md](design-notes:0.1.0.md): prior art (lean4game) and performance hypotheses.
- [lean-agent-decisions:0.1.0.md](lean-agent-decisions:0.1.0.md): the implementation decisions and experiments.

---

## Exercise 1: a Rust echo server over vsock, started on boot

**The goal, in the user's words:** "I have done a exercise where I manually boot vm by using curl to speak with firecracker and I configured the vm the have a external disk that boots a service with systemd which allows me to add the hello world rust binary during vm configuration with curl … I want to restart the exercise and do the following: create a small rust binary that can echo messages to the host via vsock, and manually configure the VM to start the binary on boot."

**Background terms:**

- **vsock** is a socket address family (`AF_VSOCK`) for talking between a VM and its host without networking. An address is a pair: *(CID, port)*. The CID (Context ID) identifies the VM or the host.
- **Firecracker** does not expose `AF_VSOCK` on the host. It translates vsock to a **Unix domain socket**:
  - **host → guest:** the host connects to the socket and sends `CONNECT <port>\n`. Firecracker answers `OK <port>\n`.
  - **guest → host:** Firecracker connects to `<uds_path>_<port>`.

### Entries

1. **Prompt:** "by docs/vsock.md do you mean this official resource https://github.com/firecracker-microvm/firecracker/blob/main/docs/vsock.md"
   - **Context:** gathering the official sources that define the exercise.
   - **Led to:** pinning every source to the **installed version (v1.18.0)** instead of `main`, because the docs on `main` can describe behaviour the binary does not have. That habit carried through the whole project.
2. **Prompt:** "1. echo means I can curl the socket endpoint from my host and the vm sends a response back 2. I have only ever worked with sockets in Go never Rust 3. syscall BABY"
   - **Context:** defining what "echo" meant.
   - **Led to:**
     - choosing **host-initiated** connections, with the guest as the server;
     - the question of whether plain `curl` can be a vsock client at all;
     - a plan to make the raw system calls by hand, though the `vsock` crate was used in the end.
3. **Prompt:** "stop giving multiple tasks at a time, you should have just gave '1. curl may not work, and you should check this before building on it' first"
   - **Led to:** a working rule for the rest of the project: **one task per message**.
4. **Prompts:** "1. curl uses HTTP by default so I think it try to send a http header ? 2. Firecracker expects a simple "CONNECT PORT\n"" and "I think it will reject the connection"
   - **Context:** a prediction written down before running the test.
   - **Led to:** the test result:
     - Firecracker accepted the Unix-socket connection, then **reset it** after reading curl's HTTP line, and logged `InvalidPortRequest`;
     - a valid `CONNECT 5000` with nothing listening was closed cleanly.
   - **Conclusion:** plain curl cannot be a vsock client.
5. **Prompts:** "just give me the json schema it will make this a lot faster" and "what is $CHROOT"
   - **Led to:**
     - the `PUT /vsock` body (`guest_cid`, `uds_path`) from the v1.18.0 swagger file;
     - the key jailer concept that **paths in API calls are resolved inside the chroot**. `$CHROOT` is `/srv/jailer/firecracker/vmN/root`, and Firecracker sees it as `/`.
6. **Prompt:** "so this path is bad because the socket is already in use by the firecracker API ?"
   - **Led to:** `uds_path` must not collide with the API socket. The choice became `/run/app.socket`.
7. **Prompt:** "the connect was closed, does this mean that the socket was closed and can no longer accept request ?"
   - **Led to:** running the same command a second time to find out. The listener survived; only that one connection was closed.
8. **Prompt:** "why does my program need to know the port ?"
   - **Led to:** the idea that a vsock address is *(CID, port)*. The guest program must `bind` and `listen` on the port that the host names in `CONNECT`.
9. **Prompts:** "there is not reason to take multi line strings", then "so I forgot to tell you, the new message delimiter is \r\n", then "no the server does not write back \r\n"
   - **Context:** the hidden tests failed against the original spec ("echo all bytes until close").
   - **Led to:** the learner owning the protocol: CRLF-delimited messages, echoed back without the delimiter.
   - **Lesson learned:** a stream socket has no message boundaries, so the protocol has to define them.
10. **Prompt:** "its a good idea to change this to simple right ?"
    - **Context:** the old unit used `Type=oneshot` for a hello-world binary, and the new binary runs forever.
    - **Led to:** reading `systemd.service(5)` on `Type=`. A long-running server needs `simple`, the default; `oneshot` would leave the unit "activating" forever.
11. **Prompt:** "yep the exect command did not have a port, which cause an instant crash"
    - **Led to:** fixing the unit file in two steps:
      - a quoted heredoc (`<<'EOF'`) wrote `$APP_PORT` into the file literally;
      - quotes around the whole `ExecStart=` value made systemd treat `"/opt/app/vsock-echo 5000"` as a single program path.
12. **Prompt:** "the connect message is over riding the echo message ?"
    - **Context:** `printf 'CONNECT 5000\nhello\r\n' | nc -U …` returned `OK …` but no `hello`.
    - **Led to:** testing the hypothesis by only adding `sleep 1` to keep the client open. With that, `hello` came back, which **falsified** the hypothesis: the timing of the client's close was what mattered.
13. **Prompt:** "so is the response not comming back an issue with my echo server or nc on the host ?"
    - **Led to:** an open question that was never fully settled: whether Firecracker tears down a connection when the host half-closes it (Ncat shuts down its write side on stdin EOF). The `--no-shutdown` test was never run with a valid input file.
14. **Prompt:** "we are done with this excersie"
    - **Outcome:** a Rust vsock echo server, started by systemd on boot, answering through Firecracker's `CONNECT` socket.

**Sources / further reading (exercise 1):**

- `vsock(7)`: https://man7.org/linux/man-pages/man7/vsock.7.html
- Firecracker v1.18.0 vsock design (host- and guest-initiated connections): https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/vsock.md
- Firecracker v1.18.0 API spec (`PUT /vsock`): https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/src/firecracker/swagger/firecracker.yaml
- Firecracker jailer (chroot, uid/gid, cgroups): https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/jailer.md
- `systemd.service(5)` (`Type=`, `ExecStart=` quoting): https://man7.org/linux/man-pages/man5/systemd.service.5.html
- `journalctl(1)`: https://man7.org/linux/man-pages/man1/journalctl.1.html
- `bash(1)`, "Here Documents" (quoted delimiters): https://www.gnu.org/software/bash/manual/bash.html#Here-Documents

---

## Exercise 2: Lean 4 over vsock, the architecture

**The goal, in the user's words:** "lets start working on the next exercise which will involve me extending the vsock-echo program to spawn the Lean 4 LSP and take lean files over vsock"

**Background terms:**

- **LSP (Language Server Protocol)** is JSON-RPC messages, each framed by a `Content-Length` header, between an editor (the client) and a language server.
- **`lean --server`** is Lean's LSP server. A *watchdog* process starts one *worker* process per open file.
- **`initialize`** is the first request of every LSP session, and may be sent only once.

### Phase A: talking to `lean --server` by hand

15. **Prompt:** "for now lets stick with (a) since its simpler to get working; also we start by building a host only version that uses basic unix stream sockets so I can redirect a local lean file into net cat and the server with the terminal open prints the JSON RPC"
    - **Led to:**
      - the discovery that under option (a), a transparent pipe, a raw `.lean` file is *not* valid input, because `lean --server` only understands framed LSP;
      - the follow-up "ok I the file I pipe in will be a LSP message".
16. **Prompts:** "how do I get the content length ?" and "why NO WORK ? cat body.json | xargs -I -0 {} printf …"
    - **Led to:**
      - learning that `Content-Length` is the **byte** length of the JSON body only;
      - building messages with `printf` + `wc -c`;
      - two `xargs` pitfalls: `-I` takes the next word as its replacement string, and xargs strips quotes from its input.
    - **First real result:** `lean --server` answered `initialize`, then exited with `Stream was closed` when stdin hit EOF. That fact later became decision D5 ("never close Lean's stdin").

### Phase B: how many Lean processes, and how many VMs

17. **Prompt:** "why would we spawn a new lean --server instance on every connection and not just use the same one ?"
    - **Led to:** the reasons one server serves one client:
      - `initialize` may be sent only once;
      - request IDs from different clients would collide;
      - frames could interleave on a shared stream;
      - one client closing would end the session for everyone.
18. **Prompt:** "for a normal IDE would lean --server stay running while the lean file is open ?"
    - **Led to:** a server's lifetime is **one editor session**, not one file: one watchdog, one worker per open document. One connection corresponds to one editor session.
19. **Prompts:** "so in the future each client should get its own VM correct ?", "what are the trade offs ?", "so with the one vm to many clients setup firecracker protects the host from the untrusted code the clients run but does not protect the clients from each other", then "one vm per clients seem like the best option for now"
    - **Context:** Lean's `#eval` can run arbitrary code, including file and network I/O.
    - **Led to:** **one VM per client.**
      - Firecracker and the jailer isolate the host from the guest.
      - Inside one shared VM, clients would only be as isolated as Linux users and namespaces make them.
      - At that point the agent service ran as root, so not at all.

### Phase C: who speaks LSP

20. **Prompts:** "I think lean --server should be called once at startup and we give the client a local lean file", then "what I'm imagining is that the vm acts like a sandbox for the players lean file, this allows use to take advantage if firecracker snapshots in the feature", then "lets go with ii"
    - **Led to:** option (ii): the client sends a raw `.lean` file, and the agent owns the LSP session. A snapshot taken *after* `initialize` would then contain a warm Lean.
21. **Prompt:** "why cant the lean-agent just be transparent pipe and the orchestrator has to understand the LSP ?"
    - **Led to:** the **trust argument**, the first time it came up. The orchestrator runs on the host, so having it parse output from a process running untrusted code adds attack surface. It also exposed the vsock reset on snapshot restore, which a pure pipe would turn into a Lean exit.
22. **Prompt:** "so the chain is client (frontend that display the LSP messages) -(web socket)-> orchestrator -(vsock)-> lean-agent; the orchestrator will ideally will just be sending the lean --server output directly to the client to be parsed and shown on screen"
    - **Led to:** the "split": raw file in, Lean's LSP messages out. It was confirmed with "yep thats the split".
23. **Prompt:** "one question first: if the client is sending the raw .lean file constantly and the first half of the file is unchanged is lean --server able to skip the redundant work ?"
    - **Led to:** Lean's **incremental elaboration**:
      - `textDocument/didChange` on the *same* URI with an increasing `version` reuses the work before the first change;
      - changing the imports restarts the worker.
24. **Prompts:** "why does the agent need to read initialize", "what if we change the design so browser does send initialize ?", then "its feels dirty that both the browser and the lean-agent do similiar roles"
    - **Led to:** recognising a design smell: LSP knowledge was split between two components. That framed the clean choices:
      - **A**, the agent is the only LSP speaker;
      - **B**, the browser is the only LSP speaker.
25. **Prompts:** "I found some prior art, how does this project handle this trade off ? https://github.com/leanprover-community/lean4game", then "how does the prior art handle features like (hover, goals) ?" and "so the hover docs are generated and cached client side ?"
    - **Led to:** lean4game's answer is option A:
      - the Node server is the only LSP client, and the browser sends tactics over HTTP;
      - hover and goal data are **precomputed inside Lean** by a custom RPC method (`Game.checkProof`), then held by the browser.
    - Documented in [design-notes:0.1.0.md](design-notes:0.1.0.md).

### Phase D: performance questions that came back later

26. **Prompts:** "do you predict that our usage of firecracker will yield a noticable load time reduction ?", "why do you think bubble wrap will be faster ?" and "what about server load, do we benefit from the ability to stop lean processes because of snap shots"
    - **Led to:** the hypotheses that a cold Firecracker VM is slower to start than bubblewrap, and that the real win comes from **snapshots**: warm restores and evicting idle sessions without losing them. These were later measured in E6 and E7.
27. **Prompt:** "why cant I just make the mathlib binary read only and shared amongst all the vms ?"
    - **Led to:** the first mention of **virtio-pmem + DAX**: a read-only drive shares disk but not RAM, and pmem with DAX can share RAM.
    - **This idea came back much later** (decision trail entry 32 in `lean-agent-decisions`) and became E9, the biggest single improvement measured: a heavy session at 1024 MiB opened 13.5× faster, and the library was stored once on the host.
28. **Prompt:** "these past insights are great and you should cache them in a md file in @docs but tell me what you will cache first"
    - **Led to:** [design-notes:0.1.0.md](design-notes:0.1.0.md).

### Phase E: from arch 0.1.0 to arch 0.2.0

29. **Prompts:** "what if the browser is the full LSP client", "what does this mean ? initialize comes from the browser after restore" and "why doesnt the orchestrator determine when to snapshot and not the browser or agent"
    - **Led to:** the distinction between *who triggers* a snapshot (always the orchestrator) and *what state exists* when it is taken (which depends on who sends `initialize`).
30. **Prompts:** "so can the orchestrator still snapshop a vm correctly if the browser own the LSP", "can we solve this by adding logic that allows the host to tell when the agent has been initialized", then "the browser caching InitializedResult sounds like it could work, its kinda like a JWT skipping the loggin" and "I would be writting my own LSP client so this should not be a problem"
    - **Led to:** **arch 0.1.0**:
      - the agent sends `initialize` before the snapshot;
      - a custom browser client skips the handshake and receives the saved `InitializeResult`.
    - The JWT analogy was refined into "session resumption": the state lives in the snapshotted Lean, not in the token.
    - See [lean-agent-arch:0.1.0.md](lean-agent-arch:0.1.0.md).
31. **Prompt:** "I went with a new arch design @docs/arch:0.2.0.md; lets restart the milestones to implement the lean-agent arch:0.2.0 specifies"
    - **Context:** a revision by the user, written independently.
    - **Led to:** **arch 0.2.0**, which is what was built:
      - **plain LSP end to end**: the browser does the normal handshake, so any standard client works;
      - a base snapshot of a **started but not initialised** Lean;
      - one websocket per session, and the VM destroyed when the websocket closes;
      - idle VMs snapshotted and restored transparently.
    - The rationale for dropping arch 0.1.0 is recorded in [lean-agent-arch:0.2.0.md](lean-agent-arch:0.2.0.md), "Superseded design". The implementation trail continues in [lean-agent-decisions:0.1.0.md](lean-agent-decisions:0.1.0.md), section 11.

**Sources / further reading (exercise 2):**

- LSP 3.17 specification:
  - Base Protocol (framing, `Content-Length`): https://microsoft.github.io/language-server-protocol/specifications/lsp/3.17/specification/#baseProtocol
  - Lifecycle Messages (`initialize`, `initialized`, `shutdown`, `exit`): https://microsoft.github.io/language-server-protocol/specifications/lsp/3.17/specification/#lifeCycleMessages
  - `textDocument/didChange` and `TextDocumentSyncKind`: https://microsoft.github.io/language-server-protocol/specifications/lsp/3.17/specification/#textDocument_didChange
- Lean 4 language-server design (watchdog, one worker per file, compacted regions): https://github.com/leanprover/lean4/blob/v4.36.0/src/Lean/Server/README.md
- Lean 4 release v4.36.0: https://github.com/leanprover/lean4/releases/tag/v4.36.0
- lean4game, the prior art: https://github.com/leanprover-community/lean4game
- bubblewrap, the sandbox lean4game uses: https://github.com/containers/bubblewrap
- Firecracker design, "Threat Containment" (host isolation model): https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/design.md
- Firecracker snapshot support (create and load, vsock reset, clones): https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/snapshotting/snapshot-support.md
- Firecracker virtio-pmem (the shared read-only memory idea from entry 27): https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/pmem.md

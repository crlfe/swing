# Swing — Architecture

Status: current. Prototype 1 is complete; the agent harness, model egress
proxy, ingress routes, and interactive PTY extend it in Prototype 2.
Date: 2026-12-05

## 1. Purpose

Swing runs untrusted project code and untrusted LLM agents in disposable,
hermetic environments. The primary unit of isolation is a QEMU microVM running
NixOS; inside each VM, one or more lightweight bwrap containers provide the
actual development/build/test environment. A lower-security mode runs the same
containers directly on the host, for semi-trusted workloads that need hardware
or network access and for bootstrapping.

## 2. Goals and non-goals

### Prototype 1 goals

- Start a QEMU VM from a Nix-built image, with no network interface.
- Run bwrap containers inside the VM and on the host, through one interface.
- Bootstrap a Swing-managed Nix store using the official Nix binary tarball.
- Build and promote packages into that store, including the disk image itself.
- A web UI that browses and edits files inside a container.
- All bootstrap, build, and test flows runnable without QEMU.

### Prototype 1 non-goals

- Any LLM or agent functionality.
- Store promotion gates (tests, approvals, signatures).
- Persistence, session reattach, or SQLite.
- Network egress filtering.
- macOS/Windows hosts.
- GPU passthrough.
- SSH/remote nodes.

The P1 non-goals describe the original milestone scope. The current build adds
the agent harness and model egress proxy (§5.3), ingress routes (§8.2.1), and
interactive PTY sessions. The remaining non-goals still apply.

## 3. Terminology

| Term | Meaning |
| --- | --- |
| **Node** | Where containers run: the local physical node (`host`) or a virtual node. SSH physical nodes are future work. |
| **Physical node** | A machine Swing connects to directly. Containers share its kernel. |
| **Virtual node** | A Swing-managed QEMU microVM. Containers run inside it. |
| **Supervisor** | Singleton process per node. Owns container lifecycle and multiplexes the channel. |
| **Executor** | Per-container process, PID 1 inside bwrap. Serves filesystem, exec, and PTY requests. |
| **Container** | One bwrap sandbox plus its executor. |
| **Node kind** | `physical` or `virtual`; the isolation boundary for containers on that node. |
| **Store** | The Swing-managed Nix store. Physical-node containers get a session store; virtual-node containers get the guest store read-only. |
| **Base** | The authoritative read-only portion of the host store. |
| **Session store** | A per-container hardlink tree over base, used on a physical node. |
| **Promotion** | Copying paths from a session store into base, with policy checks. |
| **Guest daemon** | The VM's `nix-daemon`, which owns the guest store and runs sandboxed builds. |
| **Disk image** | A bootable NixOS raw (GPT/EFI) image in the store, identified by its store path. It boots a virtual node. |
| **Container image** | An OCI root filesystem image. Not supported yet. |
| **Rootfs closure** | A Nix store closure bound at `/` inside a container. |
| **Ingress route** | A hostname-to-container-port HTTP route under `swing.localhost`, with per-route authentication. |
| **Egress proxy** | A host-mediated outbound path for a container. Today this is only the model API. |

## 4. Threat model and node kinds

Two adversaries:

1. Untrusted project code. Builds, dev shells, tests, and editor tooling execute
   arbitrary code by design. Nix's own sandbox covers derivations; bwrap covers
   everything that runs outside one.
2. Untrusted LLM agents. Assumed adversarial: prompt-injected by repository
   content, capable of deliberate exfiltration or host attack.

| Node kind | Boundary | Is adversarial code acceptable? |
| --- | --- | --- |
| `physical` | bwrap: namespaces, ro binds, cgroup limits, dropped capabilities | **No.** Shared kernel; a kernel bug escapes to the host. |
| `virtual` | QEMU microVM, then bwrap inside | Yes. The VM is the security boundary. |

Rules:

- The physical node is for the human developer, semi-trusted workloads that
  need network or devices (Nix downloads, GPU inference), and bootstrapping.
  It uses a private hardlink session store and local Nix with the userns
  sandbox enabled; the container is still the only boundary, its session
  database is writable, and promotion is explicit.
- Physical-node containers intentionally retain access to the host CPU and
  memory, the host `/etc` and toolchain paths read-only, unrestricted networking
  when requested, and selected devices such as `/dev/kvm`. `/proc` is a private
  procfs, not the host's. Fingerprinting is accepted on physical nodes.
  Sanitization is workload-dependent and tracked in [TODO.md](../../TODO.md).
- Any adversarial agent or untrusted project runs `virtual`. The supervisor
  enforces this from the node kind; the UI displays the node kind of every session.
- In a virtual node the guest `nix-daemon` owns the store, database, and log and
  runs sandboxed builds. Containers are unprivileged (uid 1000) daemon clients
  with a read-only store; they cannot write the store or forge build metadata.
- The VM has no NIC. All traffic crosses the virtio-serial channel to the host.
- Secrets (model API keys, etc.) live only on the host side of that channel.

## 5. Architecture

```
browser (Vite + Preact)
   │  HTTP + token/cookie
   ▼
swing (Rust: CLI + localhost server + event log)
   │  SWP over inherited fd (3)   ┌─ future: SWP over ssh stdio
   ▼                             │
swing-supervisor (host or VM) ───┘
   │  SWP over inherited fd (3)
   ├── swing-executor (container A)
   └── swing-executor (container B)
        each executor is PID 1 inside bwrap
```

Every connection is initiated from the more-privileged side outward: `swing`
connects to the supervisor, the supervisor spawns executors and connects to them.
Executors never dial out.

### 5.1 Process model

- `swing` — CLI and HTTP server. Owns the event log, VM lifecycle, and the
  authoritative store. Takes a single-instance lock at
  `$XDG_RUNTIME_DIR/swing/swing.lock`.
- `swing-supervisor` — one per node. Started by `swing` as a child on the host,
  or as a systemd unit in the VM. Accepts container lifecycle commands, spawns
  `swing-executor` inside bwrap, and muxes stream IDs.
- `swing-executor` — one per container. Receives sandbox specs, execs commands,
  serves the filesystem API, and reports exits.

Physical and virtual nodes run the same supervisor and executor binaries, so
there is exactly one code path for container behavior.

### 5.2 Nodes and backends

A node is addressed by:

```rust
enum Node {
    Host,
    Vm { image: StorePath },
    // Ssh { target: String },  // post-prototype
}
```

`swing` obtains a channel to a node's supervisor through a transport:

| Node | Transport |
| --- | --- |
| Host | inherited socketpair end, fd 3 (`--control-fd 3`) |
| VM | virtio-serial port `swing.control` |
| SSH (future) | stdio of `ssh host swing-supervisor --stdio` |

Transports are byte streams; the framing layer is identical for all three.
No transport is allowed to change protocol semantics. One connection carries
many logical streams, so the host multiplexes container, filesystem, and exec
requests by stream ID. `swing-channel` implements this multiplexer generically
over `AsyncRead + AsyncWrite`, so the same code serves fds, the serial port,
and future stdio transports.

Passing the host channel as an fd, rather than binding a Unix socket, keeps the
control plane off the filesystem: there is no socket path to connect to and no
local connect surface that bypasses the HTTP token. The supervisor and executor
receive fd 3 via `pre_exec`/bwrap; each sets `FD_CLOEXEC` after adopting it so
spawned commands cannot inherit the control channel.

The guest supervisor runs with `--serial /dev/virtio-ports/swing.control`. A
virtio-serial port returns a zero-length read when the host has not written
anything; that is not EOF. The serial reader therefore keeps a partial-frame
buffer and treats zero reads as "wait and retry", rather than closing and
reopening the channel (which would drop buffered requests).

### 5.3 Wire protocol (SWP, version 6)

Frame:

```
+--------+-----------+---------+---------+
| len u32| stream u32| type u16| payload |
+--------+-----------+---------+---------+
```

- `len` covers `stream + type + payload`.
- Maximum frame 4 MiB. Bulk data is chunked at 256 KiB.
- Payloads are `postcard`-encoded (compact, no schema drift hazards, `serde`).
- Bits are big-endian.

Connection lifecycle:

1. `Hello { version, role }` / `HelloAck`.
2. Version mismatch is fatal; no negotiation in P1.
3. Multiplexed streams follow.

`Data` frames carry `StreamData` (`Stdout`, `Stderr`, `Stdin`, or raw bytes for
a bidirectional connection). PTY sessions add a `Resize` frame with a
`TerminalSize { rows, cols }` payload. `Reset` cancels an active exec stream and
kills its command or PTY.

A listener stream is opened with `ListenTcp`; the executor binds loopback-only
and returns `Listening { port }`. Each accepted connection produces a
single-use `Token` frame carrying a `TokenNotice { listener, token }`. The host
can claim it with `AcceptTcp { listener, token }`, which turns that stream into
a raw byte bridge. Tokens expire after ten seconds and a small pending-connection
limit applies backpressure.

The harness uses this for model traffic: the host runs an HTTP proxy over
accepted streams, injects `OPENCODE_API_KEY`, `x-opencode-session`, and an
identifying user agent, and forwards only `/v1/chat/completions` to OpenCode Go.
The container's OpenCode provider points at `127.0.0.1:18080/v1` with a dummy
token; it has no network interface and never sees the real key.

Stream types:

| Type | Direction | Purpose |
| --- | --- | --- |
| `Control` | swing ↔ supervisor | Create/destroy/list containers, node status |
| `Fs` | swing → executor | List, stat, read, write, mkdir, rename, remove |
| `Exec` | swing → executor | Spawn, PTY, stdin, stdout, stderr, resize, exit |
| `Store` | supervisor → swing | Promotion requests and results |
| `Event` | supervisor → swing | Container/node state changes |

Flow control is in-process backpressure: bounded per-stream queues block the
producer instead of dropping frames. `CREDIT_WINDOW`/`WindowUpdate` are reserved
for a future transport that needs wire-level credit but are not used today.
`Reset` cancels the targeted exec or PTY stream, and the executor kills the
command it started. Exec timeouts are also executor-enforced: when `timeout_ms`
expires, the executor kills the command it started.

### 5.4 Supervisor

- Holds a table of containers and their states:
  `Creating → Running → Exited { code } → Destroyed`.
- Spawns executors via bwrap (see 5.5) and routes `Fs`/`Exec` streams to them.
- Enforces per-container cgroup v2 limits: `pids.max`, `memory.max`,
  `cpu.max`, and an I/O weight. Limits are best-effort: the unprivileged host
  physical node usually cannot create cgroups, while the root virtual node can.
- Owns container teardown: kill the cgroup and remove runtime dirs.
- `--die-with-parent` on every bwrap invocation; the supervisor itself exits if
  its channel closes.

### 5.5 Executor and sandbox spec

An executor is launched as:

```
bwrap --unshare-all --die-with-parent --new-session \
      --clearenv --cap-drop ALL \
      --proc /proc --dev /dev --tmpfs /tmp \
      --ro-bind /usr /usr --ro-bind /bin /bin --ro-bind /lib /lib ...
      --ro-bind /run/current-system/sw /run/current-system/sw   # NixOS guest
      --bind <session-nix> /nix          # physical node
      --dir /run/swing --bind <runtime> /run/swing \
      --dir /workspace --bind <workspace> /workspace \
      -- /run/swing/bin/swing-executor
```

- `--unshare-all` includes the network namespace. The bootstrap mode opts out
  with `--share-net`; ordinary containers never do.
- Host toolchain directories are bound read-only when they exist. This is the
  P1 rootfs. Replacing it with a minimal Nix-built closure is a hardening step,
  not a semantic change: the workspace remains the only persistent project
  path. `/tmp` and `/run/swing` are transient and writable, and physical-node
  containers also get a writable per-container Nix session at `/nix`.
- In a NixOS guest, `/run/current-system/sw` and the guest's `/nix/store` are
  bound read-only so the container can use system tools without a NIC.
- The runtime directory is bound at `/run/swing`; the executor is placed there
  by the supervisor. The supervisor passes the executor one end of a socketpair
  as fd 3, and the executor serves multiplexed `Fs`/`Exec` streams over it.
  No control socket is created on disk.
- Guest binaries are built with `-C target-feature=+crt-static` so they do not
  depend on the host's glibc. `scripts/build-guest-bin.sh` produces them.

The very first bootstrap container is an explicit exception: it binds the host
toolchain because no Nix store or closure exists yet.

## 6. Nix store model

### 6.1 Layout

```
$XDG_DATA_HOME/swing/
├── nix/
│   ├── store/                 # base store
│   ├── var/nix/db/            # base DB
│   ├── var/nix/log/
│   └── conf/nix.conf
├── images/                    # optional cache of built images (mirrors store)
└── log/
```

Physical-node containers bind their session tree at `/nix`; virtual-node
containers bind the guest `/nix/store` read-only and the daemon socket. Store
paths therefore keep their baked-in `/nix/store/...` prefixes; no rewriting.

### 6.2 Layers

Physical and virtual nodes use different store models.

**Physical node (semi-trusted).** Each container gets a private session tree at
`run/<id>/nix`, bound at `/nix`, materialized from base at container start:

- `store/`: hardlinks of every base store path. Store paths are immutable, so
  sharing inodes is safe.
- `var/`: a real copy of the base database, logs, profiles, and GC roots,
  because Nix mutates these in place.

The session is discarded on teardown. Nix runs in single-user mode with
`sandbox = true` and `sandbox-fallback = false`. Nix creates a user namespace
for each build, so the sandbox works inside bwrap even though bwrap has dropped
all capabilities. The build sees the store and a private `/tmp`, not the
container's workspace, the host filesystem, or the network. This needs
unprivileged user namespaces on the host. Disk image builds no longer opt out: the
repart image is built by `systemd-repart` in the same sandbox.
(`SWING_NO_SANDBOX=1` remains available for exceptional builds.)

The session store and its database remain writable by the container, so
promotion is still an explicit trust decision: the physical node is for
semi-trusted workloads, not adversarial ones. Promotion is explicit. Keeping
the database in the same writable tree avoids the "path exists but is not
registered" failure mode of a shared DB over a different store. The hardlink
farm costs O(store paths) per container start; that is acceptable for the
bootstrap/build mode.

**Virtual node (adversarial).** The guest's `nix-daemon` owns `/nix/store`, the
database, and the log. Containers run as the unprivileged `swing` user (uid
1000), mount `/nix/store` read-only, and bind the daemon socket read-only. The
client uses `NIX_REMOTE=daemon`.

- The daemon runs with `sandbox = true`, `trusted-users = [ "root" ]`, and
  `allowed-users = [ "*" ]`. The container's uid makes it an untrusted client;
  it cannot disable the sandbox or write the store/DB/log.
- Builds execute in the daemon's sandbox on the guest, where root and kernel
  namespaces are available. This is the Nix sandbox that cannot run inside
  bwrap.
- The store is shared by containers in the same VM. Outputs are content
  addressed; use separate VMs for trust or confidentiality boundaries.
- There is no per-container store and no promotion in the guest; the guest
  store is ephemeral with the VM.

### 6.3 Bootstrap

`swing bootstrap`:

1. Downloads the official Nix binary tarball for the host architecture.
2. Verifies the published checksum (and signature where available).
3. Extracts into base `/nix` and registers its paths in the base DB.
4. Builds the first container rootfs closure and promotes it.

This is a trusted operation: the artifact is hash-verified before it is allowed
to touch base. It may run inside a network-enabled bootstrap container for
uniformity, but its writes to base are gated on verification, not on the
sandbox. Ordinary workload containers never write base.

A repo checkout performs this full bootstrap on first run. A release ships a
prebuilt disk image and a minimal base store; `swing` verifies a manifest and
skips the download.

### 6.4 Promotion

Promotion applies to the physical node, where a container has its own session
store. Virtual-node builds are done by the daemon and are not promoted.

1. The caller sends `Promote { container, paths }` to the supervisor.
2. Validation:
   - every path exists in that container's session store;
   - no path already exists in base with different content (content addressing
     makes this a corruption signal, not a conflict);
   - the path is inside `/nix/store` and has a valid store-path form.
3. Transfer runs two short-lived bwrap helpers: `nix-store --export` with the
   session bound at `/nix`, then `nix-store --import` with base bound at `/nix`.
   Import writes the DB entries, so base stays consistent without hand-editing
   the DB.
4. Every promotion is recorded as an event, accepted or rejected.

P1 rejects any promotion that would replace an existing base store path. All
promotions are logged as events. Gate hooks (tests, approvals, signatures)
attach at step 2 later.

### 6.5 disk images

The disk image is a NixOS raw GPT/EFI image built with `systemd-repart` inside a
container and promoted like any other derivation, so `ImageId` is its store
path. The repart build runs entirely in the Nix sandbox: no inner VM and no
device access. It copies the store closure into the root partition; a oneshot
service registers that closure in the Nix database before `nix-daemon` starts,
because the repart image does not run `nixos-install`.

The EFI image needs OVMF at boot. Store paths are read-only, so QEMU boots with
an ephemeral qcow2 overlay over the raw image:

```
qemu-system-x86_64 ... \
  -drive if=pflash,format=raw,readonly=on,file=<OVMF_CODE.fd> \
  -drive if=pflash,format=raw,file=$RUNTIME/OVMF_VARS.fd \
  -drive file=$RUNTIME/disk.qcow2,if=virtio,format=qcow2 \
  -device virtio-serial-pci \
  -chardev socket,fd=3,id=swing \
  -device virtserialport,chardev=swing,name=swing.control
```

where `$RUNTIME/disk.qcow2` has the raw store image as its backing file
(`qemu-img create -F raw`). The VM gets no NIC. Defaults: 2 vCPU, 2048 MiB RAM,
and a 4 GiB root partition in the image.

## 7. Filesystem API

The file browser is the application layer of P1, but the API is the same one the
agent will use in P2. It is capability-based:

- The only root is the container's `/workspace`.
- Paths are relative. Resolution uses `openat2(RESOLVE_BENEATH)` or `cap-std`
  directory handles; no string path joins, no `..` escape, no symlink escape.
- Operations: `list`, `stat`, `read`, `write`, `mkdir`, `rename`, `remove`.
- Reads and writes are chunked at 256 KiB. Single-request reads cap at 4 MiB.
- Symlinks are reported but not followed when the target leaves the root.
- Text/binary detection drives preview; large files stream rather than buffer.
- Errors carry a stable code (`NotFound`, `NotPermitted`, `IsDirectory`, ...).

The API is served by the executor, so the browser sees the container's actual
view, including its mounted filesystem view.

## 8. Host control plane

### 8.1 Authentication

`swing` binds `127.0.0.1:0`, generates a 32-byte token, and prints:

```
http://swing.localhost:<port>/?token=<base64url>
```

- On first request the token is exchanged for an `HttpOnly; SameSite=Strict;
  Path=/` cookie, followed by a 302 to strip the token from the URL.
- The browser URL uses `swing.localhost:<port>` so its cookie is not shared with
  other local servers. `Origin` is validated
  on state-changing requests. Requests with `Sec-Fetch-Site: cross-site` are
  rejected. No CORS headers are emitted.
- `Referrer-Policy: no-referrer`; CSP allows only same-origin assets.
- The token never enters JavaScript or `localStorage`. It remains valid for
  the lifetime of the server process; it is not a single-use credential.
- The server refuses to start if the port is already bound.

### 8.2 Endpoints

There is no separate session endpoint: any request carrying `?token=<token>`
exchanges it for the session cookie. The router lives in
`crates/swing/src/server.rs`; this table lists the current endpoints.

| Method | Path | Purpose |
| --- | --- | --- |
| `GET` | `/api/health` | Server health |
| `GET` | `/api/nodes` | List nodes and status |
| `POST` | `/api/nodes` | Create a virtual node |
| `DELETE` | `/api/nodes/:id` | Destroy a node and its containers |
| `GET` | `/api/nodes/:id/containers` | List containers |
| `POST` | `/api/nodes/:id/containers` | Create a container from a spec |
| `DELETE` | `/api/containers/:id` | Destroy a container |
| `POST` | `/api/containers/:id/agent` | Start the model egress proxy (virtual nodes only) |
| `POST` | `/api/containers/:id/exec` | Run a command |
| `GET` | `/api/containers/:id/exec/ws` | Interactive exec/PTY WebSocket |
| `GET` | `/api/containers/:id/fs?path=` | List a directory |
| `GET` | `/api/containers/:id/fs/content?path=` | Read a file |
| `PUT` | `/api/containers/:id/fs/content?path=` | Write a file |
| `POST` | `/api/containers/:id/fs/mkdir` | Create a directory |
| `POST` | `/api/containers/:id/fs/rename` | Rename |
| `DELETE` | `/api/containers/:id/fs?path=` | Remove |
| `GET` | `/api/events` | SSE stream of events |
| `GET` | `/api/audit` | Full in-memory event log |
| `POST` | `/api/bootstrap` | Bootstrap the store |
| `GET` | `/api/store` | Store status |
| `POST` | `/api/disk-images` | Build the disk image |
| `GET` | `/api/disk-images/current` | Current disk image |
| `POST` | `/api/containers/:id/promote` | Promote paths from a container |
| `POST` | `/api/containers/:id/ingress` | Register an in-container HTTP port |
| `GET` | `/api/ingress` | List ingress routes |
| `DELETE` | `/api/ingress/:host` | Remove an ingress route |

`/api/audit` and the SSE stream may contain any sensitive data the container
or agent has had access to, including command arguments, filesystem paths,
and store paths. Treat them as sensitive container data.

### 8.2.1 Ingress routes

An in-container HTTP server can be exposed at a generated
`app-<label>.swing.localhost:<port>` host. The host dispatcher checks `Host`
before control-plane auth: `swing.localhost` and the loopback aliases use the
control router, registered ingress hosts use the ingress proxy, and everything else
returns `421 Misdirected Request`.

- Creating an ingress route returns a one-time `/_swing/ingress/auth?token=...` URL.
- The exchange sets a host-only `swing_ingress_session` cookie (`HttpOnly;
  SameSite=Strict; Path=/`) and redirects to `/`. No `Domain` attribute is
  used, so the cookie cannot reach `swing.localhost` or another ingress host.
- The proxy validates the cookie on every request, then removes it from the
  `Cookie` header before forwarding. The ingress target never sees it.
- Target `Set-Cookie` headers drop the reserved name and any `Domain` attribute,
  so a container cannot target the parent domain or the control plane.
- Ingress hosts get only neutral response hardening (`X-Content-Type-Options:
  nosniff`); the control-plane CSP and framing rules do not apply.
- `Origin`, when present, must equal the route's own origin. Cross-route requests
  are rejected even though all subdomains are same-site.
- Forwarding uses `ConnectTcp` to `127.0.0.1:<port>` inside the container and
  an HTTP-level reverse proxy, so headers and cookies can be sanitized per
  request. Request bodies are capped at 16 MiB and response bodies at 32 MiB.
- SSE responses are streamed instead of collected under the response-size
  cap, and the `ConnectTcp` tunnel stays open until the body ends.
- WebSocket upgrades are forwarded through the same tunnel. After the upstream
  `101`, the browser and app connections are bridged bidirectionally until
  either side disconnects. Other upgrade protocols are rejected.

### 8.3 Events

`swing` keeps a bounded recent-event `Vec<Event>` and broadcasts new events
over SSE. Command arguments are truncated and common secret-shaped arguments
are redacted, but the audit stream still reflects container activity and must be
treated as sensitive.

```rust
enum Event {
    ServerStarted { version: String },
    BootstrapStarted,
    BootstrapFinished { store_entries: u64 },
    NodeCreated { node: NodeId, kind: NodeKind },
    NodeExited { node: NodeId, status: ExitStatus },
    ContainerCreated { container: ContainerId, node: NodeId, node_kind: NodeKind },
    ContainerExited { container: ContainerId, code: i32 },
    StoreWrite { path: StorePath, container: ContainerId },
    PromotionRequested { paths: Vec<StorePath> },
    PromotionAccepted { paths: Vec<StorePath> },
    PromotionRejected { paths: Vec<StorePath>, reason: String },
}
```

The in-memory log is the source of truth for P1. Persistence later means adding
a sink, not restructuring callers.

## 9. State and lifecycle

- `swing` owns all lifetime. Killing `swing` tears down every node and
  container. There is no reattach in P1.
- A single-instance lock prevents two servers.
- Nodes are referenced by stable IDs for the lifetime of the process.
- Container specs are immutable after creation; changing one means recreate.

## 10. Prototype 1 demo

1. `swing` starts, prints a URL; the browser opens to an empty dashboard.
2. The user bootstraps the store; the event log shows progress.
3. The user creates a physical-node network-enabled container and builds the
   disk image in it; the image is promoted into the store.
4. The user creates a virtual node from that image; it boots with no NIC.
5. The user creates a container inside the virtual node and browses, edits, creates, and
   deletes files in `/workspace`.
6. Every session displays its node kind; the store panel shows promoted paths.

## 11. Prototype 1 milestones

**M0 — Skeleton.**
Rust workspace, `swing` server with token/cookie auth, Preact dashboard, SWP
framing, host supervisor, executor, exec with streamed stdio, event log.
*Done:* launch `uname -a` in a physical-node container from the browser and see
output; no QEMU involved.

**M1 — Bootstrap and store.**
Download/verify Nix, populate base, network-enabled container, run `nix --version`,
build a trivial derivation into a session store, promote it.
*Done:* host base store gains the package exactly once; a second promote of the
same path is rejected; no network is needed for the second container.

**M2 — Image and VM.**
Build the NixOS raw image in a container, promote it, boot it with virtio-serial and
no NIC, start `swing-supervisor` in the guest, create a container there.
*Done:* the whole flow works from the UI, and `swing` never passed a NIC to
QEMU.

**M3 — File browser.**
Capability-based fs API, rw browsing and editing on both node kinds, binary/text
handling, streaming.
*Done:* reads and writes round-trip in a VM container; a path-escape attempt is
refused and logged.

**M4 — Hardening and verification (implemented).**
Node-kind badges and enforcement stubs, single-instance lock, teardown on exit,
promotion logging, test suite, developer README.
*Done:* the test plan below passes, with QEMU-dependent tests separable.

## 12. Test plan

**Unit.** Frame codec and negotiated limits; path resolution and symlink policy;
store path validation; event folding.

**Integration, no QEMU.**
- Bootstrap from a local tarball fixture.
- `nix build` in a session store, promote, verify base is unchanged on a rejected
  promote.
- Filesystem round-trip and path-escape attempts.
- Network isolation: a container without `--share-net` cannot reach the host.
- Exec timeout terminates the running command.
- Killing `swing` leaves no bwrap, supervisor, or QEMU processes.

**Integration, QEMU.**
- A virtual node boots from a promoted image with no NIC.
- Supervisor handshake and container creation over virtio-serial.
- File browser round-trip inside the VM.
- Teardown removes the overlay disk.

CI runs the no-QEMU suite everywhere. QEMU tests need `/dev/kvm` and therefore a
self-hosted runner or a nightly job.

## 13. Development environment

- Linux with user namespaces enabled and a working `bubblewrap` (≥ 0.8).
- A kernel that supports unprivileged user namespaces; 6.1+ recommended.
- `/dev/kvm` for the QEMU test group only.
- Recent Rust toolchain; Node + pnpm for the web app.
- Some distributions restrict unprivileged user namespaces (AppArmor on
  Ubuntu 24.04+). Swing fails the container operation rather than silently
  running with a weaker sandbox.

The README mirrors this section and adds the exact install commands.

## 14. Deferred decisions

- Nix DB/log/GC details and base-store garbage collection.
- Promotion gates: which checks run, where approvals live, how signatures work.
- Workspace modes: live share versus copy-and-diff for adversarial agents.
- Egress filtering for network-enabled containers.
- Persistence and reattach; SQLite schema.
- GPU device exposure and its effect on the physical-node threat model.
- Per-container disk quotas and a bwrap seccomp deny-list (QEMU's seccomp
  sandbox is enabled; container seccomp is still deferred).
- Remote (SSH) nodes and their secret handling.

## 15. Roadmap

Prototype 2, v1, post-v1, and pending code cleanups are tracked in
[TODO.md](../../TODO.md).

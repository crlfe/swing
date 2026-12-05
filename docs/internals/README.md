# Internals

This directory describes how Swing works: process model, wire protocol,
sandboxing, store layout, virtual-node boot, security invariants, and testing.

The full architecture document is
[`architecture.md`](architecture.md). This page is the orientation and index.

## System shape

```text
browser
  │ HTTP + WebSocket, loopback only
  ▼
swing (axum/hyper)
  ├── host supervisor (inherited fd)
  │     └── bwrap containers → executor (PID 1)
  ├── virtual node (QEMU, no NIC)
  │     └── guest supervisor (virtio-serial)
  │           └── bwrap containers → executor (PID 1)
  ├── ingress proxy  (browser → container HTTP, SSE, WebSocket)
  └── egress proxy   (container → host → model API)
```

## Crates

| Crate | Responsibility |
| --- | --- |
| `swing-core` | Shared types, events, frame codec, protocol version, path helpers. |
| `swing-channel` | Framed multiplexed streams over `AsyncRead + AsyncWrite`; handshake and fd passing. |
| `swing-supervisor` | Per-node container lifecycle, executor spawning, stream routing, cgroups, serial/fd transports. |
| `swing-executor` | Per-container filesystem, exec, PTY, listener, and raw TCP bridge. PID 1 inside bwrap. |
| `swing-store` | Nix store layout, bootstrap, session materialization, promotion. |
| `swing` | CLI, HTTP control plane, web assets, ingress and egress proxies, QEMU boot. |
| `web` | Vite + Preact UI. |

## Process model

- `swing` is the control plane and owns all lifetimes.
- The physical node's supervisor is a child process started with one end of a
  Unix socketpair as fd 3.
- A virtual node's supervisor runs inside the guest and is reached over
  virtio-serial.
- The supervisor spawns one executor per container inside bwrap.
- The control fd is closed on exec for commands, so workloads cannot inherit it.
- There is no control socket on disk.

## Transports

| Node | Transport |
| --- | --- |
| Physical (`host`) | inherited socketpair end, fd 3 (`--control-fd 3`) |
| Virtual | virtio-serial port `swing.control` |
| SSH physical (future) | stdio of `ssh host swing-supervisor --stdio` |

All transports are byte streams; the framing layer is identical.

## Protocol

The current version is `swing_core::VERSION` (6).

Frame:

```text
+--------+-----------+---------+---------+
| len u32| stream u32| type u16| payload |
+--------+-----------+---------+---------+
```

- `len` covers `stream + type + payload`.
- Maximum frame: 4 MiB.
- Bulk data is chunked at 256 KiB.
- Payloads are `postcard`-encoded.
- Big-endian.
- Handshake: `Hello { version, role }` / `HelloAck`; version mismatch is fatal.

Streams cover container control, filesystem, exec/PTY, store promotion, events,
listener tokens, and raw TCP bridges. See
[`architecture.md`](architecture.md) §5.3 for details.

## Data directory

Defaults to `$XDG_DATA_HOME/swing`; override with `--data-dir` or
`SWING_DATA_DIR`.

```text
<data-dir>/
├── nix/          # managed Nix store and database
├── workspaces/   # per-container writable workspaces
├── run/          # per-container runtime dirs, executor logs, session stores
├── images/       # cached disk-image pointer files
├── vms/          # VM overlays, OVMF vars, serial and QEMU logs
├── builds/       # build state
├── cache/        # cached inputs
└── log/          # logs
```

The runtime directory defaults to `$XDG_RUNTIME_DIR/swing`; override with
`SWING_RUNTIME_DIR`. It holds the single-instance lock.

For space estimates and the current cleanup workaround, see
[Disk usage and cleanup](../guide/disk-usage.md).

## Security invariants

- A virtual node has no NIC. All guest communication crosses virtio-serial.
- Secrets stay host-side. The model API key is injected by the egress proxy and
  never enters a container.
- A physical-node container shares the host kernel and is not an adversarial
  boundary.
- A virtual-node container is behind the QEMU boundary and runs as uid 1000
  against the guest Nix daemon.
- Containers drop all capabilities, use private namespaces, bind host toolchain
  paths read-only, and make only the workspace writable.
- Ingress routes validate `Host`, `Origin`, cross-site fetch metadata, and a
  host-only `HttpOnly` cookie. The reserved cookie is stripped before forwarding.
- The control plane validates its token, `Host`, and `Origin`, refuses
  non-loopback hosts, and sets a strict cookie and security headers.
- The audit/event stream may contain sensitive container data.

## Store model

Physical-node containers get a per-container session store: hardlinked store
paths and a writable copy of the Nix database. Promotion copies paths into the
base store and rejects replacement.

Virtual-node containers use the guest `nix-daemon`, a read-only `/nix/store`,
and `NIX_REMOTE=daemon`. The guest store is shared by containers in the same VM.

## Disk images

The disk image is a bootable NixOS raw image built with `systemd-repart`. It
contains the guest supervisor, `nix-daemon`, bwrap, and OpenCode. Swing boots it
with an ephemeral qcow2 overlay, no NIC, a minimal QEMU device set, a serial
console log, and a virtio-serial control port.

## Pinned inputs

- Guest protocol: `swing_core::VERSION` = 6.
- Nix: 2.36.0 official binary tarball, verified by SHA-256.
- Image nixpkgs: `b6018f87da91d19d0ab4cf979885689b469cdd41`.
- OpenCode in the guest image: 2.4.1.
- Model egress: OpenCode Go, model `deepseek-v4.1-flash`, forwarding only
  `/v1/chat/completions` with a 16 MiB request cap.

## CLI and environment

Main flags:

```text
swing --port <port>       # 0 chooses a free loopback port
swing --data-dir <path>   # override the data directory
swing --open              # open the printed URL in a browser
swing --unsafe-direct     # no bwrap; CI/development only, not a sandbox
```

Environment variables used by the server and build:

| Variable | Purpose |
| --- | --- |
| `SWING_DATA_DIR` | Data directory (`--data-dir` overrides). |
| `SWING_RUNTIME_DIR` | Runtime directory for the instance lock. |
| `SWING_GUEST_BIN_DIR` | Static guest supervisor/executor location. |
| `SWING_SUPERVISOR_BIN` | Explicit host supervisor binary. |
| `SWING_SKIP_ASSETS` | Skip both guest-binary and web-asset rebuilds. |
| `SWING_SKIP_GUEST_BUILD` | Skip rebuilding static guest binaries. |
| `SWING_SKIP_WEB_BUILD` | Skip rebuilding `web/dist`. |
| `SWING_WEB_DIST` | Serve the UI from an explicit directory. |
| `SWING_ROOTFS` | Default container rootfs closure when a spec omits one. |
| `SWING_NO_SANDBOX` | Allow exceptional unsandboxed physical-node Nix builds. |
| `SWING_UNSAFE_DIRECT` | Same as `--unsafe-direct`. |
| `SWING_NIX_URL`, `SWING_NIX_SHA256` | Override the pinned Nix tarball. |
| `OPENCODE_API_KEY` | Host-side model key used by the egress proxy. |

Test scripts also use `SWING_BIN`, `SWING_DISK_IMAGE`, and
`SWING_SECRET_SENTINEL`.

## Development and testing

- Root [README.md](../../README.md) has build, run, and test commands.
- `scripts/smoke.sh`: control plane, exec, filesystem, no QEMU.
- `scripts/ingress-smoke.sh`: ingress auth, cookies, SSE, WebSocket.
- `scripts/m1-smoke.sh`: real sandbox, Nix bootstrap/build/promote.
- `scripts/m2-smoke.sh` to `m4-redteam.sh`: virtual node, isolation, hardening.
- `scripts/daemon-smoke.sh`: guest Nix daemon behavior.

## Where to go next

- [`architecture.md`](architecture.md) — full design and rationale.
- [`../guide/concepts.md`](../guide/concepts.md) — user-facing vocabulary.
- [`../design/`](../design/README.md) — UI process and research.

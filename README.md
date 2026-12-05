# Swing

Portable, hermetic development environments: QEMU microVMs with disposable
bwrap containers inside, for building and testing untrusted projects and
untrusted LLM agents.

The architecture lives in [docs/internals/architecture.md](docs/internals/architecture.md).
This README is the practical companion: how to build, run, and test the current
prototype.

Documentation: [guide](docs/guide/README.md) · [design](docs/design/README.md) ·
[internals](docs/internals/README.md) · [index](docs/README.md).

## Status

Prototype 1 complete: M4 hardening and red-team checks. Prototype 2 is
underway with an interactive PTY terminal.

- Rust backend (`swing`), HTTP control plane with token auth, SSE events.
- `swing-supervisor` and `swing-executor` speaking a framed protocol.
- Container lifecycle, command execution with streamed output, a
  capability-based filesystem API, and interactive PTY sessions.
- Swing-managed Nix store: bootstrap from the official Nix binary tarball,
  per-container session stores, and explicit promotion into the base store.
- QEMU virtual nodes booted from a Nix-built image, with no network interface and
  the control channel carried over virtio-serial.
- Multiple containers per VM with separate workspaces, read-only host views,
  private network namespaces, and best-effort cgroup v2 limits.
- Preact web UI: nodes, containers, command runner, xterm.js terminal, file
  browser, store bootstrap, promotion, disk image build, and virtual-node boot.

The red-team suite checks host-secret isolation, capabilities, read-only
mounts, path and symlink escapes, network isolation, cross-container access,
mount denial, and audit logging.

## Requirements

- Linux with user namespaces enabled and a working `bubblewrap` (>= 0.8).
- A kernel with unprivileged user namespace support; 6.1+ recommended.
- `/dev/kvm` for the QEMU-backed virtual node and its tests.
- Rust (stable) and Node + pnpm for the web app.

Some distributions restrict unprivileged user namespaces (AppArmor on Ubuntu
24.04+). `swing` will report a clear error instead of running a degraded
sandbox.

Check the sandbox prerequisites quickly:

```sh
bwrap --ro-bind / / --unshare-all true && echo "bwrap ok"
```

## Build

```sh
cargo build
(cd web && pnpm install && pnpm build)
```

For release artifacts, use `./scripts/build-release.sh` instead of
`cargo build --release`. It remaps the build host's paths out of the host and
guest binaries, so distributed executables and the disk image do not reveal the
build user or workspace layout.

## Run

```sh
target/debug/swing --port 0 --open
```

The URL printed at startup contains an access token. Opening it exchanges the
token for an `HttpOnly; SameSite=Strict` cookie and redirects, so the token
does not remain in the address bar. The token remains valid for the lifetime
of the server process. The server binds to
`127.0.0.1`, but the printed URL uses `swing.localhost`; that keeps the session
cookie isolated from other local servers on the same port.

Data (workspaces, runtime dirs) defaults to `$XDG_DATA_HOME/swing`; override
with `--data-dir` or `SWING_DATA_DIR`.

### Unsandboxed development mode

`--unsafe-direct` runs the executor without bwrap. It exists for CI and for
environments that cannot create namespaces, and it is **not** a sandbox. Never
use it with untrusted code.

```sh
target/debug/swing --unsafe-direct --port 0
```

## Nix store

`swing` manages its own Nix tree at `$SWING_DATA_DIR/nix`, mounted at `/nix` in
containers. The host does not need Nix installed.

1. Click **Bootstrap store** (or `POST /api/bootstrap`). This downloads the
   pinned official Nix binary tarball, verifies its SHA-256, extracts it into
   the base store, and registers the store database inside a bwrap helper.
2. Create a container with unrestricted network to fetch or build packages.
   Physical-node containers get a private session store: base paths are hardlinked
   and the database is copied, so writes never touch base. Virtual-node
   containers use the VM's daemon instead (see below).
3. Promote a path with `POST /api/containers/:id/promote` (or the UI). The
   supervisor exports it from the session and imports it into base, rejecting
   any attempt to replace an existing base path.
4. Offline containers then see the promoted path.

Physical-node containers run single-user Nix with `sandbox = true` and
`sandbox-fallback = false`. Nix creates a user namespace for each build, so the
sandbox works inside bwrap even though bwrap has dropped all capabilities. The
build sees the store and a private `/tmp`, not the container's workspace, the
host filesystem, or the network. This requires unprivileged user namespaces on
the host. Disk image builds use the same sandbox; `SWING_NO_SANDBOX=1` remains
available for exceptional physical-node builds that need extra devices.

The physical-node session store is a hardlink farm. Store paths are immutable, so
this is safe; the tradeoff is O(paths) work per container start. The session
database is still writable by the container, so physical-node promotion remains a
semi-trusted path; use the virtual node for adversarial projects.

## Guest builds

In the virtual node the guest's `nix-daemon` owns `/nix/store`, the database, and the
log, and performs the sandboxed builds. Containers run as uid 1000, see
`/nix/store` read-only, bind the daemon socket, and use `NIX_REMOTE=daemon`.
They cannot write the store or the database, and untrusted clients cannot
disable the sandbox. The daemon's sandbox has no network and does not see the
container's workspace. The guest store is shared by containers in the VM, so
use separate VMs for trust or confidentiality boundaries.

## Virtual nodes

The disk image is a NixOS **raw** disk image (GPT, EFI/UKI) containing
`swing-supervisor`, `nix-daemon`, and `bubblewrap`. It is built with
`systemd-repart` inside the physical-node Nix sandbox — no inner VM and no
`make-disk-image` — then promoted into the base store like any other derivation.

1. Build statically linked guest binaries:

   ```sh
   ./scripts/build-guest-bin.sh
   ```

   They land in `target/release/guest/` by default (`PROFILE=debug` for a
   debug build). Set `SWING_GUEST_BIN_DIR` to override the location. Static
   linking avoids depending on the host's glibc. The image embeds these
   binaries, so rebuild the image after changing the guest code.

   A normal `cargo build` also rebuilds the release guest binaries and
   `web/dist` automatically. Set `SWING_SKIP_ASSETS=1` to skip both, or
   `SWING_SKIP_GUEST_BUILD=1` / `SWING_SKIP_WEB_BUILD=1` to skip one.

2. Click **Build disk image** (or `POST /api/disk-images`). This builds the repart image
   inside a container, then promotes the resulting store path. Expect a few
   minutes and a few GB on first run. The output is a store directory
   containing `swing.raw`.

3. Click **Boot virtual node** with the image path (or `POST /api/nodes` with
   `{"kind":"virtual","image":"/nix/store/...-swing"}`). The virtual node boots with
   an ephemeral qcow2 overlay over the raw image, no NIC, a virtio-serial port
   named `swing.control`, and a serial console log under the data directory.
   Booting the EFI image needs OVMF; `swing` looks for it under
   `/usr/share/OVMF` or `/usr/share/edk2/x64`.

4. Create a container inside the VM and run commands or browse files. The guest
   supervisor is reached over the same framed protocol as the host supervisor.
   The image includes `opencode` 2.4.1; use the **Agent** button or run
   `XDG_CONFIG_HOME=/etc SWING_MODEL_TOKEN=swing-proxy opencode --standalone`.
   Set `OPENCODE_API_KEY` in the host environment before starting `swing`; the
   model egress proxy injects it on the host and the container never sees it.

## Test

```sh
cargo test          # unit tests: protocol framing, path safety, filesystem API
./scripts/smoke.sh  # control plane, exec, and file API (safe to run anywhere)
./scripts/ingress-smoke.sh  # ingress HTTP, SSE, WebSocket, and cookie checks
./scripts/m1-smoke.sh  # bootstrap, build, promote, offline read (needs bwrap + network)
SWING_DISK_IMAGE=/path/to/swing.raw ./scripts/m2-smoke.sh  # boot a virtual node and use it
SWING_DISK_IMAGE=/path/to/swing.raw ./scripts/m3-smoke.sh  # two containers, isolation
SWING_DISK_IMAGE=/path/to/swing.raw ./scripts/m4-redteam.sh  # hardening checks
SWING_DISK_IMAGE=/path/to/swing.raw ./scripts/daemon-smoke.sh  # guest daemon builds
```

`smoke.sh` uses `--unsafe-direct` and needs no QEMU or bwrap. `ingress-smoke.sh`
uses the physical node and needs Python 3 for its test servers. `m1-smoke.sh`
exercises the real sandbox path and downloads Nix on first run.

## Layout

```
crates/swing-core        protocol, frame codec, shared types, events
crates/swing-supervisor  per-node container lifecycle and stream routing
crates/swing-executor    per-container fs/exec server (PID 1 inside bwrap)
crates/swing             CLI + localhost HTTP server + web assets
web                      Vite + Preact UI
scripts/smoke.sh         M0 end-to-end check
```

## Protocol

Frames are `[len u32][stream u32][type u16][payload]`, big-endian, maximum
4 MiB, with `postcard`-encoded payloads. `swing-channel` multiplexes logical
streams over any byte stream: an inherited fd on the host, virtio-serial in the
virtual node, and stdio for a future SSH node. See [docs/internals/architecture.md](docs/internals/architecture.md) §5.3.

## Isolation inside a VM

Each container gets its own workspace bind, its own PID/network/IPC/UTS/mount
namespaces, and a read-only view of the host toolchain. Containers cannot see
one another's workspaces, and the VM has no NIC. The supervisor applies cgroup
v2 limits (`memory.max`, `pids.max`, `cpu.max`) when it can create a cgroup;
the physical node usually cannot, the root virtual node can.

## Hardening

- QEMU runs with `-nodefaults`, its own seccomp sandbox, a minimal device set
  (one virtio disk, virtio-serial, serial log), and no NIC.
- Containers run with all capabilities dropped, no-new-privs, private
  namespaces, read-only host views, and only the workspace writable.
- Exec requests have a 15-minute default timeout; per-request timeouts are
  supported.
- `/api/audit` returns the append-only event log, including every command and
  every refused path or symlink escape.

## Persistent development state

The repository and `target/` survive reboots. To keep the Nix base store,
images, and VM runtime state under `$HOME` as well, source the dev environment:

```sh
source scripts/dev-env.sh      # SWING_DATA_DIR=~/swing-dev
mkdir -p "$SWING_DATA_DIR"
PROFILE=release ./scripts/build-guest-bin.sh
./target/debug/swing --open
```

The `/tmp` directories used by the smoke scripts are only ephemeral test state.

## Security notes

- The physical node uses the host kernel and is not an adversarial boundary.
  Adversarial agents and untrusted projects require a virtual node.
- Physical-node containers intentionally retain access to the host CPU and
  memory for local inference: they can read the host `/etc` (including local
  user names) and read-only host toolchain paths, and may access `/dev/kvm`.
  `/proc` is a private procfs, not the host's. This is accepted for
  semi-trusted host containers; fingerprinting is not a goal there. See the
  sanitization TODO in [TODO.md](TODO.md).
- The filesystem API resolves paths beneath the workspace root and rejects
  `..`, absolute paths, and symlink escapes.
- `/api/audit` and `/api/events` may contain any sensitive data the container
  or agent has had access to, including command arguments and filesystem
  paths. Treat the audit stream as container data, not public metadata.
- The HTTP control plane validates the token, sets a strict cookie, binds
  only to loopback, and rejects non-loopback `Host` headers and cross-site
  origins. Egress filtering is tracked in later milestones.

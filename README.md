# Swing

Portable, hermetic development environments: QEMU virtual machines with
disposable containers inside, for building and testing untrusted projects and
untrusted LLM agents.

This README covers building, running, and testing the current prototype.

- User guide: [docs/guide/](docs/guide/README.md)
- Architecture and internals: [docs/internals/](docs/internals/README.md)
- Product and UI design: [docs/design/](docs/design/README.md)
- Documentation index: [docs/README.md](docs/README.md)

## Status

Prototype 1 complete: M4 hardening and red-team checks. Prototype 2 is
underway; the interactive terminal, agent harness, host-side model access, and
exposed servers are implemented.

- Rust backend (`swing`), local HTTP server with token auth, and live events.
- Isolated node and container runtime processes with a framed control channel.
- Container lifecycle, command execution with streamed output, a file browser,
  and interactive terminal sessions.
- Swing-managed Nix store: bootstrap from the official Nix binary tarball,
  per-container session stores, and explicit promotion into the base store.
- QEMU virtual nodes booted from a Nix-built disk image, with no network
  interface and an isolated control channel.
- Preact web UI: nodes, containers, command runner, xterm.js terminal, file
  browser, store bootstrap, promotion, disk image build, and virtual-node boot.
- Agent harness, host-side model access, and exposed HTTP servers for
  containers.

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

Install the web dependencies once:

```sh
pnpm --dir web install --frozen-lockfile
```

Then a normal Cargo build also builds the web assets and static runtime
binaries:

```sh
cargo build
```

For release artifacts, use `./scripts/build-release.sh` instead of
`cargo build --release`. It remaps the build host's paths out of the host and
runtime binaries, so distributed executables and the disk image do not reveal the
build user or workspace layout.

## Run

```sh
cargo run -- --port 0 --open
```

The URL printed at startup contains an access token. Opening it exchanges the
token for an `HttpOnly; SameSite=Strict` cookie and redirects, so the token
does not remain in the address bar. The token remains valid for the lifetime
of the server process. The server binds to
`127.0.0.1`, but the printed URL uses `swing.localhost`; that keeps the session
cookie isolated from other local servers on the same port.

Data (workspaces, runtime dirs) defaults to `$XDG_DATA_HOME/swing`; override
with `--data-dir` or `SWING_DATA_DIR`. Disk images and the managed Nix store can
consume several gigabytes quickly; see
[Disk usage and cleanup](docs/guide/disk-usage.md).

For the first-run workflow — store bootstrap, containers, disk images, the
agent, and exposed servers — see the [quickstart](docs/guide/quickstart.md).

### Unsandboxed development mode

`--unsafe-direct` runs containers without the sandbox. It exists for CI and for
environments that cannot create namespaces, and it is **not** a sandbox. Never
use it with untrusted code.

```sh
target/debug/swing --unsafe-direct --port 0
```

## Nix store

`swing` manages its own Nix tree at `$SWING_DATA_DIR/nix`, mounted at `/nix` in
containers. The host does not need Nix installed. Bootstrap it from the UI or
`POST /api/bootstrap`; the pinned official Nix tarball is verified before it is
extracted into the base store.

Physical-node containers get a private session store, so builds never touch
the base store. Promotion makes a built path available to other containers and
rejects replacement of an existing path. Virtual-node containers use the VM's
shared store and see `/nix/store` read-only.

See [Concepts](docs/guide/concepts.md) for the store vocabulary and
[Architecture](docs/internals/architecture.md#6-nix-store-model) for the
tradeoffs.

## Virtual nodes

The disk image is a NixOS **raw** disk image (GPT, EFI/UKI) containing the
Swing runtime and tools. It is built reproducibly from the pinned Nix inputs,
then promoted into the base store like any other derivation.

Build and boot it from the UI or the API; the first build takes a few minutes
and a few GB. Booting the EFI image needs OVMF under `/usr/share/OVMF` or
`/usr/share/edk2/x64`. The runtime binaries are built statically by
`./scripts/build-guest-bin.sh`, and the image includes `opencode` 2.4.1. Set
`OPENCODE_API_KEY` in the host environment before starting `swing`; host-side
model access injects it and the container never sees it.

See the [quickstart](docs/guide/quickstart.md) for the full image, boot, and
agent flow.

## Test

```sh
cargo test          # unit tests: protocol framing, path safety, filesystem API
./scripts/smoke.sh  # local server, exec, and file API (safe to run anywhere)
./scripts/ingress-smoke.sh  # exposed-server HTTP, SSE, WebSocket, and cookie checks
./scripts/m1-smoke.sh  # bootstrap, build, promote, offline read (needs bwrap + network)
SWING_DISK_IMAGE=/path/to/swing.raw ./scripts/m2-smoke.sh  # boot a virtual node and use it
SWING_DISK_IMAGE=/path/to/swing.raw ./scripts/m3-smoke.sh  # two containers, isolation
SWING_DISK_IMAGE=/path/to/swing.raw ./scripts/m4-redteam.sh  # hardening checks
SWING_DISK_IMAGE=/path/to/swing.raw ./scripts/daemon-smoke.sh  # virtual-node package builds
```

`smoke.sh` uses `--unsafe-direct` and needs no QEMU or bwrap. `ingress-smoke.sh`
uses the physical node and needs Python 3 for its test servers. `m1-smoke.sh`
exercises the real sandbox path and downloads Nix on first run.

## Layout

```
crates/swing-core        protocol, frame codec, shared types, events
crates/swing-supervisor  per-node container lifecycle and stream routing
crates/swing-executor    per-container fs/exec server (PID 1 inside bwrap)
crates/swing-store       Nix store layout, bootstrap, session stores, promotion
crates/swing             CLI + localhost HTTP server + web assets
web                      Vite + Preact UI
scripts/                 build, smoke, and red-team checks
```

See the [internals index](docs/internals/README.md#crates) for the full crate
table.

## Persistent development state

The repository and `target/` survive reboots. To keep the Nix base store,
images, and VM runtime state under `$HOME` as well, source the dev environment:

```sh
source scripts/dev-env.sh      # SWING_DATA_DIR=~/swing-dev
mkdir -p "$SWING_DATA_DIR"
PROFILE=release ./scripts/build-guest-bin.sh
cargo run -- --open
```

The `/tmp` directories used by the smoke scripts are only ephemeral test state.

## Security and isolation

- The physical node uses the host kernel and is not an adversarial boundary.
  Adversarial agents and untrusted projects require a virtual node.
- Physical-node containers can use the host CPU and memory, read the host `/etc`
  and toolchain paths read-only, request unrestricted networking, and access
  selected devices such as `/dev/kvm`. `/proc` is a private procfs. The
  workspace is the only persistent project path; the per-container Nix session
  is also writable.
- Virtual nodes have no NIC. Containers inside them sit behind the QEMU
  boundary, use private namespaces, drop all capabilities, and see read-only
  host views. The guest store is shared by containers in the VM, so use
  separate VMs for trust or confidentiality boundaries.
- The local HTTP server binds only to loopback, exchanges the startup token for
  a strict cookie, rejects non-loopback `Host` headers and cross-site origins,
  and keeps the audit stream local.
- `/api/audit` and `/api/events` may contain any sensitive data the container or
  agent has had access to, including command arguments and filesystem paths.
  Treat the audit stream as container data, not public metadata.

See the [guide safety notes](docs/guide/README.md#safety-notes) and
[internals security invariants](docs/internals/README.md#security-invariants)
for the full lists.

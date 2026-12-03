# Swing

Portable, hermetic development environments: QEMU microVMs with disposable
bwrap containers inside, for building and testing untrusted projects (and
someday untrusted LLM agents).

The design lives in [DESIGN.md](DESIGN.md). This README is the practical
companion: how to build, run, and test the current prototype.

## Status

Prototype 1, milestone M0: control plane skeleton.

- Rust backend (`swing`), HTTP control plane with token auth, SSE events.
- `swing-supervisor` and `swing-executor` speaking a framed protocol.
- Container lifecycle, command execution with streamed output, and a
  capability-based filesystem API.
- Preact web UI: create/destroy containers, run commands, browse and edit files.

Not yet: Nix store bootstrap and promotion (M1), VM images (M2), hardening (M4).

## Requirements

- Linux with user namespaces enabled and a working `bubblewrap` (>= 0.8).
- Kernel >= 5.11 for unprivileged overlayfs; 6.1+ recommended.
- `/dev/kvm` for the future QEMU test group.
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

## Run

```sh
target/debug/swing --port 0 --open
```

The URL printed at startup contains a one-time access token. Opening it
exchanges the token for an `HttpOnly; SameSite=Strict` cookie and redirects,
so the token does not remain in the address bar. All traffic is bound to
`127.0.0.1`.

Data (workspaces, runtime dirs) defaults to `$XDG_DATA_HOME/swing`; override
with `--data-dir` or `SWING_DATA_DIR`.

### Unsandboxed development mode

`--unsafe-direct` runs the executor without bwrap. It exists for CI and for
environments that cannot create namespaces, and it is **not** a sandbox. Never
use it with untrusted code.

```sh
target/debug/swing --unsafe-direct --port 0
```

## Test

```sh
cargo test          # unit tests: protocol framing, path safety, filesystem API
./scripts/smoke.sh  # end-to-end control plane, exec, and file API (unsafe-direct)
```

The smoke test needs no QEMU and no bwrap. Sandboxed integration tests will be
added with M1 and gated on bwrap availability.

## Layout

```
crates/swing-core        protocol, frame codec, shared types, events
crates/swing-supervisor  per-place container lifecycle and stream routing
crates/swing-executor    per-container fs/exec server (PID 1 inside bwrap)
crates/swing             CLI + localhost HTTP server + web assets
web                      Vite + Preact UI
scripts/smoke.sh         M0 end-to-end check
```

## Protocol

Frames are `[len u32][stream u32][type u16][payload]`, big-endian, maximum
4 MiB, with `postcard`-encoded payloads. The same framing is used over Unix
sockets today and over virtio-serial in the VM tier later. See
[DESIGN.md](DESIGN.md) §5.3.

## Security notes

- The container tier shares the host kernel and is not an adversarial boundary.
  Adversarial agents and untrusted projects require the `vm+container` tier.
- The filesystem API resolves paths beneath the workspace root and rejects
  `..`, absolute paths, and symlink escapes.
- The HTTP control plane validates the token, sets a strict cookie, and binds
  only to loopback. Host/Origin validation and egress filtering are tracked in
  later milestones.

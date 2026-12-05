# Concepts

## Node

A **node** is where containers run. Swing has two node kinds:

- **Physical node**: the local machine. Containers run directly on its kernel
  with bwrap. This is the default `host` node.
- **Virtual node**: a Swing-managed QEMU microVM. Containers run inside the
  guest, behind the hypervisor boundary.

Remote SSH physical nodes are planned but not implemented. A node's kind is the
primary isolation boundary; a container does not carry a separate isolation setting.

## Container

A **container** is one bwrap sandbox plus its executor process. It has:

- its own workspace
- private PID, network, IPC, UTS, and mount namespaces
- all capabilities dropped
- a read-only view of the host toolchain
- best-effort cgroup v2 limits
- an executor that serves filesystem, exec, and PTY requests over the control
  channel

Swing containers are long-lived development sandboxes, not OCI/Docker process
containers. They do not have an OCI entrypoint or a container image.

## Workspace

The **workspace** is the only persistent project path in a container. It is
bound at `/workspace`. A physical-node container has a host-side workspace
under the data directory; a virtual-node container has one inside the VM.
Workspaces are per-container, and containers cannot see one another's
workspaces.

Containers also have a transient writable `/tmp` and `/run/swing`. Physical-node
containers additionally get a writable per-container Nix session at `/nix`;
virtual-node containers see `/nix/store` read-only.

## Supervisor and executor

- The **supervisor** is a singleton process per node. It creates and destroys
  containers, spawns executors, routes streams, and enforces limits.
- The **executor** is a per-container process, PID 1 inside bwrap. It serves
  the filesystem API, runs commands, manages PTYs, and reports exits.

The host talks to the node's supervisor over a framed multiplexed protocol:
an inherited file descriptor for the physical node, virtio-serial for a virtual
node, and stdio as the planned SSH transport.

## Store

Swing manages its own Nix tree; the host does not need Nix installed.

- **Base store**: the authoritative, read-only store at `<data-dir>/nix`.
- **Session store**: a per-container hardlink tree over the base store, used on
  physical nodes. New store paths and Nix database changes stay in the session;
  the base store remains read-only.
- **Guest store**: the virtual node's store, owned by the guest `nix-daemon`.
  Containers see `/nix/store` read-only and build through the daemon.
- **Promotion**: copying paths from a session store into the base store, with
  explicit trust. Promotion is how a physical-node build becomes available to
  other containers.

See [the architecture](../internals/architecture.md) for the store tradeoffs.

## Disk image

A **disk image** is a bootable NixOS raw disk image (GPT, EFI/UKI) containing
the guest supervisor, `nix-daemon`, bwrap, and OpenCode. Swing boots it as a
virtual node with an ephemeral qcow2 overlay, no NIC, and a virtio-serial
control channel.

A disk image is not a container image. It contains a kernel and bootloader.

## Container image

Swing does **not** support OCI container images yet. The current container
filesystem is the host rootfs or an optional Nix-built **rootfs closure** bound
at `/`. OCI support would be a separate image acquisition and unpacking
subsystem.

## Expose a server (ingress route)

To **expose a server**, create an **ingress route** for one container HTTP
port. The route gets a generated `app-<label>.swing.localhost` hostname. The
host proxy:

- routes by `Host`
- requires a one-time token exchange for a host-only `HttpOnly` cookie
- strips that cookie before forwarding to the container
- sanitizes the container's `Set-Cookie` headers
- checks `Origin` and cross-site fetch metadata
- streams SSE responses
- tunnels WebSocket upgrades

Ingress routes are loopback-only and currently HTTP, not HTTPS. The UI panel is
still pending; the API exists.

## Model access (egress proxy)

**Model access** uses a host-side **egress proxy**. Today that proxy is
specifically the **model egress proxy**: the container's OpenCode points at
`127.0.0.1:18080`, and the host forwards only model chat requests to OpenCode
Go, injecting the API key, session header, and user agent.

This is not general internet egress or an egress filtering policy. Virtual
nodes have no NIC; the model proxy is the only outbound path currently provided.

## Agent

The **agent** is OpenCode 2.4.1 running inside a virtual-node container. The
**Agent** button is available only for virtual-node containers; it starts the
harness and the host-side model access proxy. The container sees a dummy local
endpoint; the real key stays on the host.

## Control plane

The Swing server binds to `127.0.0.1` and prints a URL containing an access
token. The token is exchanged for an `HttpOnly; SameSite=Strict` cookie. The
control plane validates `Host` and `Origin`, sets security headers, and keeps
the audit event stream local.

## Lifecycle

- Containers are created, used, and destroyed explicitly.
- A virtual node's overlay disk is ephemeral.
- Killing Swing tears down its nodes and containers; there is no reattach in the
  current prototype.
- A single-instance lock prevents two servers from sharing the runtime
  directory.

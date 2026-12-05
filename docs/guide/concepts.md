# Concepts

## Node

A **node** is where containers run. Swing has two node kinds:

- **Physical node**: the local machine. Containers run directly on the host.
  This is the default `host` node.
- **Virtual node**: a Swing-managed virtual machine. Containers run inside it,
  behind the hypervisor boundary.

Remote physical nodes are planned but not implemented. A node's kind is the
primary isolation boundary; a container does not carry a separate isolation
setting.

## Container

A **container** is an isolated Linux environment with its own workspace and
processes. It runs as an unprivileged user, has private process and network
namespaces, resource limits, and a read-only view of the host toolchain. The
workspace is the only persistent project path.

Swing containers are long-lived development sandboxes, not OCI/Docker process
containers. They do not have an OCI entrypoint or a container image.

## Workspace

The **workspace** is the writable project directory for a container. It is
available at `/workspace`. A physical-node container has a host-side workspace
under the data directory; a virtual-node container has one inside the VM.
Workspaces are per-container, and containers cannot see one another's
workspaces.

Containers also have temporary writable runtime space. That space is discarded
when the container is destroyed. Physical-node containers additionally get a
writable per-container package session; virtual nodes use the VM's shared store.

## Store

Swing manages its own Nix store; the host does not need Nix installed.

- **Base store**: the shared, read-only package store.
- **Session store**: a per-container writable layer used on physical nodes.
  Builds and package changes stay in the session and do not touch the base.
- **Virtual-node store**: the VM's shared package store. Containers see it
  read-only and build through the VM.
- **Promotion**: making a package from a physical-node session available to
  other containers. Promotion is an explicit trust decision.

For the storage mechanics and tradeoffs, see the
[architecture](../internals/architecture.md).

## Disk image

A **disk image** is a bootable NixOS image that starts a virtual node. It
contains the runtime and tools needed inside that node. Swing boots it with an ephemeral disk, so
changes inside the virtual node do not persist after it is destroyed.

A disk image is not a container image. It contains a kernel and bootloader.

## Container image

Swing does **not** support OCI container images yet. Containers use the host
filesystem or an optional Nix-built root filesystem. OCI support would be a
separate image acquisition and unpacking subsystem.

## Expose a server

To **expose a server**, create an exposed server for one container HTTP port.
Swing gives it a local `app-<label>.swing.localhost` hostname and protects it
with a local authentication exchange.

- The browser authenticates once and keeps a host-only `HttpOnly` cookie.
- The container does not receive the Swing authentication cookie.
- The exposed server is local-only and currently HTTP, not HTTPS.
- SSE and WebSocket connections work through the exposed server.

The UI panel is still pending; the API exists. The
[design vocabulary](../design/vocabulary.md) maps this user-facing term to the
implementation term.

## Model access

**Model access** lets an agent use the host's configured model key without
putting that key in the container. Today Swing supports only the model API:
virtual nodes have no general internet access, and this is not a general
outbound gateway.

The container sees a local endpoint; the host forwards model requests and
injects the real key.

## Agent

The **agent** is OpenCode running inside a virtual-node container. The **Agent**
button is available only for virtual-node containers; it starts the agent and
the host-side model access path.

## Control plane

Swing's local web server prints a URL containing an access token. Opening the
URL exchanges the token for a host-only `HttpOnly` cookie. The server binds to
loopback, validates the `Host` and `Origin`, and keeps the session cookie out of
JavaScript.

## Lifecycle

- Containers and nodes are created and destroyed explicitly.
- A virtual node uses an ephemeral disk; its data disappears when destroyed.
- Quitting Swing tears down its nodes and containers; the current prototype does
  not support reattach.
- Only one Swing instance can use a given data directory at a time.

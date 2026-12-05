# Swing guide

This guide is for people using Swing to run a project or an agent in a
disposable environment. It does not describe Swing's internal implementation;
see [`../internals/`](../internals/README.md) for that.

## What Swing gives you

- A **physical node**: containers running directly on your machine's kernel.
  Useful for semi-trusted development, local inference, and bootstrapping.
  This is not an adversarial security boundary.
- A **virtual node**: an isolated virtual machine with no network interface. Containers
  inside it are separated from the host by the hypervisor boundary.
- Per-container **workspaces**, a managed **Nix store**, an interactive
  terminal, a file browser, and optional **exposed HTTP servers** (API only
  today).
- An **agent** path that runs OpenCode in a virtual-node container while the
  model API key stays on the host.

For adversarial projects or agents, use a virtual node. A physical-node
container is not an adversarial security boundary.

## Guide contents

- [Quickstart](quickstart.md) — build, run, bootstrap, and create your first
  environment.
- [Concepts](concepts.md) — nodes, containers, workspaces, stores, disk images,
  exposed servers, model access, and the agent.
- [Disk usage and cleanup](disk-usage.md) — where space goes and how to reset
  the data directory.

## Before you start

The current prototype is built and run from source. You need:

- Linux with unprivileged user namespaces and `bubblewrap` 0.8 or newer.
- A kernel with unprivileged user namespace support (6.1+ recommended).
- `/dev/kvm` only if you want virtual nodes.
- Rust stable, plus Node and pnpm for the web UI.

Some distributions restrict unprivileged user namespaces. Swing fails the
container operation rather than silently running a weaker sandbox.

## Safety notes

- `--unsafe-direct` runs containers without the sandbox. It is for CI and
  environments that cannot create namespaces. It is not a sandbox.
- Physical-node containers have read-only access to the host toolchain and
  `/etc`, optional unrestricted networking, and selected devices such as
  `/dev/kvm`. Their per-container Nix session is writable; the workspace is the
  only persistent project path. Use a virtual node for untrusted code, agents,
  or dependencies.
- The model API key never enters a container. Host-side model access keeps it
  out of the container and injects it into model requests.
- Swing's local server binds to loopback and authenticates with a startup
  token. The token becomes an `HttpOnly` cookie and is not placed in JavaScript
  storage.

## Related documentation

- [Architecture](../internals/architecture.md)
- [Testing and development](../../README.md#test)
- [UI design process](../design/README.md)

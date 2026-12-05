# Quickstart

This walks through the current prototype from source to a working agent or
exposed server. The UI is still evolving; where a control is not exposed yet,
the API equivalent is noted.

## 1. Check prerequisites

```sh
bwrap --ro-bind / / --unshare-all true && echo "bwrap ok"
```

You also need Rust stable, Node, pnpm, and `/dev/kvm` for virtual nodes.
Unprivileged user namespaces must be enabled.

## 2. Build

Install the web dependencies once:

```sh
pnpm --dir web install --frozen-lockfile
```

Then a normal Cargo build also builds the runtime binaries and web assets:

```sh
cargo build
```

Use `SWING_SKIP_ASSETS=1` to skip the runtime and web builds, or
`SWING_SKIP_GUEST_BUILD=1` / `SWING_SKIP_WEB_BUILD=1` to skip one.

## 3. Run Swing

```sh
cargo run -- --port 0 --open
```

Open the printed URL. It contains an access token; Swing exchanges it
for an `HttpOnly` cookie and redirects so the token is not left in the address
bar. The server binds only to `127.0.0.1`, but the URL uses `swing.localhost`
so the cookie is isolated from other local servers.

The API examples below assume you have the authenticated `swing_session`
cookie. With `curl`, copy it from the browser or pass
`-H 'Cookie: swing_session=<token>'`; the cookie value is the startup token.

Data defaults to `$XDG_DATA_HOME/swing`. Override it with `--data-dir` or
`SWING_DATA_DIR`.

## 4. Bootstrap the store

In the UI, click **Bootstrap store**. Swing downloads and verifies its pinned
Nix tarball, then creates the managed store used by containers.

API equivalent:

```sh
curl -X POST \
  -H 'Cookie: swing_session=<token>' \
  http://swing.localhost:<port>/api/bootstrap
```

The API requires the session cookie obtained by opening the printed URL.

## 5. Create a physical-node container

Select the **host** node, enter a name, and click **Create container**. You can
then use the terminal, command runner, and file browser.

Physical-node containers share the host kernel. They are appropriate for
semi-trusted development, local inference, and bootstrapping — not for
adversarial code.

## 6. Build a disk image and boot a virtual node

1. Click **Build disk image**. The first build takes several minutes and a few
   GB.
2. When it completes, click **Boot virtual node**.
3. Create a container on the new virtual node.

A virtual node is an isolated virtual machine with no network interface.
Containers inside it sit behind the hypervisor boundary.

## 7. Run the agent

Set the host-side model key before starting Swing:

```sh
OPENCODE_API_KEY=... target/debug/swing --port 0 --open
```

Create a container on a virtual node, select it, and click **Agent**. The
container runs OpenCode and uses host-side model access; the real API key never
enters the container.

## 8. Expose an HTTP server

Exposing a server currently has an API but no UI panel. Start an HTTP server
inside a container, then expose it. The API path uses `ingress` for an
exposed server:

```sh
curl -X POST \
  -H 'Cookie: swing_session=<token>' \
  -H "content-type: application/json" \
  -d '{"port":3000}' \
  http://swing.localhost:<port>/api/containers/<container-id>/ingress
```

The response contains a local hostname and a one-time URL. Opening it
authenticates the browser and redirects to the app. SSE and WebSocket
connections work through the exposed server.

## 9. Clean up

Destroy containers and virtual nodes from the UI. Destroying a node stops its
virtual machine and removes its ephemeral disk; destroying a container stops it
and removes its runtime state. Physical workspaces, built disk images, and the
Nix store are not automatically garbage-collected in the current prototype.

See [Disk usage and cleanup](disk-usage.md) for where space goes, how to inspect
it, and how to reset the data directory.

## Next

- [Concepts](concepts.md) for the vocabulary.
- [Architecture](../internals/architecture.md) for how the pieces fit together.

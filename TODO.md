# Swing TODO

Next work, pending cleanups, and longer-term direction. Design details live in
[DESIGN.md](DESIGN.md); completed milestones live in DESIGN.md §11.

## Alpha readiness

- [x] Validate `Host` and browser `Origin` on HTTP requests, including
      WebSocket upgrades, and add baseline security response headers.
- [x] Start the inference proxy only when the user clicks **Agent**, not for
      every VM container at creation time.
- [x] Share in-container HTTP servers as subdomains under `swing.localhost`.
      Random `app-<label>.swing.localhost` hosts are registered per container
      port, authenticated with a host-only `HttpOnly` cookie, and forwarded
      over `ConnectTcp`.
- [x] Stream SSE responses and tunnel WebSocket upgrades through the shared
      app proxy. Plain responses stay buffered under the existing size cap;
      event streams and upgraded connections keep the tunnel open until the
      client or app disconnects.
- [ ] Complete a UI review and cleanup before alpha.
      Include live logs/progress for long-running jobs (image build, VM boot,
      agent startup, store bootstrap) instead of a single status string.

Workspaces are per-container. The agent is expected to have write access to its
own container workspace; it does not get a shared VM or host workspace.

## Prototype 2 — agent harness

Put `@xterm/xterm` in the web app and connect it to `opencode --standalone`
running inside a container, with a host-side proxy injecting the API key. The
harness lives in the container, so its capabilities match the code it runs.

### P2.0 — PTY and xterm (implemented)

- [x] Add a shared `FrameReader` in `swing-core`: buffered partial frames plus
      an explicit EOF-vs-retry-on-zero-read mode. Replace the supervisor's
      virtio-serial `Framer` with it.
- [x] Add a shared server-side handshake helper; use it from the executor, the
      supervisor stream loop, and the virtio-serial loop.
- [x] Extend `ExecRequest` with `pty` and an initial terminal size.
- [x] Executor: allocate a PTY, split stdin/stdout, handle `StreamData::Stdin`,
      terminal resize, and `Reset` (kill the command/PTY).
- [x] Supervisor: forward host → executor `Data` and `Reset` frames for active
      exec streams. Today only executor → host is forwarded.
- [x] Add a WebSocket exec endpoint and an xterm pane in the web app.
- [x] Test interactive `bash` and `top` in both the host tier and the VM tier.
- [x] Red-team check: container commands cannot see or inherit the control fd,
      and no control socket exists on disk.

Remaining P2.0 follow-up: rebuild the guest image before booting an existing
place; the image carries the matching supervisor and executor.

### P2.1 — minimal harness (implemented)

- [x] Pin nixpkgs to `b6018f87da91d19d0ab4cf979885689b469cdd41`.
- [x] Pin opencode 2.4.1 and install it in the guest image.
- [x] Start `opencode --standalone` over the existing PTY from the web app.

### P2.2 — model proxy and credentials

Provider decision: **OpenCode Go**, model `opencode-go/deepseek-v4.1-flash`.

- Endpoint: `https://opencode.ai/inference/go/openai/v1`
  (OpenAI-compatible chat completions).
- Auth: `Authorization: Bearer <Go API key>`; source it from a host env var,
  not from the container.
- Required routing header: `x-opencode-session` with a stable per-conversation
  ID. Missing it returns `400 MissingSessionID`.
- Preserve SSE streaming and the `reasoning_content` field.
- Send an identifying `User-Agent`, for example
  `swing/0.1.0 (+https://github.com/crlfe/swing)`, rather than a generic SDK
  or HTTP-library name.

- [x] Listener/token primitive: loopback TCP listeners, host-claimed tokens,
      bounded pending connections, and bidirectional `StreamData::Raw` streams.
- [x] Host model proxy over accepted streams, with key/session/user-agent
      injection and SSE passthrough.
- [x] Container OpenCode provider config pointing at the local listener.
- [x] End-to-end prompt test through the VM with `deepseek-v4.1-flash`.
- [ ] Approval model: RPC shape, which actions require approval, and how diffs
      and commands are surfaced to the user.
- Workspace mode: live share versus copy-and-diff for adversarial agents.
- Transcript and budget ownership: what the proxy records, where it lives, and
  what the harness can see.

## Pending cleanups

Deferred from the codebase review; none block P2.0.

- [ ] Collapse the duplicated request dispatch loops (executor, supervisor
      stream, supervisor serial) into one generic serve loop. Do this after the
      PTY/stdin stream semantics exist so the shared shape is informed by them.
- [ ] Extract the smoke-test boilerplate into `scripts/lib.sh`; do it after P2
      adds another script that can shape the shared interface.
- [ ] Remove `ContainerSpec.tier`. The place tier is authoritative and the
      server overwrites the client-supplied value; `ContainerInfo.tier` stays.
- [ ] Add a `Layout::for_place` helper returning `HostSession | GuestStore` to
      make the store-selection logic explicit and avoid repeated bootstrap
      scans.
- [ ] Add an `expect_response` helper in the HTTP layer to collapse repeated
      "unexpected response" matches.
- [ ] Decide whether `Event::StoreWrite`, `Event::ContainerState`, and
      `Event::ContainerExited` are still planned; emit them or delete them.
- [ ] Decide whether wire-level credit flow control is needed. If not, remove
      `CREDIT_WINDOW` and `Kind::WindowUpdate` and the DESIGN.md reservation.
- [x] Pin the nixpkgs revision used by image builds and cache the source in the
      base store so repeat builds work offline.
- [ ] Consider removing the supervisor's `--socket` debug mode once the
      inherited-fd and serial transports cover all supported places.

## Host-tier sanitization

Host containers deliberately keep the hardware access needed for local
inference. Fingerprinting is accepted there, but containers that do not need
that access should expose less of the host.

- [ ] Design the level of host-container sanitization. Keep the CPU, memory,
      and device access needed for local inference (including `/dev/kvm` where
      appropriate), while narrowing `/proc`, `/etc`, device, and network views
      for containers that do not need them. See DESIGN.md §4.

## v1

Promotion gates (build → test → human approval → signed); tier policy
enforcement; SSH places; macOS/Windows container tier via their native Linux
guest APIs; egress filtering; developing Swing inside a Swing VM; SQLite and
persistence; release packaging, signing, and updates; workspace modes.

## post-v1

Multi-agent topologies; GPU inference as a first-class container-tier workload;
CI/fleet integration; attestation and provenance for promoted paths; warm pools
and suspend/resume; alternative hypervisors if QEMU's attack surface becomes the
constraint.

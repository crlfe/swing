# Swing documentation

Swing runs untrusted project code and LLM agents in disposable, hermetic
environments: QEMU virtual nodes with bwrap containers inside, plus a
lower-security physical-node mode for semi-trusted work.

This directory is organized by audience:

| Path | Audience | Contents |
| --- | --- | --- |
| [`guide/`](guide/README.md) | Users | Install, run, and operate Swing. |
| [`design/`](design/README.md) | Product, design, frontend | User research, journeys, flows, and UI decisions. |
| [`internals/`](internals/README.md) | Contributors | Architecture, protocol, sandboxing, store, and security. |

## Where to start

- New to Swing: [`guide/quickstart.md`](guide/quickstart.md).
- Need the vocabulary: [`guide/concepts.md`](guide/concepts.md).
- Looking for the architecture: [`internals/architecture.md`](internals/architecture.md).
- Doing a UI review: [`design/README.md`](design/README.md).

## Status

Swing is a prototype. The HTTP API and wire protocol are not yet stable. The
current source of truth for behavior is the code and the architecture document;
the guide describes the intended user workflow.

The root [README.md](../README.md) remains the landing page, build instructions,
and test overview.

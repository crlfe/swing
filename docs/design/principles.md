# Design principles

These are working principles for the Swing UI. They are meant to be used in
critiques, not treated as immutable laws.

## 1. Show the boundary

Users should always understand whether they are working on:

- the physical node or a virtual node
- a semi-trusted or adversarial environment
- a container with host access or one behind the VM boundary

Isolation is the product. Do not hide it behind a generic “environment” label.

## 2. Use one consistent vocabulary

Use the working terms in [vocabulary.md](vocabulary.md). In the primary UI,
prefer:

- “node” when choosing where to run
- “container” for the sandbox
- “disk image” for the bootable image
- “expose a server” for shared HTTP; keep “ingress route” for advanced views
- “model access” for the model path; keep “egress proxy” for internals

Avoid making users learn protocol or storage terms to complete a task. Internal
names belong in the internals documentation and advanced views. The terms are
provisional, so validate them with users before treating them as fixed.

## 3. Long operations are honest

Building a disk image, booting a virtual node, bootstrapping the store, and
starting an agent can take minutes. The UI must show:

- what is running
- elapsed time or a meaningful phase
- progress or recent log output
- whether it is safe to leave the page
- what to do when it fails

A static spinner with no logs is not enough for the long jobs.

## 4. Recovery is part of the flow

Errors should be persistent, copyable, and actionable. Show the failing
operation, the relevant log tail, and the next step. Do not clear an error
because a polling refresh succeeded.

## 5. Destructive actions are explicit

Destroying a container or a virtual node should name the target and the
consequence. Prefer reversible or confirmable actions over silent cleanup.
Show what will be lost: workspace, running processes, and ephemeral overlay.

## 6. Terminal-first, not terminal-only

The terminal is central for developers and agents, but common tasks should be
visible without memorizing commands:

- create a container
- open the file browser
- expose a port
- start the agent
- inspect recent events

Advanced users can still reach the terminal and API.

## 7. Progressive disclosure

The default view should answer “what do I do next?” Advanced details — store
paths, session-store mechanics, protocol versions, environment variables — can
live in expandable sections, advanced panels, or the internals docs.

## 8. Local and predictable

Swing is a local control plane. Do not imply cloud behavior, remote persistence,
or background work that does not exist. Make it clear when data is ephemeral,
when a VM is destroyed, and when a key stays on the host.

## 9. Accessible by default

Keyboard navigation, visible focus, readable contrast, meaningful labels, and
non-color-only status indicators are part of the baseline, not a later polish
phase.

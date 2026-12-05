# Users

These are working profiles, not fictional personas. They describe the contexts
the current product must support and the questions to validate in research.
The working terms used below are in [vocabulary.md](vocabulary.md).

## 1. Developer running a project

**Context:** has a repository that needs a clean, reproducible environment. May
be evaluating untrusted dependencies or running a build that should not touch the
host.

**Goals:**
- get from clone to a working shell quickly
- know which environment they are in
- keep the workspace while experimenting
- make builds reproducible and offline-capable
- clean up without leaving processes or disk images behind

**Questions:**
- Do they understand physical versus virtual nodes?
- Do they know what “bootstrap the store” means, and why it is needed?
- Can they recover from a failed build or boot?
- Do they trust that their project files are confined to the workspace?

## 2. Developer using an agent

**Context:** wants an LLM agent to inspect and modify a repository inside a
sandbox, with the model key kept away from the agent.

**Goals:**
- start an agent in the right container
- watch the terminal and know when it is working
- keep the agent's changes in a workspace they can inspect
- understand what the agent can reach
- stop the agent and the model proxy cleanly

**Questions:**
- Is “Agent” discoverable and clearly scoped to a container?
- Does the UI expose the model-access path without exposing the key?
- Can the user tell the difference between the agent, the container, and the
  model access proxy?
- What happens when the model key is missing or a request fails?

## 3. Security-conscious operator

**Context:** decides whether a workload is safe to run and which boundary it
needs. May be the same person as the developer, wearing a different hat.

**Goals:**
- see the isolation boundary before running untrusted code
- know what a physical-node container can access
- know that a virtual node has no NIC
- understand ingress authentication and what outbound access exists
- inspect the audit/event stream

**Questions:**
- Is the physical/virtual distinction visible at the point of creation?
- Are warnings specific and actionable?
- Is it obvious that `--unsafe-direct` is not a sandbox?
- Can they tell whether a shared server is authenticated?

## 4. Maintainer or contributor

**Context:** works on Swing itself, not on a project inside it.

**Goals:**
- understand the architecture and invariants
- build and test without QEMU when possible
- run the VM and ingress smoke tests
- change terminology or APIs without leaving stale docs

**Questions:**
- Is the guide separate from the internals?
- Are design decisions recorded?
- Are test commands and environment variables documented?
- Is the current status of the prototype clear?

## Open research questions

- Which term do users reach for: “node,” “environment,” “sandbox,” or
  “container”?
- Do users understand why a disk image is needed before a virtual node?
- What level of build/boot progress is enough to feel confident?
- Do users expect exposed servers to be public, LAN-visible, or loopback-only?
- How much of the Nix store model does a user need to see?

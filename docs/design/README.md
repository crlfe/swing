# UI and product design

This directory holds the product/UI design process: who the users are, what
they are trying to do, how the current experience fails, the flows we prototype,
and the decisions we make.

It is not user documentation and not implementation architecture.

- User documentation: [`../guide/`](../guide/README.md)
- Architecture and protocol: [`../internals/`](../internals/README.md)

## Design process

Swing uses a lightweight five-step loop. Keep the user/design discussion and
the engineering review separate; park technical constraints instead of letting
them frame the problem.

1. **Frame** — write the user, goal, scenario, and success criteria in user
   language. No API or component terms.
2. **Observe** — walk through the current UI with real tasks:
   task-based sessions, think-aloud notes, heuristic review, and an accessibility
   pass.
3. **Diverge** — sketch journeys, flows, and wireframes at low fidelity. Put all
   UI states on the table: empty, loading, long-running, error, recovery, and
   destructive.
4. **Critique** — separate the design critique from the engineering review.
   Park technical constraints rather than letting them frame the problem.
5. **Decide and verify** — record the decision, implement, then test the same
   tasks again.

## Artifacts

| Artifact | Purpose |
| --- | --- |
| [`principles.md`](principles.md) | Product/UI principles used in critiques. |
| [`vocabulary.md`](vocabulary.md) | Working product terms and terms still to validate. |
| [`users.md`](users.md) | User profiles, context, and needs. |
| [`jobs.md`](jobs.md) | Jobs-to-be-done and the story-map backbone. |
| [`research/`](research/README.md) | Session notes, observations, and findings. |
| [`artifacts/`](artifacts/README.md) | Wireframes, prototypes, screenshots, recordings. |
| [`decisions/`](decisions/README.md) | Decision records with context and consequences. |
| `journeys/`, `flows/` | Create the directory when the first journey or flow is drafted. |

Large binary artifacts should live under `artifacts/` and use Git LFS if they
grow. Markdown remains the canonical record.

## Cadence

For a small team, one cycle per meaningful UI change is enough:

- 30–45 minutes: frame the task and inspect the current flow.
- 3–5 short task-based sessions with target users or dogfooding developers.
- One low-fidelity prototype review.
- One implementation review against the agreed tasks and states.

The decision owner records the outcome in `decisions/` using the template
there; the facilitator keeps the technical parking lot separate from the user
discussion.

## Current focus

The alpha UI review should cover:

- first run, authentication, and store bootstrap
- creating and switching between physical and virtual nodes
- disk-image build progress and failure recovery
- creating a container and finding the terminal, files, and agent
- exposing a server and opening its ingress route
- long-running jobs, errors, empty states, and destructive actions

The underlying tasks are listed in [`jobs.md`](jobs.md).

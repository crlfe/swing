# Research

This directory holds task-based observations, not feature requests.

## Session format

Use one Markdown file per session in this directory:

```text
YYYY-MM-DD-<topic>.md
```

Suggested fields:

```markdown
# Session: <topic>

- Date:
- Participant role:
- Build/commit:
- Tasks:
- Node: physical / virtual / both

## Observations

- Where did the participant hesitate?
- What did they expect to happen?
- What did they try first?
- What did they read or ignore?

## Quotes

> Keep quotes short and anonymized.

## Findings

- What worked:
- What failed:
- What should be tested next:

## Follow-ups

- Design change:
- Open question:
```

## Rules

- Give participants tasks, not instructions about which control to use.
- Do not explain the UI during the task; note confusion instead.
- Separate observations from interpretations.
- Record the exact words participants use for nodes, containers, disk images,
  exposed servers, and model access. Compare them with
  [vocabulary.md](../vocabulary.md).
- Do not put personal names or sensitive repository content in session notes.
- Link screenshots or recordings from `../artifacts/` rather than embedding
  large binaries.

## Synthesis

Keep a running `findings.md` in this directory when several sessions point at
the same problem. Findings should name the task, the observed friction, and the
evidence, not just “the UI is confusing.”

# Vocabulary

Working product vocabulary for the UI, guide, and design work. These terms are
provisional: validate them in research and update this table before changing
labels elsewhere.

Two rules:

- Use one term for one concept.
- Name the thing the user acts on. Keep implementation terms for advanced
  views and the internals documentation.

| Concept | Default term | Notes |
| --- | --- | --- |
| Where containers run | **node** | Qualify as **physical node** or **virtual node** when the boundary matters. `host` is the stable ID for the local physical node; the UI labels it **Host**. |
| The sandbox | **container** | “Sandbox” describes the implementation; do not use it as the name of the security boundary. |
| Persistent project files | **workspace** | Avoid “volume”, “mount”, and “home” in primary labels. |
| Bootable VM artifact | **disk image** | “Image” alone is ambiguous; **container image** is a separate, unsupported concept. |
| Shared HTTP server | **expose a server** | The action is “expose a server”; **ingress route** is the internal name for the resulting route and can appear in advanced views. |
| Model path | **model access** | **Egress proxy** is the implementation term; avoid “egress” in primary UI labels. |
| Managed packages | **Nix store** / **store** | Base, session, and guest stores are advanced/internals terms. |

## Umbrella language

“Environment” is acceptable in prose for the combination of a node, container,
and workspace. Do not use it as a UI label or as a synonym for either “node” or
“container”.

## Terms to validate

Research should still answer:

- Do users reach for “node”, “environment”, “sandbox”, or “container”?
- Is “disk image” understandable before a virtual node is booted?
- Does “expose a server” make the local, authenticated nature of ingress clear?
- Does “model access” explain the host-side key path without saying “egress”?

# MCP manual authoring

Write for an LLM explaining ChaOS to an operator. Assume technical vocabulary.
Lead with behavior, defaults, prerequisites and exceptions. Keep exact commands,
failure signals and recovery steps. Omit introductions, repeated tool schemas,
generic definitions, implementation history and redundant examples.

`chaos://man` returns a sorted JSON array of URI strings. Read a URI for its
Markdown body. Use `chaos://man/chaos-storage.7` for cross-references; list
each target once. The renderer also converts relative manual links to URIs.
These pages document behavior, not live state.

Add `<name>.<section>.md` here (ASCII alphanumerics, `_`, `-`; section 1–9).
Start with exactly two nonempty single-line TOML fields, then Markdown:

```md
+++
title = "Terminal appearance"
summary = "Terminal colors and message styles."
+++

## Configuration
```

The build embeds top-level pages only. Frontmatter and a leading H1 are
omitted from reads. Rebuild and restart ChaOS after changes.

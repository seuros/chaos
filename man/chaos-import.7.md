+++
title = "chaos-import(7)"
summary = "Import another agent's sessions and memories as the operator over chaos serve."
+++

# chaos-import(7)

## NAME

chaos-import - bring another agent's history into chaos

## DESCRIPTION

An importer (for Claude Code: `privateer`) reads another agent's files and
sends them in one neutral format, `chaos-import/v1`. Chaos maps that onto the
journal and Recall itself, so importers never touch storage. The tools are
served by `chaos serve --mcp` at `/mcp`, only when serve has an operator
token, like chaos-trust(7).

| Tool                    | Does                                                        |
|-------------------------|-------------------------------------------------------------|
| `import_capabilities`   | the format this chaos speaks, its batch and memory limits   |
| `import_session_status` | whether a session exists and the next item index it expects |
| `import_session_append` | append a batch at `start_index`; index 0 creates the session |
| `import_memory`         | store a memory in the Recall scope of the project at `cwd`  |

- Every call carries `format`. Any other format is refused; an importer stops
  when `import_capabilities` is missing or names another format.
- A batch must start where the session ends. Anything else is refused with the
  index to resume from, so retries never duplicate history.
- Imported sessions have source `imported` and appear in `chaos resume`. A
  session with a `parent` is that session's subagent.
- `import_memory` needs PostgreSQL and a Recall model already cached by a
  session, and takes up to `max_memory_bytes` (64 KiB). A memory goes to the
  project bound to exactly its `cwd`, never an enclosing one. An unbound
  directory is registered in `workspace` and bound to this installation
  (chaos-planning(7)); without `workspace` it is refused, and the home
  directory or anything above it is never registered. Storing the same `id`
  again replaces the memory.
- Refusals are invalid-argument errors, so they never trip the tool's
  circuit breaker.

## SEE ALSO

chaos-httpd(8), chaos-trust(7), chaos-planning(7)

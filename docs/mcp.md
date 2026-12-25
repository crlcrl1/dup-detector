# MCP server

`dup-detector` runs as a long-running [MCP](https://modelcontextprotocol.io)
server over stdio:

```bash
dup-detector mcp
```

Register the release binary with your MCP client. Example configuration:

```json
{
  "mcpServers": {
    "dup-detector": {
      "command": "/absolute/path/to/dup-detector",
      "args": ["mcp"]
    }
  }
}
```

The server keeps bounded in-memory indexes per `(workspace, scope)` (capped by
count and total memory budget, with idle TTL eviction so background memory is
reclaimed automatically) and refreshes them incrementally by file mtime/size.
Every tool requires `workspace`: the absolute path to the agent's current
working directory (**not** a subdirectory). `$HOME`, `/`, and system/daemon
directories are rejected as `workspace`, and no cache files are ever created for
`$HOME`, `/`, hidden dot-directories, or system/daemon directories. Each root
merges its `dup-detector.toml` (searching upwards from `scope`/`workspace`) with
the user-level config. `scope` is optional and restricted to `workspace` and its
subdirectories: a `scope` outside `workspace` is rejected, and no cache or index
directories are ever created inside a subdirectory. Parsed token streams are
cached per source file, named by a hash of the `workspace`-relative path
(validated by mtime, size and a text hash), so new processes only reparse
changed files and indexing different scopes of one workspace reuses the same
entries instead of duplicating them. The cache always lives at `workspace` — in
`.dup-detector/` there by default; `cache_location = "user-cache"` moves it
under the platform user cache directory instead (see
[Configuration](configuration.md)). Use `reindex` to clear a workspace's cache,
and add `.dup-detector/` to `.gitignore` if you keep the default location and
don't want it tracked. All logs go to stderr so the stdio protocol stays clean.

## Tools

| Tool                     | Purpose                               | Parameters                                                                                                  |
| ------------------------ | ------------------------------------- | ----------------------------------------------------------------------------------------------------------- |
| `find_clones`            | Project-wide duplicated code          | `workspace`, `scope?`, `min_lines?`, `min_occurrences?`, `max_groups?`, `types?`, `parameterize_literals?` |
| `find_clones_in_file`    | Clones involving a given file         | `workspace`, `file`, `scope?`, `min_lines?`, `min_occurrences?`, `max_groups?`, `types?`, `parameterize_literals?` |
| `find_clones_for_region` | "Is the code I'm writing duplicated?" | `workspace`, `file`, `start_line`, `end_line`, `scope?`, `min_lines?`, `max_groups?`, `types?`, `parameterize_literals?` |
| `reindex`                | Drop all in-memory indexes for `workspace` and clear its on-disk cache (rebuilt on next scan) | `workspace` |

- `workspace` is **required** and must be the absolute path to the agent's current working directory — never a subdirectory.
- `scope` defaults to `workspace`; it may be relative to `workspace` or absolute, and must stay inside `workspace`.
- `types` accepts `"type-1"`, `"type-2"`.
- `parameterize_literals` defaults to `true`; pass `false` to require exact literals.
- `find_clones_for_region` defaults `min_lines` to `min(config.min_lines, line span of the queried
  region)` and parses the file on the fly if it is not indexed yet. `file` may be relative to `scope`
  or `workspace` (or absolute) and must resolve to a path inside `scope`; paths escaping it (e.g. via
  `..`) are rejected.

## Response shape

```json
{
  "files_scanned": 42,
  "groups": [
    {
      "token_count": 124,
      "clone_type": "type-2",
      "occurrences": [
        { "path": "src/a.rs", "start_line": 10, "end_line": 32 },
        { "path": "src/b.rs", "start_line": 4, "end_line": 26 }
      ]
    }
  ]
}
```

Responses are token-efficient: paths, line ranges, size and clone type, with no
source excerpts.

## Suggested global instruction for coding agents

Agents only benefit from the tools if they are told to use them. Add a block
like the one below to your agent's global instructions (e.g. `AGENTS.md` or
`CLAUDE.md`) so it reaches for dup-detector at the right moments:

```markdown
## Duplicate code detection (dup-detector MCP)

The `dup-detector` MCP server is available (tools `find_clones`,
`find_clones_in_file`, `find_clones_for_region`, `reindex`). Call it
proactively — don't wait to be asked:

- After adding or refactoring a substantial chunk of code, check the touched
  region with `find_clones_for_region` and tell the user about any duplication,
  suggesting what to extract.
- When asked to find duplicated code, assess refactoring opportunities, or
  clean up redundancy, scan the project with `find_clones` first.
- Before extracting a shared helper, use `find_clones` to locate every matching
  or near-matching implementation.
- If results look stale after a large batch of changes, call `reindex` first.

Always pass your current working directory (workspace root, never a
subdirectory) as `workspace`; use `scope` when narrowing a scan to a
subdirectory so the cache stays at `workspace`.

Responses only contain paths and line ranges (no source excerpts); open the
files yourself when you need the code.
```

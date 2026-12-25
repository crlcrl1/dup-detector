# Configuration and CLI

## Configuration files (`dup-detector.toml`)

The same file name is read from two levels and merged key by key:

- **User-level**: `~/.config/dup-detector/dup-detector.toml` on Linux (or
  `$XDG_CONFIG_HOME/dup-detector/dup-detector.toml` when `XDG_CONFIG_HOME` is
  set), `~/Library/Application
  Support/dup-detector/dup-detector.toml` on macOS and
  `%APPDATA%\dup-detector\dup-detector.toml` on Windows. It applies to every
  project on the machine.
- **Project-level**: put a `dup-detector.toml` at the project root. It is read
  at startup by searching upwards from the scanned path for `scan`, and from each
  requested `scope`/`workspace` root for the MCP server, so scanning a
  subdirectory still finds the project config.

Keys present in the project-level file win; the remaining keys fall back to the
user-level file and then to the built-in defaults. The `mcp` and `lsp` servers
watch both files and reload them when they change, rebuilding the affected
index. Command-line flags and MCP tool parameters override both files. Every key
is optional.

```toml
# ~/.config/dup-detector/dup-detector.toml  (or <project>/dup-detector.toml)
min_lines = 7
min_occurrences = 2
max_bucket = 32          # larger seed buckets are refined by longer spans; generic windows are dropped
seed_window = 8          # seed window length in tokens
max_groups = 100         # omit / comment out for no limit
parameterize_literals = true
languages = ["rust", "python", "javascript", "typescript", "tsx", "c", "cpp", "html"]
no_ignore = false         # also scan files excluded by .gitignore/.ignore rules
include_hidden = false    # also scan dot-directories like .github (off by default)
max_file_bytes = 2097152   # skip files larger than 2 MiB
filter_boilerplate = true  # drop clones that are pure declarations without logic
cache_location = "project" # "project" (.dup-detector/ at the root) or "user-cache"
```

| Key                     | Default | Meaning                                                            |
| ----------------------- | ------- | ------------------------------------------------------------------ |
| `min_lines`             | `7`     | Minimum line count for a clone group                               |
| `min_occurrences`       | `2`     | Minimum occurrences per group                                      |
| `max_bucket`            | `32`    | Seed buckets larger than this are refined by longer spans: generic windows are dropped, code copied more than this many times is still reported |
| `seed_window`           | `8`     | Seed window length in tokens                                       |
| `max_groups`            | none    | Maximum number of groups to report                                 |
| `parameterize_literals` | `true`  | Treat consistently renamed literals as equal                       |
| `languages`             | all registered | Restrict scanning to these languages; omit to scan every registered language (built-in + plugins) |
| `no_ignore`             | `false` | Also scan files excluded by `.gitignore`/`.ignore` rules           |
| `include_hidden`        | `false` | Also scan hidden (dot) directories, e.g. `.github`                 |
| `max_file_bytes`        | `2097152` | Files larger than this are skipped (bounds parse memory)         |
| `filter_boilerplate`    | `true`  | Drop clone groups that are pure declarations without logic markers |
| `cache_location`        | `project` | Where parsed token caches live: `project` or `user-cache`          |

`cache_location = "project"` keeps one entry per source file in `<project
root>/.dup-detector/`. `"user-cache"` stores them under the platform user cache
directory instead — `~/.cache/dup-detector/<hash of the root>` on Linux,
`~/Library/Caches/dup-detector/<hash>` on macOS, `%LOCALAPPDATA%\dup-detector\<hash>`
on Windows — which keeps the project tree clean. The `reindex` tool clears both
locations, so switching the setting never leaves stale entries behind. This is
usually set in the user-level file, but a project-level value overrides it.
For the MCP server the cache root is always the requested `workspace`: the
`scope` parameter never changes where the cache lives. The `scan` CLI and the
LSP server use the scanned/workspace root as usual. No on-disk cache is ever
created for `$HOME`, `/`, hidden dot-directories, or system/daemon directories. Cache entries additionally
record a fingerprint of the grammar (kind names, ABI version, plugin kind
overrides), so upgrading a grammar or changing a plugin manifest invalidates
stale tokens even when the source file itself is unchanged.

## Grammar plugins

Besides the built-in languages (rust, python, javascript, typescript, tsx, c,
cpp, html), any tree-sitter grammar can be added at runtime — no recompiling. The
fastest way is one command:

```bash
dup-detector install go            # tree-sitter/tree-sitter-go from GitHub
dup-detector install org/repo      # any other grammar repository
dup-detector install go -e golang  # extra file extensions, if needed
dup-detector install go --force    # overwrite an existing plugin
```

`install` clones the repository (shallow), reads the file extensions from the
grammar's `tree-sitter.json` (or takes them from `-e/--extension`), compiles
`src/parser.c` (+ `src/scanner.c` when present) with the system C compiler and
writes the manifest. It needs `git` and a C compiler (`cc`, overridable via the
`CC` environment variable). Verify with `dup-detector languages`, or run
`dup-detector doctor` to check the toolchain and re-validate every installed
plugin (exits non-zero when something is missing or broken).

A plugin can also be installed by hand: it is a directory inside the
user-level grammars directory (`~/.config/dup-detector/grammars` on Linux,
`~/Library/Application Support/dup-detector/grammars` on macOS,
`%APPDATA%\dup-detector\grammars` on Windows) containing one shared library
(`*.so` / `*.dll` / `*.dylib`) that exports the grammar's
`tree_sitter_<name>` symbol, plus a `grammar.toml` manifest:

```toml
name = "go"                    # optional, defaults to the directory name
extensions = ["go"]            # required
library = "tree-sitter-go.so"  # optional when the directory holds exactly one
symbol = "tree_sitter_go"      # optional, defaults to tree_sitter_<name>
identifier_kinds = [...]       # optional additive classification overrides
literal_kinds = [...]
unit_kinds = [...]
container_kinds = [...]
```

Classification is derived from tree-sitter node kind names with built-in
heuristics (kinds like `identifier`, `string`, `block`, `*_statement`), which
most grammars match out of the box; the `*_kinds` lists extend them when a
grammar names its nodes differently. After adding a plugin, `dup-detector
languages` lists it and the `languages` config key / `--lang` flag accept its
name. A broken plugin is logged and skipped — it never affects built-in
languages or other plugins. Grammar plugins are native code loaded into the
process: only install them from sources you trust.

Unknown keys and unknown language names are reported as errors. Degenerate values
(`0` for `min_lines`, `min_occurrences`, `max_bucket`, `seed_window` or `max_file_bytes`,
or `max_file_bytes` above 4 GiB) are rejected too. Hidden directories are skipped by
default, matching ripgrep. A missing `dup-detector.toml` is fine and simply uses the
defaults.

## CLI

```bash
# scan a path (defaults to the current directory)
dup-detector scan <path>

# restrict languages and tune thresholds
dup-detector scan <path> --lang rust --lang python --min-lines 7 --min-occurrences 2 --max-groups 50

# JSON output (for tooling)
dup-detector scan <path> --json

# require exact literals instead of allowing consistent literal renames
dup-detector scan <path> --no-parameterize-literals

# also scan files excluded by .gitignore
dup-detector scan <path> --no-ignore

# raise the size limit for very large generated files
dup-detector scan <path> --max-file-bytes 8388608

# only report clones involving one file (fast path for editor and agent hooks)
dup-detector scan <path> --json --file src/lib.rs

# check unsaved or proposed content for a file, read from stdin
dup-detector scan <path> --json --file src/lib.rs --stdin < proposed.rs

# check several proposed files at once (e.g. a patch or a move); excluded files leave the index
echo '{"files":[{"path":"src/new.rs","text":"..."}],"exclude":["src/old.rs"]}' | dup-detector scan <path> --json --stdin-json

# remove the project's on-disk token cache (both project and user-cache locations)
dup-detector clean <path>
```

Scan options:

| Flag                      | Default | Description                                  |
| ------------------------- | ------- | -------------------------------------------- |
| `--min-lines <N>`         | `7`     | Minimum line count for a clone group         |
| `--min-occurrences <N>`   | `2`     | Minimum occurrences per group                |
| `--max-groups <N>`        | none    | Maximum number of groups to report           |
| `--no-parameterize-literals` | off  | Require exact literals                       |
| `--lang <LANG>`           | all     | Restrict to a language (repeatable)          |
| `--no-ignore`             | off     | Also scan files excluded by `.gitignore`/`.ignore` |
| `--max-file-bytes <N>`    | `2097152` | Skip files larger than `N` bytes                 |
| `--json`                  | off     | Print results as JSON                        |
| `--file <PATH>`           | none    | Only report groups involving this file (repeatable; it need not exist yet with `--stdin`) |
| `--stdin`                 | off     | Read the contents of the single `--file` from stdin; nothing is written to disk or the cache |
| `--stdin-json`            | off     | Read `{"files": [{"path", "text"}], "exclude": [path]}` from stdin: check those contents in place of the files on disk and leave the excluded files out |

See [MCP server](mcp.md) for the `mcp` subcommand and [Editor integration](lsp.md)
for the `lsp` subcommand.

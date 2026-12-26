# CONTRACT: CLI Interface

## Global Flags
- `--root <dir>`: Repository root (default: current directory).
- `--path <path-or-glob>...` accepts repeated flags or multiple relative
  paths and globs, including shell brace expansion. Both `--path a --path b`
  and `--path a b` work. For `blast-radius`, put the flag before the command
  or after `<file_path> [symbol]`. You can also use `--path=<val>` or `--` to
  keep positional arguments separate. Existing paths with glob characters
  (such as SvelteKit or Next.js `[id]` routes) match literally.
  `blast-radius` indexes only the selected scope. `dead` and `similar` index
  the full repository before filtering results so callers and duplicate
  helpers outside the scope remain visible.

  A path or target file inside a nested Git checkout below `--root` selects
  that checkout's graph, `.kagami.toml`, `.deadcode-allowlist`, and cache.
  Paths are rebased to the selected checkout. A `.git` file marks a boundary,
  as in linked worktrees and submodules. A `.git` directory needs `HEAD` and
  either both `objects` and `refs` directories or a `commondir` file. An
  empty `.git` directory leaves the surrounding checkout in control.

  Targets spanning distinct roots produce a non-zero exit with deduplicated
  root mappings and a `kagami --root <path> ...` command for each root.
  For `blast-radius` only the target file's checkout gets a command.
- `--no-cache`: Bypass externalized zstd-compressed binary caches (`cache.bin`, `manifest.bin`, `graph.bin`, `ir_sig.bin`, `ir_manifest.bin`).
- `--cache-dir <dir>`: Override the external cache base directory (default: `$KAGAMI_CACHE_DIR`, `$XDG_CACHE_HOME/kagami`, or `$HOME/.cache/kagami`). Per-file extracts are shared across git worktrees under the same `git-common-dir`; working trees are never written to.
- `--scip <path>`: Repeatable path to SCIP index files (`.scip` protobuf or `.scip.json`) to overlay compiler-exact edges (`Confidence::Exact`).
- `--format <md|json>`: Output format (command-specific default: `md`). Markdown locations render `file:start-end` for multiline symbols and `file:line` for single-line symbols; JSON output includes `span: { start_line, end_line }` (`span_a`/`span_b` for `similar`).

## Commands

### 1. `kagami blast-radius <file_path> [symbol]`
Returns the resolved symbol (or Markdown document/section), its direct references, and transitive relationships across languages.
- `<file_path>`: Path relative to `--root` (or absolute path inside `--root`).
- `[symbol]`: Symbol name, `Type.Method`, or `Type::method`. Optional: for Markdown files (`.md`/`.markdown`), defaults to `<doc>` (and also accepts `#slug` or heading text); for code files, omitting `[symbol]` (or passing `<file>`) runs file-level blast radius across all top-level/defined symbols in the file.
- `--depth <N>`: Max traversal hops (default: `3`; `0` = unbounded).
- `--direction <callers|callees|both>`: Traversal direction (default: `both`).
- `--no-cross-lang`: Disable cross-language bridge traversal (also excludes `md <-> code` edges when querying code).
- `--include-env`: Include `EnvKey` bridge edges.
- `--no-tests`: Exclude test files/functions from results.
- `--no-docs`: Exclude Markdown (`md`) documents and sections from results.
- `--limit <N>`: Max rows in Markdown output (default: `100`; `0` = unlimited). JSON output always includes all impacts.
- `--format <md|json>`: Output format (default: `md`).
- **Exit codes**: `0` on success, `2` if file or symbol not found (includes up to 10 candidate symbols defined in the file when the file is indexed).

For example, if Rust embeds a JavaScript file with
`concat!("prefix", include_str!("utils.js"))`, run
`kagami blast-radius src/utils.js --direction callers` to find the
enclosing Rust items. The JSON report marks each owner with
`edge_kind: "imports"`, `confidence: "exact"`, and
`via_bridge: "FileRef:src/utils.js"`. A symbol query in that file shows
the same file dependency. In the other direction, the file itself is the
callee. The include alone gives no evidence of calls to its functions.

This works for `include!`, `include_str!`, and `include_bytes!` with one
plain or raw string literal. Use forward slashes and a path relative to
the Rust source file. Both files must be indexed within the selected
scope. For code targets, the include must belong to an indexed Rust item.
For example, an anonymous `const _` produces no caller. Computed paths,
escapes, and arbitrary binary assets are skipped.
Kagami matches macro names syntactically without expanding them.
Embedded Markdown still links to the document and can keep it live.

When `--path` filters files and the effective analysis root is a Git
checkout root, `blast-radius` uses shared per-file extracts. It leaves
the checkout's `cache.bin` and graph snapshot untouched, even with `--scip`.
If the analysis root is a subdirectory without its own `.git` or is
outside Git, scoped queries reuse extracts in `cache.bin`. Selecting an
entire nested checkout still allows snapshot reuse.

Go calls through inline interface assertions appear as heuristic
`interface_call` edges. These show possible callers, not proof of
liveness. For `dead`, both the caller and the receiver must be live.

### 2. `kagami dead`
Returns symbols with no reachable call site (and, for Markdown docs, orphaned documents, broken links/anchors, and stale code references).

With `--explain <FILE> <SYMBOL>`, inspect one symbol using the same
whole-project reachability analysis. Use an exact name, a qualified
name such as `Type::method` or `Type.Method`, or a Markdown `<doc>`,
`#slug` or heading. File paths use the same checkout selection as
`blast-radius`. Missing and ambiguous targets exit 2 with a diagnostic on
stderr. A successful explanation exits 0 for each of the outcomes below.

- **Live** shows one deterministic proof from a root. Roots include
  entrypoints, allowlisted symbols, generated code, virtual symbols and
  tests under `--scope all`. References include the source location,
  confidence and any cross-language bridge. Synthetic steps identify
  Go build-tag siblings, Markdown document/section propagation and the
  live receiver and interface required by an implementation.
- **Dead** gives `unreferenced` or `unreachable_cluster` and the
  confidence of the finding. An unreachable dynamic candidate and its
  unreachable dependencies are `Heuristic`, even when the dependency
  itself has no dynamic callers in the source. Check the upstream
  entrypoint before removing an entire cluster.
- **Excluded** identifies production-scope tests or the rule that hides
  an unreachable symbol. Report filters do not remove paths to live
  symbols. The proof is complete regardless of `--limit`.

JSON includes `target`, `scope` and `status` (`live`, `dead` or `excluded`).
Live explanations list `steps` in dependency order. Each contains a
`symbol` and a `via` value. Root steps include a `reason`. The `from`,
`receiver` and `interface` fields refer to earlier steps, numbered from 1.
Edge steps include `edge_kind`, `file`, `line`, `confidence`, `cross_lang`
and `via_bridge`. Dead and excluded explanations include `reason`. Dead
explanations also include `confidence`.

The following options apply to `dead`.

- `--scope <prod|all>`: `prod` excludes test callers from keeping production code alive (default: `prod`); `all` treats tests as live roots.
- `--lang <go,rust,ts,js,svelte,just,sh,md,php,swift>`: Restrict reported symbols to selected languages (passing `md` auto-enables `--kinds docs` when `--kinds` is omitted).
- `--allowlist <path>`: Allowlist file (auto-detects `.deadcode-allowlist` at the effective repo root if present; when re-rooted to a nested worktree or submodule, an explicit relative `--allowlist` that exists under the original `--root` takes precedence before falling back to the nested root).
- `--no-clusters` hides `unreachable_cluster` findings. An explanation for
  such a symbol reports `excluded` with reason `no_clusters`.
- `--min-confidence <heuristic|resolved|exact>` defaults to `heuristic`.
  Use `resolved` to exclude dynamic candidates and their unreachable
  dependencies. Use `exact` for exact findings, such as broken Markdown
  links and anchors.
- `--kinds <callables|types|docs|code|all>`: Symbol kinds to report (default: `code`, reporting both `callables` and `types` while excluding Markdown docs; `callables` reports functions, methods, recipes, and components; `types` reports types, structs, interfaces, enums, traits, consts, and vars; `docs` reports orphaned Markdown `Document`s (`unreferenced`/`unreachable_cluster`), `broken_link`/`broken_anchor`, and `stale_ref` findings; `all` reports all categories).
- `--format <md|json>`: Output format (default: `md`).

### 3. `kagami similar`
Returns a JSON array or Markdown table of structurally similar functions/recipes, duplicated Markdown sections/documents, and duplicated fenced code blocks.
- `--lang <go,rust,ts,js,svelte,just,sh,md,php,swift>`: Restrict compared units to selected languages (default: all indexed languages, including Markdown).
- `--no-docs`: Exclude Markdown prose sections and fenced code blocks from similarity comparison.
- `--no-tests`: Exclude test functions and `.kagami.toml` `test_paths` files from similarity comparison.
- `--min-similarity <0.0-1.0>`: Minimum similarity score (default: `0.85`).
- `--min-nodes <N>`: Minimum canonical IR node count per function (or mapped minimum normalized token/shingle count for Markdown units; default: `12`).
- `--cross-lang`: Compare functions across different languages and compare Markdown fenced code blocks against real source code (default: `false`, intra-language and `md <-> md` only).
- `--strict-literals`: Preserve exact literal values instead of type-class / volatile-literal (`<VER>`, `<DATE>`, `<URL>`, `<NUM>`) bucketing (default: `false`).
- `--limit <N>`: Max pairs to output (default: `100`).
- `--format <md|json>`: Output format (default: `md`).

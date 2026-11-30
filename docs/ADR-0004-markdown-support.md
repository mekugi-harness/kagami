# ADR-0004: Deterministic Markdown Support (`blast-radius`, `dead`, `similar`)

## Status
Accepted

## Context
Polyglot repositories contain substantial operational and architectural knowledge in Markdown (`.md`, `.markdown`): `README.md` guides, ADRs, specs, contracts, runbooks, and agent/skill definitions (`AGENTS.md`, `CLAUDE.md`, `SKILL.md`). Today `kagami` indexes code, Svelte templates, `justfile` recipes, shell scripts, and JSON Schemas, leaving Markdown invisible to impact analysis, dead-artifact detection, and duplication detection.

However, Markdown is **descriptive prose + structured links + embedded code snippets**, not executable code. Treating Markdown identically to an imperative language causes severe failure modes:
- A stale README mentioning a deleted or unused function would falsely keep dead code alive.
- Free-prose word matching against code identifiers would generate false-positive hairballs.
- Forcing English prose into control-flow `IrNode` trees or heavily weighting heading skeletons would flood `similar` with noise (e.g. matching every ADR template to every other ADR).

## Decision

### 1. Dialect, Parser, and Graph Representation
1. **File discovery (`walker.rs`)**: Map `.md` and `.markdown` to `Language::Markdown` (`"md"`). Target **CommonMark + GFM** (tables, strikethrough, tasklists, footnotes) plus **YAML frontmatter** (no `.mdx` or Obsidian `[[wikilinks]]`).
2. **Parser (`lang/markdown.rs`)**: Use `pulldown-cmark` (pure Rust, spec-compliant CommonMark/GFM + `ENABLE_YAML_STYLE_METADATA_BLOCKS`, exact byte-offset spans via `into_offset_iter()`, automatic resolution of reference-style links `[text][id]`).
3. **Symbol granularity (`model.rs`)**:
   - `SymbolKind::Document` — one per Markdown file (`name = "<doc>"`, `qualified_name = rel_path`, `span = 1..=total_lines`).
   - `SymbolKind::Section` — one per heading (`#`..`######`), spanning from the heading line to the line before the next heading of equal or higher level (or EOF). `name` is the GitHub-compatible anchor slug (lowercased, punctuation stripped, spaces to `-`, duplicates suffixed `-1`, `-2`, …); `qualified_name` is `rel_path#slug`.
   - Declarations inside fenced code blocks are **never** registered as repository symbols in `by_lang_name` / `by_pkg_name`, preventing documentation snippets from shadowing real code or polluting `dead`.
4. **Edge kinds (`model.rs`)**:
   - `EdgeKind::DocLink` — Markdown → Markdown link (`Document` or `Section`).
   - `EdgeKind::DocRef` — Markdown → Code symbol or file anchor.
   - `EdgeKind::Imports` (existing) — Code → Markdown embeds and imports.
5. **Incremental cache (`cache.rs`)**: Store Markdown symbols, refs, bridges, `doc_units`, and `unresolved_doc_links` in `FileExtract` and bump `PARSER_VERSION`.

---

### 2. Deterministic Cross-Artifact Linking
All relationships between Markdown and other artifacts are derived strictly from **syntactic constructs** resolved against the repository index. Free prose outside links, frontmatter, backticks, and code fences is never matched against code symbols. Whenever a lookup remains ambiguous (cardinality > 1 after scoping), `kagami` **abstains** rather than emitting speculative edges.

#### Forward Linking (Markdown → Markdown / Code)
Rules apply in strict precedence order, attributed to the enclosing `Section` (or `Document` if before the first heading):

1. **Tier 1 — Explicit Markdown links (`Confidence::Exact`)**:
   - Inline links `[text](target)`, reference links `[text][id]` + `[id]: target`, and autolinks. Ignore external schemes (`http://`, `https://`, `mailto:`, `data:`). Strip query strings and resolve relative paths lexically from the Markdown file's directory.
   - `.md` without fragment → target `Document` (`DocLink`).
   - `.md#slug` → exact matching `Section` slug (`DocLink`).
   - Code file with `#L<start>` or `#L<start>-L<end>` → innermost `Symbol` enclosing `<start>` (falling back to the file anchor if outside any symbol) (`DocRef`).
   - Code file without line fragment → file-level anchor (see File Anchor Rule below) (`DocRef`).
2. **Tier 2 — YAML frontmatter & HTML directives (`Confidence::Exact`)**:
   - Configurable frontmatter keys (default: `covers`, `files`, `symbols`, `related`, `supersedes`) and explicit HTML directives (`<!-- kagami:ref <path>[::Symbol|#slug] -->`).
   - Resolved deterministically against `known_files`, `by_file_name`, or `Section` slugs (`DocLink` / `DocRef`).
3. **Tier 3 — Inline backtick code spans (`` `...` ``)**:
   - Evaluated in order:
     a. **Path / `path:line` / `path::Symbol`**: exact repo-relative match in `known_files` (`Exact` if symbol/line matched, `Resolved` for file-only); basename/suffix match (e.g. `` `walker.rs` ``) **only** if cardinality == 1 across the repository (`Resolved`).
     b. **Qualified symbol** (`Type::method`, `Type.Method`, `pkg.Func`): lookup in `by_lang_qname`; link if cardinality == 1 (`Resolved`) or narrowed to 1 by a file/directory already linked in the same `Section`/`Document` (`Resolved`).
     c. **Code-shaped bare identifier**: must pass a syntactic gate (contains `_`, `CamelCase`, or trailing `()`; rejects plain lowercase single words like `main`, `run`, `test`, `json`, `md`, `true`). Resolved **section-scoped first** against symbols in files explicitly referenced in the same `Section` or `Document` (`Resolved`); otherwise global lookup **only if cardinality == 1 across the entire repository** (`Heuristic`). Abstain if >1 candidates remain.
4. **Tier 4 — Cross-language virtual bridges (ADR-0002)**:
   - In inline code or fenced blocks, emit `BridgeHint` with `role: BridgeRole::Consumer`:
     - Wire RPC literals matching `looks_like_wire_method` → `WireContract` (`Resolved`).
     - CLI/recipe/script invocations (`just <recipe>`, `./scripts/...`) → `ExecTarget` (`Resolved`).
     - Environment variables (`ALL_CAPS_WITH_UNDERSCORE`) → `EnvKey` (`Heuristic`, gated by `--include-env`).
5. **Tier 5 — Fenced code blocks**:
   - Skip blocks whose info string carries an ignore tag (default: `ignore`, `pseudo`, `text`; configurable via `[markdown].ignore_fence_tags`).
   - `sh` / `bash` / `just`: delegate to `bash::extract` with `owner_symbol_id = enclosing_section_id` and exact line offset, emitting `ExecTarget` and `EnvKey` consumer bridges.
   - `rust` / `go` / `ts` / `js`: parse in **reference-only mode**—collect imports, qualified calls, type references, and wire RPC literals against real repository symbols, ignoring snippet-local bindings, emitting `DocRef` / `WireRpc` edges (`Resolved` for imports/qualified refs, `Heuristic` for unique globals).

#### File Anchor Rule (No Sibling Fan-Out)
File-only code references (e.g. `[blast.rs](src/graph/blast.rs)` without `#L...` or symbol name) attach to a **file-level anchor** rather than fanning out edges to every symbol in the file. When `blast-radius` queries any symbol inside `src/graph/blast.rs`, file-level `DocRef`s targeting that file are surfaced at hop 1 tagged `via_bridge: Some("FileRef:src/graph/blast.rs")` without traversing back into sibling symbols of `src/graph/blast.rs`.

#### Reverse Linking (Code → Markdown, `EdgeKind::Imports`)
Existing language frontends emit deterministic `Imports` edges targeting the resolved Markdown `Document`:
- **Rust**: `include_str!("...md")`, `include_bytes!("...md")`, `#[doc = include_str!("...md")]` (`Exact`).
- **Go**: `//go:embed ...md` directives (`Exact`).
- **TS / JS / Svelte**: `import ... from './*.md'` (stripping bundler query suffixes like `?raw`) (`Exact`).
- **Bash / Justfile**: literal `.md` file path arguments matching a discovered repo file (`Resolved`).

---

### 3. Separate Subcommand Semantics

#### A. `kagami blast-radius`
- **Code → Markdown**: Querying a code symbol surfaces referencing Markdown `Section`s under `--direction callers` (and `both`) via `DocRef`, `CliExec`, `WireRpc`, and `FileRef:<path>`, plus upstream Markdown docs linked via `DocLink`. Because `blast.rs` keeps incoming (`caller`) and outgoing (`callee`) BFS strictly separate, hub docs like `README.md` never bounce traversal back out into unrelated code symbols.
- **Markdown → Everything**: Querying a Markdown file makes `<symbol>` optional (defaulting to `<doc>`, or accepting `#slug` or heading text).
  - `callers`: other docs linking to this doc/section (`DocLink`) and code embedding/importing it (`Imports`).
  - `callees`: code symbols, files, recipes, wire contracts, and doc sections referenced by this doc/section.
  - Querying `<doc>` unions refs across all sections in the document; querying `#slug` stays scoped to that section and its subsections.
- **Filtering**: Markdown impacts are included by default. Add `--no-docs` to exclude `Language::Markdown` nodes; `--no-cross-lang` continues to exclude `md <-> code` edges when querying code.

#### B. `kagami dead`
- **Non-Interference Invariant**: During code reachability mark-and-sweep, `analyze_dead` **must ignore** `EdgeKind::DocRef` and any `WireRpc`, `CliExec`, or `EnvRef` edge whose source symbol has `lang == Language::Markdown`. Stale documentation never keeps dead code alive. Conversely, `EdgeKind::Imports` from live code to a Markdown `Document` **does** keep that document live.
- **Kind selection**: Add `DeadKinds::Docs` (`--kinds callables|types|docs|all`, default remains `callables` for full backwards compatibility). Passing `--lang md` automatically selects `DeadKinds::Docs` when `--kinds` is not explicitly provided.
- **Live document roots (`is_entrypoint = true`)**:
  - Repository root files: `README.md`, `CONTRIBUTING.md`, `CHANGELOG.md`, `SECURITY.md`, `CODE_OF_CONDUCT.md`, `LICENSE.md`, `AGENTS.md`, `CLAUDE.md`.
  - Conventions: `.github/**/*.md`, `**/SKILL.md`, `**/AGENTS.md`, `**/CLAUDE.md`, package-root `README.md` (alongside `Cargo.toml`, `go.mod`, `package.json`, `pyproject.toml`, `setup.py`), `docs/README.md`, `docs/index.md`.
  - User-configured `[markdown].roots` globs in `.kagami.toml` and `.deadcode-allowlist` entries.
- **Reported Markdown pathologies**:
  1. **Orphaned documents (`unreferenced`, `unreachable_cluster`)**: Reachability over `Document` nodes via `DocLink` and Code→Markdown `Imports`. Reported at `Document` granularity only (sections inherit liveness from their parent `Document`).
  2. **Broken links & anchors (`broken_link`, `broken_anchor`, `Confidence::Exact`)**: Relative Markdown links to missing files, missing `#slug` anchors, out-of-range `#L<n>` lines, or missing explicit frontmatter/directive symbol targets.
  3. **Stale code references (`stale_ref`, `Confidence::Resolved` / `Heuristic`)**: A **live** Markdown section whose `DocRef` or `CliExec` resolves to a code symbol classified as dead.

#### C. `kagami similar`
- **CLI & defaults**: Add `--lang <langs>` and `--no-docs` to `kagami similar`. Markdown is **included by default** (opt-out via `--no-docs` or `--lang ...`).
- **Track 1 — Prose & Section Similarity (`md <-> md`)**:
  - Reuses the two-stage engine (`BLAKE3` exact buckets + 64-hash/16-band MinHash LSH + weighted multiset Dice).
  - **Units**: `Section` own body text plus `Document` (for headingless files). Apply whole-document containment deduplication: if two documents match `>= min_similarity`, suppress redundant child-section pairs between those same two documents.
  - **Deterministic canonicalization (`DocUnit`)**: Strip formatting/presentation noise (line wraps, ATX vs Setext headings, bullet styles, emphasis markers, reference vs inline link syntax, frontmatter, HTML comments), apply Unicode NFKC + ASCII lowercasing. Under default mode (`strict_literals = false`), bucket volatile literals (`v1.2.3` → `<VER>`, ISO dates → `<DATE>`, URLs → `<URL>`, numbers → `<NUM>`) while preserving inline-code identifiers; `--strict-literals` retains exact tokens.
  - **Feature weighting**: ~85% lexical word $k$-shingles ($k = 4$) + inline-code token bigrams, ~15% block-structure bigrams (`Heading(level)`, `List`, `Table(cols)`, `CodeBlock(lang)`). Low structural weight prevents shared templates (e.g. ADR skeletons) from producing false matches.
  - **Size threshold**: Filter small boilerplate sections via `--min-nodes` mapped to minimum normalized shingle/token count.
  - **Match kinds**: `exact-md` (`1.0`, identical canonical prose hash) and `near-md` (weighted Dice).
- **Track 2 — Fenced Code Block IR Similarity**:
  - Lower supported fenced code blocks (`bash`, `just`, `go`, `rust`, `ts`, `js`) into `IrFunc` (tagged as doc-embedded, `name = "<section>#fence[i]"`).
  - Compared `md <-> md` by default (detecting copy-pasted scripts/examples across docs) and `md <-> code` when `--cross-lang` is passed (detecting drifted/duplicated snippets vs real code/recipes).
  - **Match kinds**: `exact-doc-ir` and `near-doc-ir`.

---

### 4. Configuration (`.kagami.toml`)
```toml
[markdown]
roots = ["README.md", "docs/README.md", "docs/index.md"]
frontmatter_ref_keys = ["covers", "files", "symbols", "related", "supersedes"]
ignore_fence_tags = ["ignore", "pseudo", "text"]
```

## Consequences
- Every link between Markdown and code is deterministic, line-accurate, and confidence-tagged, with zero external models or fuzzy prose guessing.
- `blast-radius` immediately surfaces affected docs/ADRs/specs/skills when modifying code, and lets authors trace what a doc depends on.
- `dead` preserves zero-regression precision for code while adding orphan-doc, broken-link, and stale-doc-reference detection.
- `similar` detects both duplicated prose sections and duplicated/drifted code snippets without template false positives.
- Adding `pulldown-cmark` introduces one pure-Rust dependency with minimal compile-time overhead.

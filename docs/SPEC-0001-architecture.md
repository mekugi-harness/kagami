# SPEC-0001: kagami Architecture Specification

## 1. Pipeline Overview
1. **Discovery (`walker.rs`) & In-Memory Sources (`graph/mod.rs`)**: Walks repository root using `ignore::WalkBuilder`, respecting `.gitignore`, `.ignore`, and skipping known metadata directories (`.git`, `.svn`, `.hg`, `node_modules`, `target`, `vendor`, `.kagami`). Library consumers embedding `kagami` with `default-features = false` (omitting `cli`/`clap`) can alternatively construct graphs completely in memory via `CodeGraph::build_from_sources` (accepting `(rel_path, bytes)`, `Cargo.toml` contents, `MarkdownConfig`, optional virtual `known_paths`, cooperative `&AtomicBool` cancellation, and per-parse `parse_timeout_micros`) with zero filesystem reads or `.kagami/` writes.
2. **Incremental Cache (`cache.rs`)**: Computes `blake3` hash per file. Unchanged files reuse cached `FileExtract` (symbols, references, bridge annotations, canonical IR functions).
3. **Language Frontends (`lang/`)**:
   - `go.rs`: packages, functions, methods (receiver-qualified), types/structs/interfaces, calls, imports, `json:"..."` tags, RPC method strings, IR lowering.
   - `rust.rs`: modules, functions, impl methods, structs/enums/traits, calls, `use` imports, `#[serde(rename)]`, `#[test]`, RPC method strings, IR lowering.
   - `ts_js.rs`: functions, arrow-function bindings, classes/methods, interfaces/types, imports/exports, calls, RPC strings, IR lowering.
   - `php_swift.rs`: PHP namespaces, Swift modules and extensions, type/member declarations, calls, and canonical IR for both languages.
   - `svelte.rs`: splits `<script>` blocks to `ts_js.rs` with line remapping; extracts template component tags, event handlers, and runes.
   - `bash.rs`: shell functions, sourced files, external command invocations, env exports/reads, IR lowering.
   - `justfile.rs`: recipes, dependencies, aliases, variables, exported env vars; delegates recipe bodies to `bash.rs`.
   - `markdown.rs` *(ADR-0004)*: CommonMark/GFM + YAML frontmatter via `pulldown-cmark`; emits `Document` and `Section` symbols (GitHub anchor slugs), relative `DocLink`/`DocRef` links, frontmatter/directive refs, backtick path/symbol spans, `DocUnit` prose units, and delegates fenced code blocks to `bash.rs` (bridges) and `rust.rs`/`go.rs`/`ts_js.rs`/`php_swift.rs` (reference-only mode + IR lowering).
4. **Graph & Bridges (`graph/`)**:
   - Resolves intra-language references by file-local scope → package/module/import scope → global unique-name fallback (tagged `heuristic`). PHP and Swift instead resolve lexically qualified targets with explicit language-specific fallbacks; unknown dynamic receivers do not acquire global short-name edges.
   - Materializes `WireContract`, `ExecTarget`, and `EnvKey` bridge nodes linking symbols across languages.
   - Resolves Markdown `DocLink` / `DocRef` deterministically (exact link/frontmatter → section-scoped → unique global code-shaped ident; file-only code refs via file anchors without sibling fan-out) and Code → Markdown `Imports` (`include_str!`, `//go:embed`, TS/Svelte `.md` imports, shell/just `.md` args).
   - Rust literal includes of indexed code produce file anchors with
     `Imports` evidence in both graph representations. Blast traversal
     reports the owner as a caller and stops at the file in the callee
     direction. These anchors never mark individual symbols live.
5. **Analyzers**:
   - `blast.rs`: Bounded BFS over incoming/outgoing edges from target symbol(s) or Markdown documents/sections, grouping impacts by hop distance, language, edge kind, and confidence (includes Markdown by default; opt-out via `--no-docs`).
   - `dead.rs`: Root-seeded mark-and-sweep reachability across the unified graph (including cross-language bridges, while ignoring outgoing `Markdown` edges during code liveness so stale docs never keep dead code alive), separating `unreferenced` symbols from `unreachable_cluster` cycles, honoring `.deadcode-allowlist`, and supporting `--kinds docs` for orphaned documents, `broken_link`/`broken_anchor`, and `stale_ref` findings.
   - `ir/similar.rs`: Canonicalizes IR, indexes exact hashes + WL/CFG MinHash LSH, scores candidate pairs, and runs parallel Markdown prose (`DocUnit` lexical k-shingles + low-weight block structure with containment dedup) and fenced-code `IrFunc` similarity tracks, formatting JSON or Markdown tables.

## 2. Configuration (`.kagami.toml`, optional)
- `ignore`: additional glob patterns to exclude.
- `dead.allowlist`: path to allowlist file (defaults to `.deadcode-allowlist` if present).
- `dead.include_tests`: default scope (`prod` vs `all`).
- `bridges.wire_prefixes`: optional RPC namespace prefixes.
- `markdown.roots`: additional glob patterns treated as live Markdown document roots.
- `markdown.frontmatter_ref_keys`: YAML frontmatter keys parsed as deterministic path/symbol/doc references (default: `["covers", "files", "symbols", "related", "supersedes"]`).
- `markdown.ignore_fence_tags`: fenced code block info tags excluded from reference/IR extraction (default: `["ignore", "pseudo", "text"]`).

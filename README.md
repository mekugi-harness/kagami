# kagami

Polyglot static analysis CLI and Rust library for **cross-language blast
radius**, **dead-code reachability**, and **canonical-IR structural
similarity**.

Supports Go, Rust, JavaScript/TypeScript (including JSX/TSX), Svelte, PHP, Swift,
`justfile`, Bash/POSIX shell scripts, and Markdown (`.md`/`.markdown`).

PHP (`.php`, `.phtml`) and Swift (`.swift`) are parsed offline, including in
the in-memory library. PHP follows namespaced functions, imports, and calls
through known receiver types. Swift understands types, protocols, extensions,
and SwiftPM source/test modules. Both lower function bodies to the shared
similarity IR. Dynamic PHP calls and unknown receiver methods are not guessed;
Swift overload candidates are heuristic, not compiler type-checking.

## Installation

### Via Cargo (from Git)

```bash
cargo install --git https://github.com/mekugi-harness/kagami
```

### From a Local Checkout

```bash
just install        # or: cargo install --path .
```

### Prebuilt Binaries

Download release tarballs and SHA256 checksums for `x86_64-unknown-linux-gnu`,
`aarch64-unknown-linux-gnu`, and `aarch64-apple-darwin` from
[GitHub Releases](https://github.com/mekugi-harness/kagami/releases).

## Quickstart

### Blast Radius

Trace direct and transitive callers, callees, cross-language bridges, and
referencing Markdown documents for a symbol (or Markdown document/heading):

```bash
kagami blast-radius src/main.rs main
kagami blast-radius src/graph/blast.rs --direction callers
kagami blast-radius src/graph/blast.rs analyze_blast_radius --depth 2 --direction callers
kagami blast-radius src/main.rs main --no-tests --no-docs --format json
kagami blast-radius docs/CONTRACT-cli.md
kagami blast-radius docs/CONTRACT-cli.md '#commands'
```

### Dead-Code Reachability

Find unreferenced symbols, unreachable call cycles, and Markdown doc issues
(orphaned documents, broken links/anchors, and stale code references) via
root-seeded reachability:

```bash
kagami dead
kagami dead --scope all --lang rust,go
kagami dead --kinds types --min-confidence resolved
kagami dead --lang md                    # auto-enables --kinds docs
kagami dead --kinds all --no-clusters --format json
```

To check why a symbol is missing from the dead list, give its file and
exact name. For example, run this in the Kagami repository.

```bash
kagami dead --explain src/main.rs normalize_cli_args
```

The report traces `main` → `normalize_cli_args` and shows the call site
and confidence. For unreachable symbols, it gives the dead-code finding
or explains which filter hid it. Compare with `--scope all` to see whether
tests keep a symbol live. Use `--format json` for structured evidence.

### Structural Similarity

Find structurally equivalent or near-duplicate functions, recipes, Markdown
prose sections, and fenced code blocks via canonical IR lowering and
normalized text hashing:

```bash
kagami similar
kagami similar --min-similarity 0.85 --min-nodes 12
kagami similar --path src/changed.rs     # indexes full repo, focuses pairs
kagami similar --cross-lang --strict-literals --no-docs --format json
```

### Compiler-Exact SCIP Overlay

Pass one or more SCIP index files (`.scip` protobuf or `.scip.json`) with the
global `--scip` flag to overlay compiler-exact edges (`Confidence::Exact`):

```bash
kagami --scip index.scip blast-radius src/main.rs main
kagami --scip go.scip --scip rust.scip.json dead
```

### As a Rust Library

Depend on `kagami` with `default-features = false` to omit the `cli` (`clap`)
dependency and index in-memory sources (such as pinned git commits) without
filesystem reads or `.kagami/` cache writes:

```toml
kagami = { git = "https://github.com/mekugi-harness/kagami", default-features = false }
```

Use `CodeGraph::build_from_sources` with `SourceBuildOptions` (supporting
in-memory `Cargo.toml` manifests, `go.mod` files, `MarkdownConfig`, virtual
`known_paths`, `test_paths`, cooperative `&AtomicBool` cancellation, and
per-parse `parse_timeout_micros`). Run `analyze_blast_radius`, `analyze_dead`
(with `DeadOptions::exact_paths`), and `find_similar_all_cancellable` (with
`SimilarOptions::focus_paths`) against a shared `Arc<CodeGraph>`.

### Common Global Flags

- `--root <dir>`: Repository root (default: `.`).
- `--path <path-or-glob>`: Repeatable relative path or glob filter restricting
  reported results (or indexed scope for `blast-radius`). Literal paths with
  glob metacharacters (such as `[id]` routes) match literally when present;
  `dead` and `similar` index the full repository and post-filter results. When
  `--path` (or `blast-radius <file_path>`) targets a nested git worktree or
  submodule under `--root` (including gitignored worktrees or submodules under
  `vendor/` / `third_party/`), `kagami` automatically re-roots analysis,
  configuration, allowlists, and per-checkout cache to that worktree/submodule
  and rebases output paths relative to it. Combining targets across multiple
  git roots exits with an error.
- `--no-cache`: Bypass the externalized zstd-compressed incremental caches
  (`cache.bin`, `manifest.bin`, `graph.bin`, `ir_sig.bin`, `ir_manifest.bin`).
- `--cache-dir <dir>`: Override the external cache base directory (default:
  `$KAGAMI_CACHE_DIR`, `$XDG_CACHE_HOME/kagami`, or `$HOME/.cache/kagami`).
  Git worktrees sharing the same `git-common-dir` automatically share
  content-addressed per-file extract blobs without writing inside working trees.
- `--scip <path>`: Repeatable SCIP index file (`.scip` or `.scip.json`).
- `--format <md|json>`: Output format (default: `md`). Markdown locations use
  `file:start-end` for multiline symbols and `file:line` for single-line
  symbols; JSON output includes `span` (`span_a`/`span_b` for `similar`).

See [CLI Contract](docs/CONTRACT-cli.md) for the complete flag reference and
exit codes.

## Configuration

### `.kagami.toml`

Place a `.kagami.toml` file at your repository root (see
[`.kagami.toml.example`](.kagami.toml.example)):

```toml
ignore = [
  "vendor/**",
  "dist/**",
  "**/generated/**",
]
test_paths = ["**/fixtures/**"]

[dead]
allowlist = ".deadcode-allowlist"

[markdown]
roots = ["README.md", "docs/README.md", "docs/index.md"]
frontmatter_ref_keys = ["covers", "files", "symbols", "related", "supersedes"]
ignore_fence_tags = ["ignore", "pseudo", "text"]
```

### `.deadcode-allowlist`

`kagami dead` automatically loads `.deadcode-allowlist` at the repository root
(or the path configured via `[dead].allowlist` or `--allowlist <path>`). Each
non-empty, non-`#` line treats matching symbols as live roots:

```text
# Match by bare symbol name, qualified name, or relative_file:symbol_name
init_plugin
Server::health_check
src/hooks.rs:register_hooks
```

## Development Workflow

Requires Rust (stable, edition 2024) and optionally
[`just`](https://github.com/casey/just):

```bash
just check        # Require clean formatting, lint, and tests
just test         # Run unit and integration tests
just self-check   # Run kagami against its own repository
just lint         # Run cargo clippy --all-targets -- -D warnings
just fmt          # Format Rust sources
just release      # Build optimized release binary
```

See [CONTRIBUTING.md](CONTRIBUTING.md) for contribution guidelines.

## Documentation

- [Architecture Spec](docs/SPEC-0001-architecture.md)
- [CLI Contract](docs/CONTRACT-cli.md)
- [Canonical IR Contract](docs/CONTRACT-ir.md)
- [ADR-0001: Polyglot Graph & Indexing](docs/ADR-0001-polyglot-graph-and-indexing.md)
- [ADR-0002: Cross-Language Bridges](docs/ADR-0002-cross-language-bridges.md)
- [ADR-0003: Canonical IR & Similarity](docs/ADR-0003-canonical-ir-and-similarity.md)
- [ADR-0004: Deterministic Markdown Support](docs/ADR-0004-markdown-support.md)

## License

Licensed under the [MIT License](LICENSE).

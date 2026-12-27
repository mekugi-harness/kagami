use crate::ir::IrFunc;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Language {
    Go,
    Rust,
    TypeScript,
    JavaScript,
    Svelte,
    Just,
    Bash,
    JsonSchema,
    Markdown,
    Php,
    Swift,
}

impl Language {
    pub fn as_str(self) -> &'static str {
        match self {
            Language::Go => "go",
            Language::Rust => "rust",
            Language::TypeScript => "ts",
            Language::JavaScript => "js",
            Language::Svelte => "svelte",
            Language::Just => "just",
            Language::Bash => "sh",
            Language::JsonSchema => "json-schema",
            Language::Markdown => "md",
            Language::Php => "php",
            Language::Swift => "swift",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "go" => Some(Language::Go),
            "rs" | "rust" => Some(Language::Rust),
            "ts" | "tsx" | "typescript" => Some(Language::TypeScript),
            "js" | "jsx" | "mjs" | "cjs" | "javascript" => Some(Language::JavaScript),
            "svelte" => Some(Language::Svelte),
            "just" | "justfile" => Some(Language::Just),
            "sh" | "bash" | "shell" => Some(Language::Bash),
            "json" | "json-schema" => Some(Language::JsonSchema),
            "md" | "markdown" => Some(Language::Markdown),
            "php" => Some(Language::Php),
            "swift" => Some(Language::Swift),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SymbolKind {
    Function,
    Method,
    Type,
    Interface,
    Struct,
    Enum,
    Trait,
    Field,
    Variant,
    Const,
    Var,
    Recipe,
    Component,
    Script,
    WireContract,
    ExecTarget,
    EnvKey,
    Document,
    Section,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Visibility {
    Public,
    Internal,
    Private,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Span {
    pub start_line: usize,
    pub end_line: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Symbol {
    pub id: String,
    pub name: String,
    pub qualified_name: String,
    pub kind: SymbolKind,
    pub lang: Language,
    pub file: String,
    pub span: Span,
    pub visibility: Visibility,
    pub is_test: bool,
    pub is_entrypoint: bool,
    pub is_dynamic_candidate: bool,
    #[serde(default)]
    pub is_generated: bool,
    pub package_or_module: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EdgeKind {
    Calls,
    Imports,
    TypeRef,
    FieldRead,
    VariantConstruct,
    Implements,
    TemplateRef,
    WireRpc,
    CliExec,
    EnvRef,
    RecipeDep,
    DocLink,
    DocRef,
    /// Reverse liveness edge from an asserted concrete/generic type to a Go `var _`
    /// compile-time assertion. Traversed by dead-code reachability, ignored by blast-radius.
    AssertionLink,
    /// Possible call for blast radius. Dead analysis uses conditional dispatch instead.
    InterfaceCall,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Confidence {
    Heuristic,
    Resolved,
    Exact,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ReceiverStep {
    /// Starting named type in the caller file's scope (e.g. "Main", "pkg.Main", or "[]Item").
    Type(String),
    /// Method set of a Go interface literal used in a type assertion.
    GoInterface(Vec<(String, GoSignature)>),
    /// Starting function call or type conversion return value in the caller file's scope.
    Call {
        qualifier: Option<String>,
        name: String,
        result_index: usize,
    },
    /// Struct field (or embedded field) access on the current type.
    Field(String),
    /// Method call on the current type returning result at result_index.
    MethodCall { name: String, result_index: usize },
    /// Element access via indexing (x[i]) or range iteration on a slice/array/map.
    Elem,
    /// Tuple element projection (e.g. `let (a, b) = pair;` or `if let Some((_, setup)) = opt`).
    TupleElem(usize),
    /// Callback parameter type inferred from a callee's Fn/FnMut/FnOnce parameter signature.
    /// When used as the first step, resolves a free or scoped function call; when used after
    /// another step, resolves a method call on the current receiver type.
    ClosureParam {
        qualifier: Option<String>,
        name: String,
        arg_index: usize,
        param_index: usize,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RawRef {
    pub from_symbol_id: String,
    pub target_name: String,
    pub qualifier: Option<String>,
    pub kind: EdgeKind,
    pub line: usize,
    /// Optional structured receiver type/field chain for precise method resolution (Go).
    #[serde(default)]
    pub receiver_chain: Option<Vec<ReceiverStep>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BridgeHint {
    pub from_symbol_id: String,
    pub bridge_kind: BridgeKind,
    pub key: String,
    pub role: BridgeRole,
    pub line: usize,
    pub confidence: Confidence,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BridgeKind {
    WireContract,
    ExecTarget,
    EnvKey,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BridgeRole {
    Producer,
    Consumer,
    Both,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TraitImplInfo {
    pub type_name: String,
    pub trait_name: String,
    pub trait_path: String,
    #[serde(default)]
    pub trait_type_args: Vec<String>,
    pub method_ids: Vec<String>,
    pub is_test: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RustUseItem {
    /// Local binding name (or "*" for glob use).
    pub local_name: String,
    /// Target path (e.g. "force_terminate_process", "auth::connect", "crate::foo::bar").
    pub target_path: String,
    /// Inline module path where this `use` item was declared (empty for file root).
    #[serde(default)]
    pub mod_scope: String,
    #[serde(default)]
    pub is_pub: bool,
    #[serde(default)]
    pub is_test: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RustModPath {
    #[serde(default)]
    pub mod_scope: String,
    pub mod_name: String,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub is_test: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WailsBind {
    pub from_symbol_id: String,
    pub line: usize,
    pub receiver_chain: Vec<ReceiverStep>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct GoSignature {
    pub params: Vec<String>,
    pub results: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileExtract {
    pub file: String,
    pub lang: Language,
    pub blake3: String,
    pub package_or_module: String,
    #[serde(default)]
    pub is_test_file: bool,
    #[serde(default)]
    pub is_generated: bool,
    pub imports: Vec<String>,
    pub symbols: Vec<Symbol>,
    pub refs: Vec<RawRef>,
    pub bridges: Vec<BridgeHint>,
    pub ir_funcs: Vec<IrFunc>,
    /// Interface symbol ID -> declared method names (e.g. Go interface methods).
    #[serde(default)]
    pub interface_methods: HashMap<String, Vec<String>>,
    /// Struct or interface symbol ID -> embedded type names (e.g. Go embedded fields/interfaces).
    #[serde(default)]
    pub embedded_types: HashMap<String, Vec<String>>,
    /// Struct symbol ID -> field name -> field type name (including embedded fields where
    /// field name is the unqualified base type name; slice/array/map element types prefixed with "[]").
    #[serde(default)]
    pub struct_fields: HashMap<String, HashMap<String, String>>,
    /// Function or method symbol ID -> return type names by result position (empty string if unknown/builtin).
    #[serde(default)]
    pub func_return_types: HashMap<String, Vec<String>>,
    /// Function or method symbol ID -> callback parameter types:
    /// Vec of (arg_index_excluding_self, closure_param_index, normalized_type_name).
    #[serde(default)]
    pub func_callback_params: HashMap<String, Vec<(usize, usize, String)>>,
    /// Explicit trait implementations (e.g. Rust impl Trait for Type).
    #[serde(default)]
    pub trait_impls: Vec<TraitImplInfo>,
    /// Macro invocations inside impl Type blocks: (impl_type_name, macro_name, line).
    #[serde(default)]
    pub impl_macros: Vec<(String, String, usize)>,
    /// Non-test #[cfg(...)]-gated symbol ID -> inline module scope path for sibling propagation.
    #[serde(default)]
    pub cfg_gated_symbols: HashMap<String, String>,
    /// Go file-level build constraint expressions from `//go:build` or `// +build` headers.
    #[serde(default)]
    pub go_build_tags: Vec<String>,
    /// Go blank-identifier compile-time assertions (`var _ Iface = (*Type[Arg])(nil)`):
    /// `(blank_var_symbol_id, asserted_type_name, line)`.
    /// Graph construction adds `asserted_type -> blank_var_symbol_id` so live concrete types
    /// keep their assertion's interface/type arguments reachable without reviving dead types.
    #[serde(default)]
    pub go_blank_var_assertions: Vec<(String, String, usize)>,
    /// Method ID to signature, retaining pointer, builtin and variadic types.
    #[serde(default)]
    pub go_method_signatures: HashMap<String, GoSignature>,
    /// Type alias symbol ID -> normalized target type name (e.g. Rust `type Alias = Arc<Target>`).
    #[serde(default)]
    pub type_aliases: HashMap<String, String>,
    /// Structured Rust `use` items (aliases, imports, and `pub use` re-exports).
    #[serde(default)]
    pub rust_uses: Vec<RustUseItem>,
    /// Rust external `mod name;` declarations (with optional `#[path = "..."]` override).
    #[serde(default)]
    pub rust_mod_paths: Vec<RustModPath>,
    /// Rust `macro_rules! foo` definitions -> literal fn/const/static item names generated in their body.
    #[serde(default)]
    pub rust_macro_defs: HashMap<String, Vec<String>>,
    /// Top-level Rust macro invocations: (invocation_symbol_id, macro_name_with_bang).
    #[serde(default)]
    pub rust_top_level_macros: Vec<(String, String)>,
    /// Symbol ID -> inline module path where the symbol was defined (non-empty only inside inline `mod`).
    #[serde(default)]
    pub symbol_mod_scopes: HashMap<String, String>,
    /// Resolved relative file paths or `mod:`-prefixed non-relative module specifiers re-exported via TS/JS `export * from '...'` barrels.
    #[serde(default)]
    pub ts_star_reexports: Vec<String>,
    /// Wails `options.App{ Bind: []any{...} }` receiver expressions extracted from Go files.
    #[serde(default)]
    pub wails_binds: Vec<WailsBind>,
    /// Total line count of the source file (used for validating #L<n> Markdown anchors).
    #[serde(default)]
    pub total_lines: usize,
    /// Markdown forward references (links, frontmatter/directives, backtick spans, fence refs).
    #[serde(default)]
    pub doc_refs: Vec<RawDocRef>,
    /// Canonicalized Markdown prose units (Document + Sections) for `kagami similar`.
    #[serde(default)]
    pub doc_units: Vec<DocUnit>,
    /// Code imports of Markdown files and literal Rust includes of indexed code.
    #[serde(default)]
    pub md_imports: Vec<MarkdownImportRef>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum RawDocRef {
    ExplicitLink {
        from_symbol_id: String,
        target_path: String,
        fragment: Option<String>,
        line: usize,
    },
    FrontmatterOrDirective {
        from_symbol_id: String,
        raw_target: String,
        line: usize,
    },
    InlineCode {
        from_symbol_id: String,
        text: String,
        line: usize,
    },
    FenceRef {
        from_symbol_id: String,
        lang: Language,
        target_name: String,
        qualifier: Option<String>,
        line: usize,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DocUnit {
    pub symbol_id: String,
    pub name: String,
    pub file: String,
    pub span: Span,
    pub is_document: bool,
    pub words_strict: Vec<String>,
    pub words_norm: Vec<String>,
    pub inline_code_tokens: Vec<String>,
    pub block_tags: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MarkdownImportRef {
    pub from_symbol_id: Option<String>,
    pub raw_path: String,
    pub line: usize,
    pub confidence: Confidence,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct UnresolvedDocLink {
    pub from_symbol_id: String,
    pub file: String,
    pub line: usize,
    pub target: String,
    pub reason: String,
    pub confidence: Confidence,
}

/// A file-level reference. Markdown owners supply a DocRef and Rust
/// owners supply an Imports dependency without marking any symbols live.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FileDocRef {
    pub from_symbol_id: String,
    pub target_file: String,
    pub target_lang: Language,
    #[serde(default)]
    pub target_is_test: bool,
    pub line: usize,
    pub confidence: Confidence,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Edge {
    pub from: String,
    pub to: String,
    pub kind: EdgeKind,
    pub confidence: Confidence,
    pub file: String,
    pub line: usize,
    pub cross_lang: bool,
    pub via_bridge: Option<String>,
}

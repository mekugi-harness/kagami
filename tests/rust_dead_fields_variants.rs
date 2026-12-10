use globset::GlobSet;
use kagami::graph::CodeGraph;
use kagami::graph::dead::{DeadKinds, DeadOptions, DeadScope, analyze_dead};
use kagami::model::{Confidence, SymbolKind};
use kagami::walker::discover_files;
use std::collections::HashSet;
use std::fs;
use std::path::Path;
use tempfile::TempDir;

fn run_dead_full(
    root: &Path,
    kinds: DeadKinds,
    scope: DeadScope,
) -> Vec<(String, String, SymbolKind, Confidence)> {
    let files = discover_files(root, &GlobSet::empty(), None).unwrap();
    let graph = CodeGraph::build(root, &files, false).unwrap();
    let report = analyze_dead(
        &graph,
        &DeadOptions {
            scope,
            langs: None,
            allowlist: HashSet::new(),
            include_clusters: true,
            path_filter: None,
            exact_paths: None,
            min_confidence: Confidence::Heuristic,
            kinds,
        },
    );
    report
        .symbols
        .into_iter()
        .map(|s| (s.file, s.symbol, s.kind, s.confidence))
        .collect()
}

#[test]
fn test_rust_dead_fields_reads_vs_writes_and_destructuring() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        r#"[package]
name = "field_test"
version = "0.1.0"
"#,
    )
    .unwrap();
    fs::write(
        root.join("src/main.rs"),
        r#"
#[derive(Debug, Clone)]
struct Tracker {
    unread_written: i32,
    unread_ignored_pat: i32,
    read_dot: i32,
    read_destr: i32,
    read_match: i32,
    read_macro: i32,
    _phantom_guard: i32,
}

fn main() {
    let mut t = Tracker {
        unread_written: 1,
        unread_ignored_pat: 2,
        read_dot: 3,
        read_destr: 4,
        read_match: 5,
        read_macro: 6,
        _phantom_guard: 7,
    };
    // Mutations are writes, not reads!
    t.unread_written = 10;
    t.unread_written += 5;

    // Dot read
    let _a = t.read_dot;

    // Macro read
    let _s = format!("{}", t.read_macro);

    // Destructuring read vs ignored field pattern
    let Tracker { read_destr, unread_ignored_pat: _, .. } = t;
    let _b = read_destr;

    // Match destructuring read
    match t {
        Tracker { read_match, .. } => {
            let _c = read_match;
        }
    }
}
"#,
    )
    .unwrap();

    let dead_types = run_dead_full(root, DeadKinds::Types, DeadScope::Prod);
    let dead_fields: HashSet<&str> = dead_types
        .iter()
        .filter(|(_, _, k, _)| *k == SymbolKind::Field)
        .map(|(_, sym, _, _)| sym.as_str())
        .collect();

    assert!(
        dead_fields.contains("Tracker::unread_written"),
        "constructed + mutated field must be dead: {dead_fields:?}"
    );
    assert!(
        dead_fields.contains("Tracker::unread_ignored_pat"),
        "field ignored with 'field: _' in destructuring must be dead: {dead_fields:?}"
    );
    assert!(!dead_fields.contains("Tracker::read_dot"));
    assert!(!dead_fields.contains("Tracker::read_destr"));
    assert!(!dead_fields.contains("Tracker::read_match"));
    assert!(!dead_fields.contains("Tracker::read_macro"));
    assert!(!dead_fields.contains("Tracker::_phantom_guard"));

    // Verify DeadKinds::Callables does NOT report fields, while DeadKinds::All DOES.
    let dead_callables = run_dead_full(root, DeadKinds::Callables, DeadScope::Prod);
    assert!(
        dead_callables
            .iter()
            .all(|(_, _, k, _)| *k != SymbolKind::Field && *k != SymbolKind::Variant),
        "callables mode must not report fields/variants"
    );
    let dead_all = run_dead_full(root, DeadKinds::All, DeadScope::Prod);
    assert!(
        dead_all
            .iter()
            .any(|(_, s, k, _)| s == "Tracker::unread_written" && *k == SymbolKind::Field)
    );
}

#[test]
fn test_rust_dead_enum_variants_construction_vs_matching() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        r#"[package]
name = "variant_test"
version = "0.1.0"
"#,
    )
    .unwrap();
    fs::write(
        root.join("src/main.rs"),
        r#"
use Action::ImportedBare;

#[derive(Default)]
enum Action {
    #[default]
    DefaultBuilt,
    UnitBuilt,
    TupleBuilt(u32),
    StructBuilt { code: u32 },
    ImportedBare,
    LocalGlobBuilt,
    MatchedOnly,
    IfLetOnly(u32),
    MatchesMacroOnly,
}

fn inspect(a: Action) -> u32 {
    if let Action::IfLetOnly(v) = a {
        return v;
    }
    if matches!(a, Action::MatchesMacroOnly) {
        return 99;
    }
    match a {
        Action::DefaultBuilt => 0,
        Action::UnitBuilt => 1,
        Action::TupleBuilt(n) => n,
        Action::StructBuilt { code } => code,
        Action::ImportedBare => 2,
        Action::LocalGlobBuilt => 3,
        Action::MatchedOnly => 4,
        Action::IfLetOnly(v) => v,
        Action::MatchesMacroOnly => 5,
    }
}

fn build_local() -> Action {
    use Action::*;
    LocalGlobBuilt
}

fn main() {
    let _ = inspect(Action::default());
    let _ = inspect(Action::UnitBuilt);
    let _ = inspect(Action::TupleBuilt(42));
    let _ = inspect(Action::StructBuilt { code: 7 });
    let _ = inspect(ImportedBare);
    let _ = inspect(build_local());
}
"#,
    )
    .unwrap();

    let dead = run_dead_full(root, DeadKinds::Types, DeadScope::Prod);
    let dead_variants: HashSet<&str> = dead
        .iter()
        .filter(|(_, _, k, _)| *k == SymbolKind::Variant)
        .map(|(_, sym, _, _)| sym.as_str())
        .collect();

    assert!(
        dead_variants.contains("Action::MatchedOnly"),
        "match-only variant must be dead: {dead_variants:?}"
    );
    assert!(
        dead_variants.contains("Action::IfLetOnly"),
        "if-let-only variant must be dead: {dead_variants:?}"
    );
    assert!(
        dead_variants.contains("Action::MatchesMacroOnly"),
        "matches!-only variant must be dead: {dead_variants:?}"
    );
    assert!(!dead_variants.contains("Action::DefaultBuilt"));
    assert!(!dead_variants.contains("Action::UnitBuilt"));
    assert!(!dead_variants.contains("Action::TupleBuilt"));
    assert!(!dead_variants.contains("Action::StructBuilt"));
    assert!(!dead_variants.contains("Action::ImportedBare"));
    assert!(!dead_variants.contains("Action::LocalGlobBuilt"));
}

#[test]
fn test_rust_dead_fields_variants_skipped_attrs_and_visibility() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        r#"[package]
name = "attr_test"
version = "0.1.0"
"#,
    )
    .unwrap();
    fs::write(
        root.join("src/main.rs"),
        r#"
#[derive(Serialize)]
struct SerDto {
    payload: String,
}

#[derive(Deserialize)]
enum DeEnum {
    WireVariant,
}

#[repr(C)]
struct FfiLayout {
    abi_field: u64,
}

#[repr(transparent)]
struct TransparentWrap {
    inner: u64,
}

#[allow(dead_code)]
struct AllowedStruct {
    suppressed_all: u32,
}

#[derive(PartialEq, Eq, Hash)]
struct MapKey {
    key_id: u64,
}

struct PartialAllow {
    #[allow(dead_code)]
    allowed_one: u32,
    actually_dead: u32,
}

#[derive(thiserror::Error)]
enum AppErr {
    #[error("io")]
    Io(#[from] std::io::Error),
    #[allow(dead_code)]
    AllowedVariant,
    NeverConstructed,
}

pub struct PublicApi {
    pub pub_unread: u32,
    pub(crate) crate_unread: u32,
    priv_unread: u32,
}

fn main() {
    let _ = SerDto { payload: String::new() };
    let _ = FfiLayout { abi_field: 0 };
    let _ = TransparentWrap { inner: 0 };
    let _ = AllowedStruct { suppressed_all: 0 };
    let _ = MapKey { key_id: 1 };
    let _ = PartialAllow { allowed_one: 1, actually_dead: 2 };
    let _ = PublicApi { pub_unread: 1, crate_unread: 2, priv_unread: 3 };
    let _: Option<DeEnum> = None;
    let _: Option<AppErr> = None;
}
"#,
    )
    .unwrap();

    let dead = run_dead_full(root, DeadKinds::All, DeadScope::Prod);
    let dead_map: std::collections::HashMap<(&str, SymbolKind), Confidence> = dead
        .iter()
        .map(|(_, sym, k, c)| ((sym.as_str(), *k), *c))
        .collect();

    // Skipped attributes must NOT appear
    assert!(!dead_map.contains_key(&("SerDto::payload", SymbolKind::Field)));
    assert!(!dead_map.contains_key(&("DeEnum::WireVariant", SymbolKind::Variant)));
    assert!(!dead_map.contains_key(&("FfiLayout::abi_field", SymbolKind::Field)));
    assert!(!dead_map.contains_key(&("TransparentWrap::inner", SymbolKind::Field)));
    assert!(!dead_map.contains_key(&("AllowedStruct::suppressed_all", SymbolKind::Field)));
    assert!(!dead_map.contains_key(&("MapKey::key_id", SymbolKind::Field)));
    assert!(!dead_map.contains_key(&("PartialAllow::allowed_one", SymbolKind::Field)));
    assert!(!dead_map.contains_key(&("AppErr::Io", SymbolKind::Variant)));
    assert!(!dead_map.contains_key(&("AppErr::AllowedVariant", SymbolKind::Variant)));

    // Unsuppressed dead items MUST appear with calibrated confidence
    assert_eq!(
        dead_map.get(&("PartialAllow::actually_dead", SymbolKind::Field)),
        Some(&Confidence::Resolved)
    );
    assert_eq!(
        dead_map.get(&("AppErr::NeverConstructed", SymbolKind::Variant)),
        Some(&Confidence::Resolved)
    );
    assert_eq!(
        dead_map.get(&("PublicApi::pub_unread", SymbolKind::Field)),
        Some(&Confidence::Heuristic)
    );
    assert_eq!(
        dead_map.get(&("PublicApi::crate_unread", SymbolKind::Field)),
        Some(&Confidence::Resolved)
    );
    assert_eq!(
        dead_map.get(&("PublicApi::priv_unread", SymbolKind::Field)),
        Some(&Confidence::Resolved)
    );
}

#[test]
fn test_rust_dead_fields_variants_cross_crate_isolation() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("crates/core/src")).unwrap();
    fs::create_dir_all(root.join("crates/other/src")).unwrap();

    fs::write(
        root.join("Cargo.toml"),
        r#"[workspace]
members = ["crates/core", "crates/other"]
"#,
    )
    .unwrap();
    fs::write(
        root.join("crates/core/Cargo.toml"),
        r#"[package]
name = "my-core"
version = "0.1.0"
"#,
    )
    .unwrap();
    fs::write(
        root.join("crates/other/Cargo.toml"),
        r#"[package]
name = "my-other"
version = "0.1.0"
[dependencies]
my-core = { path = "../core" }
"#,
    )
    .unwrap();

    fs::write(
        root.join("crates/core/src/lib.rs"),
        r#"
pub struct SharedConfig {
    pub cross_crate_read: u32,
    pub(crate) session: u32,
}

pub(crate) enum CoreEvent {
    Unused,
}

pub fn make_config() -> SharedConfig {
    SharedConfig {
        cross_crate_read: 1,
        session: 2,
    }
}

pub fn handle_core_event(ev: Option<CoreEvent>) {
    if let Some(CoreEvent::Unused) = ev {}
}
"#,
    )
    .unwrap();

    fs::write(
        root.join("crates/other/src/main.rs"),
        r#"
use my_core::{SharedConfig, handle_core_event, make_config};

struct OtherState {
    session: u32,
}

enum OtherEvent {
    Unused,
}

fn read_shared(cfg: &SharedConfig) -> u32 {
    cfg.cross_crate_read
}

fn main() {
    let cfg = make_config();
    let _ = read_shared(&cfg);
    handle_core_event(None);

    // Reading session in other must NOT mask unread SharedConfig::session in core!
    let st = OtherState { session: 42 };
    let _ = st.session;
    let _ = OtherEvent::Unused;
}
"#,
    )
    .unwrap();

    let dead = run_dead_full(root, DeadKinds::All, DeadScope::Prod);
    let dead_syms: HashSet<(&str, &str, SymbolKind)> = dead
        .iter()
        .map(|(f, s, k, _)| (f.as_str(), s.as_str(), *k))
        .collect();

    assert!(
        dead_syms.contains(&(
            "crates/core/src/lib.rs",
            "SharedConfig::session",
            SymbolKind::Field
        )),
        "other crate reading .session must NOT mask core's unread session field: {dead_syms:?}"
    );
    assert!(
        dead_syms.contains(&(
            "crates/core/src/lib.rs",
            "CoreEvent::Unused",
            SymbolKind::Variant
        )),
        "other crate constructing OtherEvent::Unused must NOT mask CoreEvent::Unused: {dead_syms:?}"
    );
    assert!(
        !dead_syms.contains(&(
            "crates/core/src/lib.rs",
            "SharedConfig::cross_crate_read",
            SymbolKind::Field
        )),
        "typed cross-crate read of pub field must keep it alive: {dead_syms:?}"
    );
    assert!(!dead_syms.contains(&(
        "crates/other/src/main.rs",
        "OtherState::session",
        SymbolKind::Field
    )));
    assert!(!dead_syms.contains(&(
        "crates/other/src/main.rs",
        "OtherEvent::Unused",
        SymbolKind::Variant
    )));
}

#[test]
fn test_rust_super_enum_variant_in_submodule_with_same_crate_shadowing() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        r#"[package]
name = "submod_variant_test"
version = "0.1.0"
"#,
    )
    .unwrap();
    fs::write(
        root.join("src/sub.rs"),
        r#"
pub(crate) fn make_failure() -> super::ConnFailure {
    super::ConnFailure::Disconnected
}
"#,
    )
    .unwrap();
    fs::write(
        root.join("src/main.rs"),
        r#"
mod sub;

pub(crate) enum ConnFailure {
    Disconnected,
    NeverMade,
}

fn main() {
    let _ = sub::make_failure();
}
"#,
    )
    .unwrap();

    let dead = run_dead_full(root, DeadKinds::Types, DeadScope::Prod);
    let dead_variants: HashSet<&str> = dead
        .iter()
        .filter(|(_, _, k, _)| *k == SymbolKind::Variant)
        .map(|(_, sym, _, _)| sym.as_str())
        .collect();

    assert!(
        !dead_variants.contains("ConnFailure::Disconnected"),
        "super::ConnFailure::Disconnected in submodule must mark variant alive: {dead_variants:?}"
    );
    assert!(
        dead_variants.contains("ConnFailure::NeverMade"),
        "unconstructed variant must remain dead: {dead_variants:?}"
    );
}

#[test]
fn test_rust_dead_fields_variants_kinds_and_three_tier_visibility_ranking() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        r#"[package]
name = "vis_rank_test"
version = "0.1.0"
"#,
    )
    .unwrap();
    fs::write(
        root.join("src/lib.rs"),
        r#"
pub struct PublicCfg {
    pub api_unread: i32,
    pub(crate) internal_unread: i32,
    priv_unread: i32,
}

pub(crate) struct CrateCfg {
    pub crate_struct_pub_field: i32,
}

pub enum PublicStatus {
    Used,
    ApiNeverMade,
}

pub(crate) enum CrateStatus {
    Used,
    CrateNeverMade,
}

pub fn use_types() -> (PublicCfg, CrateCfg, PublicStatus, CrateStatus) {
    (
        PublicCfg {
            api_unread: 1,
            internal_unread: 2,
            priv_unread: 3,
        },
        CrateCfg {
            crate_struct_pub_field: 4,
        },
        PublicStatus::Used,
        CrateStatus::Used,
    )
}
"#,
    )
    .unwrap();

    // DeadKinds filtering: Code, Types, All include Field/Variant; Callables and Docs exclude them.
    for kinds in [DeadKinds::Code, DeadKinds::Types, DeadKinds::All] {
        let syms: HashSet<String> = run_dead_full(root, kinds, DeadScope::Prod)
            .into_iter()
            .map(|(_, s, _, _)| s)
            .collect();
        assert!(
            syms.contains("PublicCfg::internal_unread"),
            "{kinds:?} should include Field: {syms:?}"
        );
        assert!(
            syms.contains("CrateStatus::CrateNeverMade"),
            "{kinds:?} should include Variant: {syms:?}"
        );
    }
    for kinds in [DeadKinds::Callables, DeadKinds::Docs] {
        let dead = run_dead_full(root, kinds, DeadScope::Prod);
        assert!(
            !dead
                .iter()
                .any(|(_, _, k, _)| matches!(k, SymbolKind::Field | SymbolKind::Variant)),
            "{kinds:?} must exclude Field and Variant: {dead:?}"
        );
    }

    // 3-tier visibility ranking in default DeadKinds::Code:
    // Private / Internal fields and variants (including pub fields inside pub(crate) structs)
    // must rank strictly ahead of Public library API exports.
    let ranked = run_dead_full(root, DeadKinds::Code, DeadScope::Prod);
    let pos = |name: &str| {
        ranked
            .iter()
            .position(|(_, s, _, _)| s == name)
            .unwrap_or_else(|| panic!("missing {name} in {ranked:?}"))
    };
    let pos_priv = pos("PublicCfg::priv_unread");
    let pos_internal = pos("PublicCfg::internal_unread");
    let pos_crate_struct_pub_field = pos("CrateCfg::crate_struct_pub_field");
    let pos_crate_variant = pos("CrateStatus::CrateNeverMade");
    let pos_api_field = pos("PublicCfg::api_unread");
    let pos_api_variant = pos("PublicStatus::ApiNeverMade");

    for (label, crate_local_pos) in [
        ("PublicCfg::priv_unread", pos_priv),
        ("PublicCfg::internal_unread", pos_internal),
        (
            "CrateCfg::crate_struct_pub_field",
            pos_crate_struct_pub_field,
        ),
        ("CrateStatus::CrateNeverMade", pos_crate_variant),
    ] {
        assert!(
            crate_local_pos < pos_api_field,
            "{label} ({crate_local_pos}) must rank ahead of PublicCfg::api_unread ({pos_api_field})"
        );
        assert!(
            crate_local_pos < pos_api_variant,
            "{label} ({crate_local_pos}) must rank ahead of PublicStatus::ApiNeverMade ({pos_api_variant})"
        );
    }

    // Public fields/variants are Heuristic, while Private/Internal ones are Resolved.
    let conf = |name: &str| {
        ranked
            .iter()
            .find(|(_, s, _, _)| s == name)
            .map(|(_, _, _, c)| *c)
            .unwrap()
    };
    assert_eq!(conf("PublicCfg::priv_unread"), Confidence::Resolved);
    assert_eq!(conf("PublicCfg::internal_unread"), Confidence::Resolved);
    assert_eq!(
        conf("CrateCfg::crate_struct_pub_field"),
        Confidence::Resolved
    );
    assert_eq!(conf("CrateStatus::CrateNeverMade"), Confidence::Resolved);
    assert_eq!(conf("PublicCfg::api_unread"), Confidence::Heuristic);
    assert_eq!(conf("PublicStatus::ApiNeverMade"), Confidence::Heuristic);
}

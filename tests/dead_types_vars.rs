use globset::GlobSet;
use kagami::graph::CodeGraph;
use kagami::graph::dead::{DeadKinds, DeadOptions, DeadScope, analyze_dead};
use kagami::model::{Confidence, SymbolKind};
use kagami::walker::discover_files;
use std::collections::HashSet;
use std::fs;
use std::path::Path;
use tempfile::TempDir;

fn run_dead(root: &Path, kinds: DeadKinds, scope: DeadScope) -> Vec<(String, String, SymbolKind)> {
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
        .map(|s| (s.file, s.symbol, s.kind))
        .collect()
}

#[test]
fn test_dead_types_consts_vars_go() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();

    fs::create_dir_all(root.join("internal/sessionapi")).unwrap();
    fs::create_dir_all(root.join("internal/typespkg")).unwrap();
    fs::create_dir_all(root.join("cmd/app")).unwrap();

    // Modeled on mekugi PR #94: orphaned file with 0 functions, DTO structs with json tags,
    // unused interface, unused type alias, unused consts, and unused var rpcMethods.
    fs::write(
        root.join("internal/sessionapi/hosted.go"),
        r#"package sessionapi

type OrphanDTO struct {
	ID   string `json:"id"`
	Meta OrphanNested `json:"meta"`
}

type OrphanNested struct {
	Label string `json:"label"`
}

type OrphanInterface interface {
	Handle() error
}

type OrphanAlias = map[string]any

const OrphanConst = "never-used"

var rpcMethods = []string{"session.open", "session.close"}

var _ OrphanInterface = (*OrphanDTO)(nil)

func (OrphanDTO) Handle() error { return nil }
"#,
    )
    .unwrap();

    // Cross-package live and dead types/consts/vars
    fs::write(
        root.join("internal/typespkg/types.go"),
        r#"package typespkg

type CrossPkgField struct {
	Val int
}

type CrossPkgStruct struct {
	Field CrossPkgField
}

type CrossPkgEmbedded struct {
	Base string
}

type CrossPkgIface interface {
	Ping()
}

type GenericTarget struct {
	Name string
}

type AliasTarget string

type IotaKind int

const (
	KindA IotaKind = iota
	KindB
)

const CrossPkgConst = "live-const"
const TestOnlyConst = "test-only"

type TestOnlyStruct struct {
	X int
}

var CrossPkgVar = 10
var TestOnlyVar = 20
"#,
    )
    .unwrap();

    // Test-only references must NOT keep prod types/consts/vars alive
    fs::write(
        root.join("internal/typespkg/types_test.go"),
        r#"package typespkg

import "testing"

func TestOnlyRefs(t *testing.T) {
	_ = TestOnlyStruct{X: TestOnlyVar}
	_ = TestOnlyConst
}
"#,
    )
    .unwrap();

    // Live entrypoint referencing types/consts/vars in all supported Go forms
    fs::write(
        root.join("cmd/app/main.go"),
        r#"package main

import (
	"fmt"
	"reflect"
	"example.com/mod/internal/typespkg"
)

type LocalLive struct {
	typespkg.CrossPkgEmbedded
	S typespkg.CrossPkgStruct
}

type LocalConstraint interface {
	~int | ~string
}

type LocalConverted int

type LiveInitConfig struct{}

func initLoad() *LiveInitConfig { return &LiveInitConfig{} }

var _ = (*LiveInitConfig)(initLoad())

const LocalFlag = 4
const LocalMapKey = "k"
var LocalCounter = 0

func genericFn[T LocalConstraint](v T) T { return v }

func useIface(x any) {
	if _, ok := x.(typespkg.CrossPkgIface); ok {
		fmt.Println("ok")
	}
}

func main() {
	_ = reflect.TypeFor[typespkg.GenericTarget]()
	_ = LocalLive{}
	_ = typespkg.AliasTarget("hi")
	_ = LocalConverted(1)
	_ = genericFn[int](1)
	useIface(nil)
	if typespkg.KindB == 1 && typespkg.CrossPkgVar > 0 {
		LocalCounter++
	}
	m := map[string]int{LocalMapKey: LocalFlag}
	fmt.Println(typespkg.CrossPkgConst, m)
}
"#,
    )
    .unwrap();

    // Default Callables mode must NOT report types/consts/vars
    let callables = run_dead(root, DeadKinds::Callables, DeadScope::Prod);
    assert!(
        !callables
            .iter()
            .any(|(_, s, _)| s == "OrphanDTO" || s == "rpcMethods"),
        "default Callables mode must remain backward-compatible: {:?}",
        callables
    );

    // Types mode must flag orphaned and test-only types/consts/vars, and NOT live ones
    let dead_types = run_dead(root, DeadKinds::Types, DeadScope::Prod);
    let has = |sym: &str| dead_types.iter().any(|(_, s, _)| s == sym);
    let kind_of = |sym: &str| {
        dead_types
            .iter()
            .find(|(_, s, _)| s == sym)
            .map(|(_, _, k)| *k)
    };

    assert_eq!(
        kind_of("OrphanDTO"),
        Some(SymbolKind::Struct),
        "OrphanDTO must be dead Struct: {:?}",
        dead_types
    );
    assert_eq!(
        kind_of("OrphanNested"),
        Some(SymbolKind::Struct),
        "OrphanNested must be dead Struct"
    );
    assert_eq!(
        kind_of("OrphanInterface"),
        Some(SymbolKind::Interface),
        "OrphanInterface must be dead Interface"
    );
    assert_eq!(
        kind_of("OrphanAlias"),
        Some(SymbolKind::Type),
        "OrphanAlias must be dead Type"
    );
    assert_eq!(
        kind_of("OrphanConst"),
        Some(SymbolKind::Const),
        "OrphanConst must be dead Const"
    );
    assert_eq!(
        kind_of("rpcMethods"),
        Some(SymbolKind::Var),
        "rpcMethods must be dead Var"
    );
    assert!(!has("_"), "blank identifier _ must never be reported dead");

    assert!(
        has("TestOnlyStruct"),
        "test-only struct must be dead in prod scope"
    );
    assert!(
        has("TestOnlyConst"),
        "test-only const must be dead in prod scope"
    );
    assert!(
        has("TestOnlyVar"),
        "test-only var must be dead in prod scope"
    );

    for live in [
        "CrossPkgField",
        "CrossPkgStruct",
        "CrossPkgEmbedded",
        "CrossPkgIface",
        "GenericTarget",
        "AliasTarget",
        "IotaKind",
        "KindB",
        "CrossPkgConst",
        "CrossPkgVar",
        "LocalLive",
        "LocalConstraint",
        "LocalConverted",
        "LocalFlag",
        "LocalMapKey",
        "LocalCounter",
    ] {
        assert!(
            !has(live),
            "live Go symbol {} should NOT be flagged dead: {:?}",
            live,
            dead_types
        );
    }

    // All mode includes both dead callables (OrphanDTO.Handle) and dead types (OrphanDTO)
    let dead_all = run_dead(root, DeadKinds::All, DeadScope::Prod);
    assert!(dead_all.iter().any(|(_, s, _)| s == "OrphanDTO"));
    assert!(dead_all.iter().any(|(_, s, _)| s == "OrphanDTO.Handle"));
    assert!(
        !dead_all.iter().any(|(_, s, _)| s == "initLoad"),
        "runtime call inside (*LiveInitConfig)(initLoad()) must stay live: {:?}",
        dead_all
    );
}

#[test]
fn test_dead_types_consts_vars_rust() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();

    fs::create_dir_all(root.join("src/sub")).unwrap();

    fs::write(
        root.join("Cargo.toml"),
        r#"[package]
name = "demo"
version = "0.1.0"
edition = "2021"
"#,
    )
    .unwrap();

    fs::write(
        root.join("src/sub/mod.rs"),
        r#"pub struct ReexportedStruct {
    pub inner: TransitiveField,
}

pub struct TransitiveField {
    pub n: i32,
}

pub enum ScopedEnum {
    Ready,
}

pub const REEXPORTED_CONST: usize = 42;
pub static LIVE_STATIC: &str = "live";

pub struct OrphanStruct {
    pub x: i32,
}

pub enum OrphanEnum {
    Unused,
}

pub trait OrphanTrait {
    fn nope(&self);
}

pub type OrphanAlias = Vec<String>;
pub const ORPHAN_CONST: i32 = 99;
pub static ORPHAN_STATIC: i32 = 100;

pub struct TestOnlyRustStruct;
pub const TEST_ONLY_RUST_CONST: i32 = 7;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_in_test() {
        let _ = TestOnlyRustStruct;
        let _ = TEST_ONLY_RUST_CONST;
    }
}
"#,
    )
    .unwrap();

    fs::write(
        root.join("src/main.rs"),
        r#"mod sub;

pub use sub::ReexportedStruct;
pub use sub::REEXPORTED_CONST;

trait LiveTrait {
    type Output;
    fn run(&self) -> Self::Output;
}

struct AssocOutput;

trait LiveBound {}

struct BoundedImpl;
impl LiveBound for BoundedImpl {}

struct LiveHolder {
    item: ReexportedStruct,
}

impl LiveTrait for LiveHolder {
    type Output = AssocOutput;
    fn run(&self) -> Self::Output {
        AssocOutput
    }
}

enum PatEnum {
    Ok(i32),
}

const MACRO_CONST: &str = "hello";

struct ParentOnlyType;

mod inner_scope {
    pub fn use_parent(_: super::ParentOnlyType) {}
}

fn use_bounded<T: LiveBound>(_v: T) {}

fn main() {
    inner_scope::use_parent(ParentOnlyType);
    let h = LiveHolder {
        item: ReexportedStruct {
            inner: sub::TransitiveField { n: 1 },
        },
    };
    let _ = h.run();
    use_bounded(BoundedImpl);
    let _ = sub::ScopedEnum::Ready;
    let p = PatEnum::Ok(REEXPORTED_CONST as i32);
    if let PatEnum::Ok(v) = p {
        println!("{} {} {}", MACRO_CONST, sub::LIVE_STATIC, v);
    }
}
"#,
    )
    .unwrap();

    let dead_types = run_dead(root, DeadKinds::Types, DeadScope::Prod);
    let has = |sym: &str| dead_types.iter().any(|(_, s, _)| s == sym);

    for dead in [
        "OrphanStruct",
        "OrphanEnum",
        "OrphanTrait",
        "OrphanAlias",
        "ORPHAN_CONST",
        "ORPHAN_STATIC",
        "TestOnlyRustStruct",
        "TEST_ONLY_RUST_CONST",
    ] {
        assert!(
            has(dead),
            "dead Rust symbol {} should be flagged: {:?}",
            dead,
            dead_types
        );
    }

    for live in [
        "ReexportedStruct",
        "TransitiveField",
        "ScopedEnum",
        "REEXPORTED_CONST",
        "LIVE_STATIC",
        "LiveTrait",
        "AssocOutput",
        "LiveHolder::Output",
        "LiveBound",
        "BoundedImpl",
        "LiveHolder",
        "PatEnum",
        "MACRO_CONST",
        "ParentOnlyType",
    ] {
        assert!(
            !has(live),
            "live Rust symbol {} should NOT be flagged dead: {:?}",
            live,
            dead_types
        );
    }
}

#[test]
fn test_dead_types_consts_vars_ts_svelte() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();

    fs::create_dir_all(root.join("src/routes")).unwrap();
    fs::create_dir_all(root.join("src/lib")).unwrap();

    fs::write(
        root.join("src/lib/types.ts"),
        r#"export interface LiveInterface {
    nested: TransitiveType;
}

export type TransitiveType = { ok: boolean };

export type TypeOnlyImported = string;

export type BarrelStarType = number;

export enum LiveEnum {
    Active = "active",
}

export abstract class BaseService {
    abstract id(): string;
}

export const LIVE_CONST = "live";
export const TYPEOF_CONST = { mode: "fast" } as const;
export let liveCounter = 0;

export interface OrphanInterface {
    dead: string;
}

export type OrphanType = number | null;

export enum OrphanEnum {
    Dead = 0,
}

export class OrphanClass {
    x = 1;
}

export const ORPHAN_CONST = "unused";
export let orphanVar = 123;

export interface TestOnlyInterface {
    t: boolean;
}
export const TEST_ONLY_CONST = "test-only";
"#,
    )
    .unwrap();

    fs::write(
        root.join("src/lib/barrel.ts"),
        r#"export type { TypeOnlyImported } from "./types";
export * from "./types";
"#,
    )
    .unwrap();

    fs::write(
        root.join("src/lib/types.test.ts"),
        r#"import type { TestOnlyInterface } from "./types";
import { TEST_ONLY_CONST } from "./types";

export function check(x: TestOnlyInterface) {
    return x.t ? TEST_ONLY_CONST : "";
}
"#,
    )
    .unwrap();

    fs::write(
        root.join("src/routes/+page.ts"),
        r#"export const prerender = true;
"#,
    )
    .unwrap();

    fs::write(
        root.join("src/routes/+page.svelte"),
        r#"<script lang="ts">
import type { TypeOnlyImported, BarrelStarType } from "../lib/barrel";
import {
    BaseService,
    LiveEnum,
    LIVE_CONST,
    TYPEOF_CONST,
    liveCounter,
    type LiveInterface,
} from "../lib/types";

class LiveService extends BaseService {
    data: LiveInterface | null = null;
    id(): string { return LiveEnum.Active; }
}

type Mode = typeof TYPEOF_CONST;
type SatisfiesTarget = { label: string };

const svc = new LiveService();
const tag: TypeOnlyImported = LIVE_CONST;
const count: BarrelStarType = liveCounter;
const cfg = { label: tag } satisfies SatisfiesTarget;
const modeRef = {} as Mode;
</script>

<div>{svc.id()} {count} {cfg.label} {modeRef.mode}</div>
"#,
    )
    .unwrap();

    let dead_types = run_dead(root, DeadKinds::Types, DeadScope::Prod);
    let has = |sym: &str| dead_types.iter().any(|(_, s, _)| s == sym);

    for dead in [
        "OrphanInterface",
        "OrphanType",
        "OrphanEnum",
        "OrphanClass",
        "ORPHAN_CONST",
        "orphanVar",
        "TestOnlyInterface",
        "TEST_ONLY_CONST",
    ] {
        assert!(
            has(dead),
            "dead TS symbol {} should be flagged: {:?}",
            dead,
            dead_types
        );
    }

    for live in [
        "LiveInterface",
        "TransitiveType",
        "TypeOnlyImported",
        "BarrelStarType",
        "LiveEnum",
        "BaseService",
        "LiveService",
        "LIVE_CONST",
        "TYPEOF_CONST",
        "liveCounter",
        "Mode",
        "SatisfiesTarget",
        "prerender",
    ] {
        assert!(
            !has(live),
            "live TS/Svelte symbol {} should NOT be flagged dead: {:?}",
            live,
            dead_types
        );
    }
}

#[cfg(feature = "cli")]
#[test]
fn test_cli_dead_kinds_flag() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::write(
        root.join("main.go"),
        r#"package main

type DeadStruct struct { X int }
var deadVar = []string{"a"}
func deadFunc() {}
func main() {}
"#,
    )
    .unwrap();

    let bin = env!("CARGO_BIN_EXE_kagami");
    let run = |kinds: &str| -> serde_json::Value {
        let out = std::process::Command::new(bin)
            .args([
                "--root",
                root.to_str().unwrap(),
                "--no-cache",
                "--format",
                "json",
                "dead",
                "--kinds",
                kinds,
            ])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    };

    let names = |v: &serde_json::Value| -> Vec<String> {
        v["symbols"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["symbol"].as_str().unwrap().to_string())
            .collect()
    };

    let callables = names(&run("callables"));
    assert_eq!(callables, vec!["deadFunc"]);

    let types = names(&run("types"));
    assert!(types.contains(&"DeadStruct".to_string()));
    assert!(types.contains(&"deadVar".to_string()));
    assert!(!types.contains(&"deadFunc".to_string()));

    let all = names(&run("all"));
    assert!(all.contains(&"DeadStruct".to_string()));
    assert!(all.contains(&"deadVar".to_string()));
    assert!(all.contains(&"deadFunc".to_string()));
}

#[test]
fn test_go_array_type_length_refs() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();

    fs::create_dir_all(root.join("pkg")).unwrap();
    fs::write(
        root.join("go.mod"),
        "module example.com/arrdemo\n\ngo 1.22\n",
    )
    .unwrap();

    fs::write(
        root.join("pkg/sizes.go"),
        r#"package pkg

const CrossPkgN = 3
const UnusedCrossPkgN = 9

func min(a, b int) int {
	if a < b {
		return a
	}
	return b
}
"#,
    )
    .unwrap();

    fs::write(
        root.join("main.go"),
        r#"package main

import "example.com/arrdemo/pkg"

const SigParamN = 3
const SigRetN = 4
const BodyVarN = 5
const SliceElemN = 6
const ExprN = 2
const StructFieldN = 7
const LenTarget = "abcd"
const MinBound = 4
const max = 64
const TestOnlyN = 8
const UnusedLocalN = 9

type Holder struct {
	buf [StructFieldN]byte
}

func sigRetOnly() (out [SigRetN]string) {
	return out
}

func consumeRows(
	p *[SigParamN]int,
	rows [][SliceElemN]string,
	cross *[pkg.CrossPkgN]int,
	expr *[ExprN + 1]int,
	sized *[len(LenTarget)]byte,
	clamped *[min(MinBound, 2)]byte,
	capped *[max]byte,
) int {
	var parts [BodyVarN]string
	_, _, _, _, _, _ = p, cross, expr, sized, clamped, capped
	return len(rows) + len(parts)
}

func main() {
	var h Holder
	_ = h
	_ = sigRetOnly()
	_ = consumeRows(nil, nil, nil, nil, nil, nil, nil)
}
"#,
    )
    .unwrap();

    fs::write(
        root.join("main_test.go"),
        r#"package main

import "testing"

func TestArrayLengthConst(t *testing.T) {
	var onlyInTest [TestOnlyN]string
	_ = onlyInTest
}
"#,
    )
    .unwrap();

    let dead = run_dead(root, DeadKinds::Types, DeadScope::Prod);
    let has = |name: &str| dead.iter().any(|(_, s, _)| s == name);

    for live in [
        "SigParamN",
        "SigRetN",
        "BodyVarN",
        "SliceElemN",
        "CrossPkgN",
        "ExprN",
        "StructFieldN",
        "LenTarget",
        "MinBound",
        "max",
    ] {
        assert!(
            !has(live),
            "Go constant {} used in array_type length must stay live: {:?}",
            live,
            dead
        );
    }

    assert!(
        has("UnusedLocalN"),
        "unused local Go const must be dead: {:?}",
        dead
    );
    assert!(
        has("UnusedCrossPkgN"),
        "unused cross-package Go const must be dead: {:?}",
        dead
    );
    assert!(
        has("TestOnlyN"),
        "test-only Go const used in [TestOnlyN]T in *_test.go must stay dead: {:?}",
        dead
    );

    let dead_callables = run_dead(root, DeadKinds::Callables, DeadScope::Prod);
    assert!(
        dead_callables.iter().any(|(_, s, _)| s == "min"),
        "predeclared min() in array_type length must not keep unrelated pkg.min alive: {:?}",
        dead_callables
    );
}

#[test]
fn test_rust_array_type_length_refs() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();

    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"arrdemo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        root.join("src/main.rs"),
        r#"const LIVE_LEN: usize = 4;
const EXPR_LEN: usize = 2;
const UNUSED_LEN: usize = 9;
const TEST_ONLY_LEN: usize = 3;

fn accept(a: [u8; LIVE_LEN], b: [u8; EXPR_LEN + 1]) -> usize {
    a.len() + b.len()
}

fn main() {
    let a: [u8; LIVE_LEN] = [0; 4];
    let b: [u8; EXPR_LEN + 1] = [0; 3];
    let _ = accept(a, b);
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn uses_test_only() {
        let _arr: [u8; TEST_ONLY_LEN] = [0; TEST_ONLY_LEN];
    }
}
"#,
    )
    .unwrap();

    let dead = run_dead(root, DeadKinds::Types, DeadScope::Prod);
    let has = |name: &str| dead.iter().any(|(_, s, _)| s == name);

    assert!(!has("LIVE_LEN"), "LIVE_LEN must stay live: {:?}", dead);
    assert!(!has("EXPR_LEN"), "EXPR_LEN must stay live: {:?}", dead);
    assert!(has("UNUSED_LEN"), "UNUSED_LEN must be dead: {:?}", dead);
    assert!(
        has("TEST_ONLY_LEN"),
        "TEST_ONLY_LEN used only in #[cfg(test)] must be dead: {:?}",
        dead
    );
}

#[test]
fn test_go_blank_var_type_assertions() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();

    fs::create_dir_all(root.join("pkg/db")).unwrap();
    fs::create_dir_all(root.join("cmd/app")).unwrap();
    fs::write(root.join("go.mod"), "module blankvardemo\n\ngo 1.24\n").unwrap();

    fs::write(
        root.join("pkg/db/db.go"),
        r#"package db

type Scanner interface {
	Scan(any) error
}

type ColumnMapperModel interface {
	Table() string
}

type RefArgModel interface {
	Ref()
}

type ValArgModel interface {
	Val()
}

type NewArgModel interface {
	New()
}

type Maybe[T any] struct {
	Val T
}

func (m *Maybe[T]) Scan(any) error { return nil }

type DeadImpl struct{}

func (d *DeadImpl) Scan(any) error { return nil }

type DeadGenericArg interface {
	Unused()
}

type DeadGeneric[T any] struct{}

func (d *DeadGeneric[T]) Scan(any) error { return nil }

type DeadNewArg interface {
	UnusedNew()
}

type DeadNewGeneric[T any] struct{}

func (d *DeadNewGeneric[T]) Scan(any) error { return nil }

// Live concrete/generic type keeps its assertion type arguments reachable.
var _ Scanner = (*Maybe[ColumnMapperModel])(nil)
var _ Scanner = &Maybe[RefArgModel]{}
var _ Scanner = Maybe[ValArgModel]{}
var _ Scanner = new(Maybe[NewArgModel])

// Dead concrete/generic types must NOT be revived by var _ assertions against a live interface.
var _ Scanner = (*DeadImpl)(nil)
var _ Scanner = (*DeadGeneric[DeadGenericArg])(nil)
var _ Scanner = new(DeadNewGeneric[DeadNewArg])
"#,
    )
    .unwrap();

    fs::create_dir_all(root.join("pkg/shadownew")).unwrap();
    fs::write(
        root.join("pkg/shadownew/shadow.go"),
        r#"package shadownew

type ShadowTarget struct{}

func new(x ShadowTarget) ShadowTarget { return x }

// Shadowed package function named new must still be treated as a runtime init call.
var _ = new(ShadowTarget{})
"#,
    )
    .unwrap();

    fs::write(
        root.join("cmd/app/main.go"),
        r#"package main

import "blankvardemo/pkg/db"

type CrossPkgArg interface {
	Cross()
}

var _ db.Scanner = (*db.Maybe[CrossPkgArg])(nil)

func main() {
	var m db.Maybe[int]
	_ = m.Scan(nil)
}
"#,
    )
    .unwrap();

    let dead = run_dead(root, DeadKinds::All, DeadScope::Prod);
    let has = |name: &str| dead.iter().any(|(_, s, _)| s == name);

    assert!(
        !has("ColumnMapperModel"),
        "ColumnMapperModel referenced in live Maybe var _ assertion must stay live: {:?}",
        dead
    );
    assert!(
        !has("RefArgModel"),
        "RefArgModel referenced in &Maybe[RefArgModel]{{}} var _ assertion must stay live: {:?}",
        dead
    );
    assert!(
        !has("ValArgModel"),
        "ValArgModel referenced in Maybe[ValArgModel]{{}} var _ assertion must stay live: {:?}",
        dead
    );
    assert!(
        !has("NewArgModel"),
        "NewArgModel referenced in new(Maybe[NewArgModel]) var _ assertion must stay live: {:?}",
        dead
    );
    assert!(
        !has("CrossPkgArg"),
        "CrossPkgArg referenced in cross-package var _ assertion must stay live: {:?}",
        dead
    );
    assert!(
        !has("ShadowTarget"),
        "ShadowTarget passed to shadowing package func new() must stay live: {:?}",
        dead
    );
    assert!(
        has("DeadImpl"),
        "DeadImpl asserted against live Scanner must stay dead: {:?}",
        dead
    );
    assert!(
        has("DeadGeneric"),
        "DeadGeneric asserted against live Scanner must stay dead: {:?}",
        dead
    );
    assert!(
        has("DeadGenericArg"),
        "DeadGenericArg used only in dead DeadGeneric assertion must stay dead: {:?}",
        dead
    );
    assert!(
        has("DeadNewGeneric"),
        "DeadNewGeneric asserted via builtin new() against live Scanner must stay dead: {:?}",
        dead
    );
    assert!(
        has("DeadNewArg"),
        "DeadNewArg used only in dead new(DeadNewGeneric[DeadNewArg]) assertion must stay dead: {:?}",
        dead
    );

    // Blast-radius callees of Maybe must NOT include the blank var _ assertion.
    let files = discover_files(root, &GlobSet::empty(), None).unwrap();
    let graph = CodeGraph::build_for_graph(root, &files, true).unwrap();
    let blast_opts = kagami::graph::blast::BlastOptions {
        depth: 2,
        direction: kagami::graph::blast::Direction::Callees,
        cross_lang: true,
        include_tests: false,
        include_env: false,
        include_docs: false,
    };
    let blast =
        kagami::graph::blast::analyze_blast_radius(&graph, "pkg/db/db.go", "Maybe", &blast_opts)
            .unwrap();
    assert!(
        !blast.impacts.iter().any(|i| i.symbol == "_"),
        "blast-radius callees of Maybe must not include reverse AssertionLink to _: {:?}",
        blast.impacts
    );
    let snap = CodeGraph::try_load_cached_snapshot(root, &files)
        .expect("expected warm GraphSnapshot after build_for_graph");
    let blast_snap =
        kagami::graph::blast::analyze_blast_snapshot(&snap, "pkg/db/db.go", "Maybe", &blast_opts)
            .unwrap();
    assert!(
        !blast_snap.impacts.iter().any(|i| i.symbol == "_"),
        "snapshot blast-radius callees of Maybe must not include _: {:?}",
        blast_snap.impacts
    );
}

#[test]
fn test_go_generic_method_type_parameter_constraints() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();

    fs::create_dir_all(root.join("pkg/constraints")).unwrap();
    fs::create_dir_all(root.join("cmd/app")).unwrap();
    fs::write(root.join("go.mod"), "module genmethoddemo\n\ngo 1.24\n").unwrap();

    fs::write(
        root.join("pkg/constraints/constraints.go"),
        r#"package constraints

type ExtQuery[Q any] interface {
	Scan(out ...any) error
}

type DeadExtQuery[Q any] interface {
	Scan(out ...any) error
}
"#,
    )
    .unwrap();

    fs::write(
        root.join("cmd/app/main.go"),
        r#"package main

import "genmethoddemo/pkg/constraints"

type hourQuery[Q any] interface {
	Select() Q
}

type unionElem interface {
	~string
}

type deadConstraint[Q any] interface {
	Never() Q
}

type extraParam struct{}

type hourGroups struct{}

type otherReceiver struct{}

func bodyHelper() error { return nil }
func noResultHelper() {}
func parenResultHelper() error { return nil }

func (g hourGroups) count[Q hourQuery[Q]](q Q, p extraParam) error {
	_ = q
	_ = p
	return bodyHelper()
}

func (g *hourGroups) countExt[Q constraints.ExtQuery[Q], R ~int | unionElem](q Q) error {
	_ = q
	return nil
}

func (g hourGroups) applyNoResult[Q hourQuery[Q]](q Q) {
	_ = q
	noResultHelper()
}

func (g hourGroups) applyParenResult[Q hourQuery[Q]](q Q) (int, error) {
	_ = q
	return 1, parenResultHelper()
}

func (g hourGroups) apply[T any](x T) error {
	_ = x
	return nil
}

func (o otherReceiver) apply(x int) error {
	_ = x
	return nil
}

func (g hourGroups) deadMethod[Q deadConstraint[Q], E constraints.DeadExtQuery[E]](q Q) error {
	_ = q
	return nil
}

func main() {
	var g hourGroups
	_ = g.count(nil, extraParam{})
	_ = g.countExt(nil)
	g.applyNoResult(nil)
	_, _ = g.applyParenResult(nil)
	_ = g.apply[int](1)
}
"#,
    )
    .unwrap();

    let dead = run_dead(root, DeadKinds::All, DeadScope::Prod);
    let has = |name: &str| dead.iter().any(|(_, s, _)| s == name);

    assert!(
        !has("hourQuery"),
        "hourQuery constraint on live generic method must stay live: {:?}",
        dead
    );
    assert!(
        !has("ExtQuery"),
        "qualified ExtQuery constraint on live generic method must stay live: {:?}",
        dead
    );
    assert!(
        !has("unionElem"),
        "unionElem constraint on live generic method must stay live: {:?}",
        dead
    );
    assert!(
        !has("extraParam"),
        "extraParam on live generic method must stay live: {:?}",
        dead
    );
    assert!(
        !has("bodyHelper"),
        "bodyHelper called inside live generic method must stay live: {:?}",
        dead
    );
    assert!(
        !has("noResultHelper"),
        "noResultHelper called inside result-free generic method must stay live: {:?}",
        dead
    );
    assert!(
        !has("parenResultHelper"),
        "parenResultHelper called inside parenthesized-result generic method must stay live: {:?}",
        dead
    );
    assert!(
        !has("hourGroups.count"),
        "live generic method must not be dead: {:?}",
        dead
    );
    assert!(
        !has("hourGroups.countExt"),
        "live pointer generic method must not be dead: {:?}",
        dead
    );
    assert!(
        !has("hourGroups.applyNoResult"),
        "live result-free generic method must not be dead: {:?}",
        dead
    );
    assert!(
        !has("hourGroups.applyParenResult"),
        "live parenthesized-result generic method must not be dead: {:?}",
        dead
    );
    assert!(
        !has("hourGroups.apply"),
        "explicitly instantiated generic method must not be dead: {:?}",
        dead
    );

    assert!(
        has("otherReceiver.apply"),
        "unrelated receiver method sharing name with explicit generic call must stay dead: {:?}",
        dead
    );
    assert!(
        has("hourGroups.deadMethod"),
        "unused generic method must be dead: {:?}",
        dead
    );
    assert!(
        has("deadConstraint"),
        "constraint only used on dead generic method must be dead: {:?}",
        dead
    );
    assert!(
        has("DeadExtQuery"),
        "qualified constraint only used on dead generic method must be dead: {:?}",
        dead
    );
}

#[test]
fn test_go_generic_method_swallowed_error_recovery() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();

    fs::write(root.join("go.mod"), "module genmethoderr\n\ngo 1.24\n").unwrap();
    fs::write(
        root.join("main.go"),
        r#"package main

type Column string

type hourGroup struct {
	answered int64
}

type hourGroups map[string]*hourGroup

type hourQuery[Q any] interface {
	Select(cols ...Column) Q
	Scan(out ...any) error
}

type secondConstraint interface {
	~int | ~string
}

type deadSecondConstraint interface {
	~float64
}

func inlineBodyHelper() error { return nil }
func secondBodyHelper() {}

func (g hourGroups) count[Q hourQuery[Q]](q Q, timeColumn Column, add func(*hourGroup)) error {
	var rows []struct {
		Hour string
	}
	if err := q.Select(timeColumn).Scan(&rows); err != nil {
		return err
	}
	add(&hourGroup{})
	return inlineBodyHelper()
}

type chartData struct {
	Today map[string]float64
}

func (g hourGroups) chart(value func(hourGroup) float64) chartData {
	_ = value(hourGroup{})
	return chartData{}
}

func (g hourGroups) second[T secondConstraint](x T, cb func(T)) struct{ v T } {
	cb(x)
	secondBodyHelper()
	return struct{ v T }{v: x}
}

func (g hourGroups) deadSecond[T deadSecondConstraint](x T, cb func(T)) error {
	cb(x)
	return nil
}

type deadAfter struct{}

type dummyQuery struct{}

func (d dummyQuery) Select(cols ...Column) dummyQuery { return d }
func (d dummyQuery) Scan(out ...any) error            { return nil }

func main() {
	calls := hourGroups{}
	var q dummyQuery
	_ = calls.count(q, Column("t"), func(g *hourGroup) { g.answered++ })
	_ = calls.chart(func(g hourGroup) float64 { return float64(g.answered) })
	_ = calls.second(42, func(v int) { _ = v })
}
"#,
    )
    .unwrap();

    let files = discover_files(root, &GlobSet::empty(), None).unwrap();
    let g = CodeGraph::build(root, &files, false).unwrap();
    let res = analyze_dead(
        &g,
        &DeadOptions {
            kinds: DeadKinds::All,
            scope: DeadScope::Prod,
            langs: None,
            allowlist: HashSet::new(),
            include_clusters: true,
            path_filter: None,
            exact_paths: None,
            min_confidence: Confidence::Heuristic,
        },
    );
    let dead: Vec<(String, usize)> = res
        .symbols
        .iter()
        .map(|s| (s.symbol.clone(), s.span.start_line))
        .collect();
    let has = |name: &str| dead.iter().any(|(n, _)| n == name);

    for live in [
        "hourQuery",
        "hourGroups.count",
        "inlineBodyHelper",
        "chartData",
        "hourGroups.chart",
        "secondConstraint",
        "hourGroups.second",
        "secondBodyHelper",
        "dummyQuery",
    ] {
        assert!(!has(live), "{live} must remain live: {:?}", dead);
    }

    assert!(
        has("hourGroups.deadSecond"),
        "unused generic method in recovered trailing slice must stay dead: {:?}",
        dead
    );
    assert!(
        has("deadSecondConstraint"),
        "constraint only used by unused generic method must stay dead: {:?}",
        dead
    );
    let dead_after = dead
        .iter()
        .find(|(n, _)| n == "deadAfter")
        .expect("deadAfter must be recovered and reported dead");
    assert_eq!(
        dead_after.1, 58,
        "recovered trailing symbol must preserve original 1-based line number: {:?}",
        dead
    );
}

#[test]
fn test_go_generic_method_recovery_order_sibling_block_and_unicode() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();

    fs::write(root.join("go.mod"), "module genmethodreview\n\ngo 1.24\n").unwrap();
    fs::write(
        root.join("main.go"),
        r#"package main

type Box struct{}

func (b Box) Ping() {}

type CustomTarget struct{}

func newSideEffectHelper() {}

var _ = new(CustomTarget{})

func earlyCaller() {
	lateBox.Ping()
}

type unicodeConstraint interface {
	~int
}

func unicodeBodyHelper() {}

func (b Box) café[T unicodeConstraint](x T, cb func(T)) error {
	cb(x)
	unicodeBodyHelper()
	return nil
}

type ShadowBox struct{}

func (s ShadowBox) Ping() {}

func (b Box) secondGeneric[T unicodeConstraint](x T) {
	var lateBox = ShadowBox{}
	_ = lateBox
	_ = x
}

func trailingBodyHelper() {}

func trailingAfterError() error {
	trailingBodyHelper()
	return nil
}

var lateBox = Box{}

func new(x CustomTarget) CustomTarget {
	_ = x
	newSideEffectHelper()
	return x
}

func main() {
	earlyCaller()
	_ = lateBox.café(1, func(v int) { _ = v })
	lateBox.secondGeneric(2)
	_ = trailingAfterError()
}
"#,
    )
    .unwrap();

    let dead = run_dead(root, DeadKinds::All, DeadScope::Prod);
    let has = |name: &str| dead.iter().any(|(_, s, _)| s == name);

    for live in [
        "Box",
        "Box.Ping",
        "lateBox",
        "CustomTarget",
        "new",
        "newSideEffectHelper",
        "unicodeConstraint",
        "Box.café",
        "unicodeBodyHelper",
        "Box.secondGeneric",
        "trailingAfterError",
        "trailingBodyHelper",
    ] {
        assert!(!has(live), "{live} must remain live: {:?}", dead);
    }
    assert!(
        has("ShadowBox.Ping"),
        "local var inside second generic method must not overwrite package var type: {:?}",
        dead
    );
}

#[test]
fn go_generic_method_split_across_sibling_nodes_keeps_constraint_and_trailing_decls_live() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    std::fs::write(root.join("go.mod"), "module example.com/test\n\ngo 1.22\n").unwrap();
    std::fs::write(
        root.join("charts.go"),
        r#"package main

type Column string

type hourGroup struct {
	count int
}

type hourGroups []hourGroup

type hourQuery[Q any] interface {
	Select(cols ...string) Q
	Scan(dest any) error
}

type queryImpl struct{}

func (q queryImpl) Select(cols ...string) queryImpl {
	_ = cols
	return q
}

func (q queryImpl) Scan(dest any) error {
	_ = dest
	return nil
}

func bodyHelper() {}

func (g hourGroups) count[Q hourQuery[Q]](q Q, timeColumn Column, add func(*hourGroup)) error {
	var rows []struct {
		Hour  int
		Count int
	}
	if err := q.Select(string(timeColumn)).Scan(&rows); err != nil {
		return err
	}
	for _, row := range rows {
		if row.Hour >= 0 && row.Hour < len(g) {
			add(&g[row.Hour])
		}
	}
	bodyHelper()
	return nil
}

func trailingHelper() {}

var trailingVar = 1

func main() {
	var g hourGroups
	_ = g.count(queryImpl{}, Column("ts"), func(h *hourGroup) {
		h.count += trailingVar
	})
	trailingHelper()
}
"#,
    )
    .unwrap();

    let dead = run_dead(root, DeadKinds::All, DeadScope::Prod);
    let has = |name: &str| dead.iter().any(|(_, s, _)| s == name);

    for live in [
        "Column",
        "hourGroup",
        "hourGroups",
        "hourQuery",
        "queryImpl",
        "queryImpl.Select",
        "queryImpl.Scan",
        "hourGroups.count",
        "bodyHelper",
        "trailingHelper",
        "trailingVar",
    ] {
        assert!(!has(live), "{live} must remain live: {:?}", dead);
    }

    // Also cover the exact multi-sibling split shape (expression_statement + ';' +
    // sibling block/for/return + ERROR '}') where no trailing '=' turns the node
    // into an assignment_statement.
    let dir2 = TempDir::new().unwrap();
    let root2 = dir2.path();
    std::fs::write(
        root2.join("go.mod"),
        "module example.com/test2\n\ngo 1.22\n",
    )
    .unwrap();
    std::fs::write(
        root2.join("charts_split.go"),
        r#"package main

type Col string

type bucket struct {
	n int
}

type buckets []bucket

type bucketQuery[Q any] interface {
	Select(cols ...string) Q
	Scan(dest any) error
}

type qImpl struct{}

func (q qImpl) Select(cols ...string) qImpl {
	_ = cols
	return q
}

func (q qImpl) Scan(dest any) error {
	_ = dest
	return nil
}

func splitBodyHelper() {}

func (b buckets) count[Q bucketQuery[Q]](q Q, col Col, add func(*bucket)) error {
	var rows []struct {
		Hour  int
		Count int
	}
	if err := q.Select(string(col)).Scan(&rows); err != nil {
		return err
	}
	for _, row := range rows {
		if row.Hour >= 0 && row.Hour < len(b) {
			add(&b[row.Hour])
		}
	}
	splitBodyHelper()
	return nil
}

func afterSplitFunc() {}

func main() {
	var b buckets
	_ = b.count(qImpl{}, Col("ts"), func(x *bucket) { x.n++ })
	afterSplitFunc()
}
"#,
    )
    .unwrap();

    let dead2 = run_dead(root2, DeadKinds::All, DeadScope::Prod);
    let has2 = |name: &str| dead2.iter().any(|(_, s, _)| s == name);
    for live in [
        "Col",
        "bucket",
        "buckets",
        "bucketQuery",
        "qImpl",
        "qImpl.Select",
        "qImpl.Scan",
        "buckets.count",
        "splitBodyHelper",
        "afterSplitFunc",
    ] {
        assert!(
            !has2(live),
            "{live} must remain live in split case: {:?}",
            dead2
        );
    }
}

#[test]
fn test_rust_format_macro_implicit_captures_keep_consts_live() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        r#"[package]
name = "fmt-capture-demo"
version = "0.1.0"
edition = "2021"
"#,
    )
    .unwrap();
    fs::write(
        root.join("src/main.rs"),
        r##"const VERSION: &str = "1.0.0";
const HELP: &str = "usage: demo";
const WIDTH: usize = 8;
const RAW_MSG: &str = "raw";
const NESTED_MSG: &str = "nested";
const ESCAPED_ONLY: &str = "never used";
const UNUSED_CONST: &str = "dead";
static LOWER_STATIC: &str = "lower";

fn main() {
    println!("{VERSION}");
    eprint!("{HELP:>WIDTH$}");
    let _ = format!(r#"{RAW_MSG:?} {{ESCAPED_ONLY}}"#);
    let _ = vec![format!("{NESTED_MSG} {LOWER_STATIC}")];
}
"##,
    )
    .unwrap();

    let dead = run_dead(root, DeadKinds::All, DeadScope::Prod);
    let has = |name: &str| dead.iter().any(|(_, s, _)| s == name);
    for live in [
        "VERSION",
        "HELP",
        "WIDTH",
        "RAW_MSG",
        "NESTED_MSG",
        "LOWER_STATIC",
    ] {
        assert!(
            !has(live),
            "{live} captured in format string must stay live: {:?}",
            dead
        );
    }
    assert!(
        has("ESCAPED_ONLY"),
        "escaped {{{{ESCAPED_ONLY}}}} must not keep const live: {:?}",
        dead
    );
    assert!(
        has("UNUSED_CONST"),
        "UNUSED_CONST should remain dead: {:?}",
        dead
    );
}

#[test]
fn test_ts_ambient_declare_global_and_module_refs_keep_types_live() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("src")).unwrap();

    fs::write(
        root.join("src/types.ts"),
        r#"export interface ImportedWindowApi {
    open(): void;
}

export interface NamespacedPayload {
    id: string;
}

export interface ModuleAugmentExt {
    tag: string;
}

export interface UnusedImportedType {
    nope: boolean;
}
"#,
    )
    .unwrap();

    fs::write(
        root.join("src/globals.ts"),
        r#"import type { ImportedWindowApi, ModuleAugmentExt } from "./types";
import type * as ns from "./types";

export interface LocalWindowBridge {
    ready: boolean;
}

export interface ExportedAmbientTarget {
    version: number;
}

export interface DeadLocalInterface {
    unused: string;
}

const runtimeConfig = { debug: false };

declare global {
    interface Window {
        __bridge?: LocalWindowBridge;
        __api?: ImportedWindowApi;
        __payload?: ns.NamespacedPayload;
        __cfg?: typeof runtimeConfig;
    }
}

declare module "external-lib" {
    interface ExternalOptions {
        ext?: ModuleAugmentExt;
    }
}

export declare const AMBIENT_TARGET: ExportedAmbientTarget;
"#,
    )
    .unwrap();

    let dead = run_dead(root, DeadKinds::All, DeadScope::Prod);
    let has = |name: &str| dead.iter().any(|(_, s, _)| s == name);

    for live in [
        "LocalWindowBridge",
        "ImportedWindowApi",
        "NamespacedPayload",
        "ModuleAugmentExt",
        "ExportedAmbientTarget",
        "runtimeConfig",
    ] {
        assert!(
            !has(live),
            "{live} referenced inside ambient declaration must stay live: {:?}",
            dead
        );
    }

    assert!(
        has("DeadLocalInterface"),
        "DeadLocalInterface should remain dead: {:?}",
        dead
    );
    assert!(
        has("UnusedImportedType"),
        "UnusedImportedType should remain dead: {:?}",
        dead
    );
}

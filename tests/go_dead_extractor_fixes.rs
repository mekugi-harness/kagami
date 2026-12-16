use globset::GlobSet;
use kagami::graph::CodeGraph;
use kagami::graph::dead::{DeadKinds, DeadOptions, DeadScope, analyze_dead};
use kagami::lang::extract_file;
use kagami::model::{Confidence, EdgeKind, Language, SymbolKind};
use kagami::walker::discover_files;
use std::collections::HashSet;
use std::fs;
use std::path::Path;
use tempfile::TempDir;

fn run_dead(root: &Path) -> Vec<(String, String, SymbolKind)> {
    let files = discover_files(root, &GlobSet::empty(), None).unwrap();
    let graph = CodeGraph::build(root, &files, false).unwrap();
    let report = analyze_dead(
        &graph,
        &DeadOptions {
            scope: DeadScope::Prod,
            langs: None,
            allowlist: HashSet::new(),
            include_clusters: true,
            path_filter: None,
            exact_paths: None,
            min_confidence: Confidence::Heuristic,
            kinds: DeadKinds::All,
        },
    );
    report
        .symbols
        .into_iter()
        .map(|s| (s.file, s.symbol, s.kind))
        .collect()
}

#[test]
fn test_go_variadic_spread_argument_refs() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("markers")).unwrap();
    fs::write(root.join("go.mod"), "module demo/vardemo\n\ngo 1.22\n").unwrap();

    fs::write(
        root.join("markers/markers.go"),
        r#"package markers

var RemoteMarker = []byte("END")
var UnusedRemoteMarker = []byte("NOPE")
"#,
    )
    .unwrap();

    fs::write(
        root.join("main.go"),
        r#"package main

import "demo/vardemo/markers"

var updateConsoleBeginMarker = []byte("BEGIN")
var fsWrappers = []string{"Open", "Create"}
var parenSlice = []string{"Read"}
var unusedSlice = []string{"Dead"}

func isFunc(fn string, pkg string, names ...string) bool {
	return len(names) > 0 && fn != "" && pkg != ""
}

func main() {
	var content []byte
	content = append(content, updateConsoleBeginMarker...)
	content = append(content, markers.RemoteMarker...)
	_ = isFunc("f", "os", fsWrappers...)
	_ = isFunc("f", "os", (parenSlice)...)
	_ = content
}
"#,
    )
    .unwrap();

    let dead = run_dead(root);
    let is_dead = |file: &str, sym: &str| dead.iter().any(|(f, s, _)| f == file && s == sym);

    assert!(
        !is_dead("main.go", "updateConsoleBeginMarker"),
        "variadic spread updateConsoleBeginMarker... should be live; dead={dead:?}"
    );
    assert!(
        !is_dead("main.go", "fsWrappers"),
        "variadic spread fsWrappers... should be live; dead={dead:?}"
    );
    assert!(
        !is_dead("main.go", "parenSlice"),
        "parenthesized variadic spread (parenSlice)... should be live; dead={dead:?}"
    );
    assert!(
        !is_dead("markers/markers.go", "RemoteMarker"),
        "qualified variadic spread markers.RemoteMarker... should be live; dead={dead:?}"
    );
    assert!(
        is_dead("main.go", "unusedSlice"),
        "unusedSlice should remain dead; dead={dead:?}"
    );
    assert!(
        is_dead("markers/markers.go", "UnusedRemoteMarker"),
        "UnusedRemoteMarker should remain dead; dead={dead:?}"
    );
}

#[test]
fn test_go_type_conversion_expression_refs() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("types")).unwrap();
    fs::write(root.join("go.mod"), "module demo/convdemo\n\ngo 1.22\n").unwrap();

    fs::write(
        root.join("types/types.go"),
        r#"package types

type RemoteAlias int
type UnusedRemoteAlias int
var RemoteSchema = "remote"
"#,
    )
    .unwrap();

    fs::write(
        root.join("main.go"),
        r#"package main

import "demo/convdemo/types"

type MyStr string
type MyElem byte
type UnusedType int

var schemaContent = "{}"
var rawBytes = []byte("abc")
var rawInt = 42
var unusedContent = "unused"

type store struct{}

func (s *store) Store(b []byte) {}

func main() {
	var currentSchema store
	currentSchema.Store([]byte(schemaContent))
	currentSchema.Store([]byte(types.RemoteSchema))
	_ = string(rawBytes)
	_ = MyStr(schemaContent)
	_ = []MyElem(rawBytes)
	_ = (*types.RemoteAlias)(&rawInt)
}
"#,
    )
    .unwrap();

    let dead = run_dead(root);
    let is_dead = |file: &str, sym: &str| dead.iter().any(|(f, s, _)| f == file && s == sym);

    assert!(
        !is_dead("main.go", "schemaContent"),
        "[]byte(schemaContent) operand should be live; dead={dead:?}"
    );
    assert!(
        !is_dead("types/types.go", "RemoteSchema"),
        "[]byte(types.RemoteSchema) qualified operand should be live; dead={dead:?}"
    );
    assert!(
        !is_dead("main.go", "rawBytes"),
        "string(rawBytes) / []MyElem(rawBytes) operand should be live; dead={dead:?}"
    );
    assert!(
        !is_dead("main.go", "MyStr"),
        "MyStr(...) conversion type should be live; dead={dead:?}"
    );
    assert!(
        !is_dead("main.go", "MyElem"),
        "[]MyElem(...) conversion element type should be live; dead={dead:?}"
    );
    assert!(
        !is_dead("types/types.go", "RemoteAlias"),
        "(*types.RemoteAlias)(...) conversion type should be live; dead={dead:?}"
    );
    assert!(
        !is_dead("main.go", "rawInt"),
        "(*types.RemoteAlias)(&rawInt) operand should be live; dead={dead:?}"
    );
    assert!(
        is_dead("main.go", "unusedContent"),
        "unusedContent should remain dead; dead={dead:?}"
    );
    assert!(
        is_dead("main.go", "UnusedType"),
        "UnusedType should remain dead; dead={dead:?}"
    );
    assert!(
        is_dead("types/types.go", "UnusedRemoteAlias"),
        "UnusedRemoteAlias should remain dead; dead={dead:?}"
    );
}

#[test]
fn test_go_method_vs_package_func_name_collision() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::write(root.join("go.mod"), "module demo/colldemo\n\ngo 1.22\n").unwrap();

    // Define method BEFORE package-level function of the same name in the same file,
    // and also test cross-file same-package method/function name collision.
    fs::write(
        root.join("service.go"),
        r#"package main

type Service struct{}

func (s *Service) logCreate(msg string) {
	logCreate(msg)
	logUpdate(msg)
}

func logCreate(msg string) {
	_ = msg
}

func (s *Service) logUpdate(msg string) {
	_ = msg
}

func unusedHelper() {}
"#,
    )
    .unwrap();

    fs::write(
        root.join("helpers.go"),
        r#"package main

func logUpdate(msg string) {
	_ = msg
}
"#,
    )
    .unwrap();

    fs::write(
        root.join("main.go"),
        r#"package main

func main() {
	var s Service
	s.logCreate("hello")
}
"#,
    )
    .unwrap();

    let dead = run_dead(root);
    let is_dead = |file: &str, sym: &str| dead.iter().any(|(f, s, _)| f == file && s == sym);

    assert!(
        !is_dead("service.go", "logCreate"),
        "same-file package-level func logCreate should be live when called unqualified from Service.logCreate; dead={dead:?}"
    );
    assert!(
        !is_dead("helpers.go", "logUpdate"),
        "same-package package-level func logUpdate should be live when called unqualified from Service.logCreate; dead={dead:?}"
    );
    assert!(
        is_dead("service.go", "Service.logUpdate"),
        "method Service.logUpdate should remain dead when only unqualified logUpdate() is called; dead={dead:?}"
    );
    assert!(
        is_dead("service.go", "unusedHelper"),
        "unusedHelper should remain dead; dead={dead:?}"
    );
}

#[test]
fn test_go_linkname_directives() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("pkga")).unwrap();
    fs::create_dir_all(root.join("pkgb")).unwrap();
    fs::write(root.join("go.mod"), "module demo/linkdemo\n\ngo 1.22\n").unwrap();

    fs::write(
        root.join("pkga/a.go"),
        r#"package pkga

import _ "unsafe"

//go:linkname Foo demo/linkdemo/pkgb.Foo
func Foo()

//go:linkname localBar pkgb.Bar
func localBar()

func PushTarget()

//go:linkname deadStub demo/linkdemo/pkgb.DeadImpl
func deadStub()

func Run() {
	Foo()
	localBar()
	PushTarget()
}
"#,
    )
    .unwrap();

    fs::write(
        root.join("pkgb/b.go"),
        r#"package pkgb

import _ "unsafe"

//go:linkname Foo demo/linkdemo/pkgb.Foo
func Foo() {}

//go:linkname implBar pkgb.Bar
func implBar() {}

//go:linkname implPush demo/linkdemo/pkga.PushTarget
func implPush() {}

func DeadImpl() {}
"#,
    )
    .unwrap();

    fs::write(
        root.join("main.go"),
        r#"package main

import "demo/linkdemo/pkga"

func main() {
	pkga.Run()
}
"#,
    )
    .unwrap();

    let dead = run_dead(root);
    let is_dead = |file: &str, sym: &str| dead.iter().any(|(f, s, _)| f == file && s == sym);

    assert!(
        !is_dead("pkgb/b.go", "Foo"),
        "pkgb.Foo linked from pkga.Foo should be live; dead={dead:?}"
    );
    assert!(
        !is_dead("pkgb/b.go", "implBar"),
        "pkgb.implBar sharing //go:linkname pkgb.Bar with pkga.localBar should be live; dead={dead:?}"
    );
    assert!(
        !is_dead("pkgb/b.go", "implPush"),
        "pkgb.implPush pushed to pkga.PushTarget should be live; dead={dead:?}"
    );
    assert!(
        is_dead("pkgb/b.go", "DeadImpl"),
        "uncalled linkname target DeadImpl should remain dead; dead={dead:?}"
    );
}

#[test]
fn test_go_generic_type_parameter_constraints() {
    // Unit-level ref check: func f[Q hourQuery[Q]](q Q) emits TypeRef to hourQuery.
    let src = r#"package main

type hourQuery[Q any] interface {
	Hours() Q
}

func f[Q hourQuery[Q]](q Q) Q {
	return q
}
"#;
    let ext = extract_file("main.go", Language::Go, src, "h1".into()).unwrap();
    assert!(
        ext.refs.iter().any(|r| {
            r.from_symbol_id.contains("::f@")
                && r.target_name == "hourQuery"
                && r.kind == EdgeKind::TypeRef
        }),
        "expected TypeRef from f to hourQuery; refs={:?}",
        ext.refs
    );

    // End-to-end dead analysis check for local + cross-package generic constraints and generic receiver methods.
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("constraints")).unwrap();
    fs::write(root.join("go.mod"), "module demo/gendemo\n\ngo 1.22\n").unwrap();

    fs::write(
        root.join("constraints/constraints.go"),
        r#"package constraints

type ExtQuery[Q any] interface {
	ID() Q
}

type UnusedExtQuery[Q any] interface {
	ID() Q
}
"#,
    )
    .unwrap();

    fs::write(
        root.join("main.go"),
        r#"package main

import "demo/gendemo/constraints"

type hourQuery[Q any] interface {
	Hours() Q
}

type unusedConstraint[Q any] interface {
	Hours() Q
}

type myHour int

func (m myHour) Hours() myHour { return m }
func (m myHour) ID() myHour    { return m }

type Box[Q hourQuery[Q]] struct {
	val Q
}

func (b *Box[Q]) Get() Q {
	return b.val
}

func f[Q hourQuery[Q]](q Q) Q {
	return q.Hours()
}

func g[Q constraints.ExtQuery[Q]](q Q) Q {
	return q.ID()
}

func main() {
	var h myHour
	_ = f(h)
	_ = g(h)
	b := Box[myHour]{val: h}
	_ = b.Get()
}
"#,
    )
    .unwrap();

    let dead = run_dead(root);
    let is_dead = |file: &str, sym: &str| dead.iter().any(|(f, s, _)| f == file && s == sym);

    assert!(
        !is_dead("main.go", "hourQuery"),
        "hourQuery referenced in type_parameters constraint should be live; dead={dead:?}"
    );
    assert!(
        !is_dead("constraints/constraints.go", "ExtQuery"),
        "cross-package constraints.ExtQuery referenced in type_parameters should be live; dead={dead:?}"
    );
    assert!(
        !is_dead("main.go", "Box"),
        "generic struct Box should be live; dead={dead:?}"
    );
    assert!(
        is_dead("main.go", "unusedConstraint"),
        "unusedConstraint should remain dead; dead={dead:?}"
    );
    assert!(
        is_dead("constraints/constraints.go", "UnusedExtQuery"),
        "UnusedExtQuery should remain dead; dead={dead:?}"
    );
}


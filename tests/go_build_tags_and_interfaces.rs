use kagami::config::KagamiConfig;
use kagami::graph::CodeGraph;
use kagami::graph::dead::{DeadKinds, DeadOptions, DeadScope, analyze_dead, analyze_dead_snapshot};
use kagami::model::Confidence;
use kagami::walker::discover_files;
use std::fs;

fn dead_opts(kinds: DeadKinds) -> DeadOptions {
    DeadOptions {
        scope: DeadScope::Prod,
        langs: None,
        allowlist: Default::default(),
        include_clusters: true,
        path_filter: None,
        exact_paths: None,
        min_confidence: Confidence::Heuristic,
        kinds,
    }
}

#[test]
fn go_build_tag_sibling_liveness_and_isolation() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir_all(root.join("cmd/app")).unwrap();
    fs::create_dir_all(root.join("proc")).unwrap();
    fs::create_dir_all(root.join("otherpkg")).unwrap();
    fs::create_dir_all(root.join("unconstrained")).unwrap();

    fs::write(root.join("go.mod"), "module demo\n\ngo 1.22\n").unwrap();

    // Build-tagged siblings in package `proc`:
    // process_linux.go calls same-file `findPidsInternal`; process_other.go and process_windows.go
    // define build-tagged siblings of `FindPids` and `findPidsInternal`.
    fs::write(
        root.join("proc/process_linux.go"),
        r#"//go:build linux

package proc

func FindPids() []int { return findPidsInternal() }
func findPidsInternal() []int { return linuxHelper() }
func linuxHelper() []int { return []int{1} }
func UnusedTagged() {}
"#,
    )
    .unwrap();

    fs::write(
        root.join("proc/process_other.go"),
        r#"//go:build !linux && !windows

package proc

func FindPids() []int { return findPidsInternal() }
func findPidsInternal() []int { return otherHelper() }
func otherHelper() []int { return nil }
func UnusedTagged() {}
"#,
    )
    .unwrap();

    fs::write(
        root.join("proc/process_windows.go"),
        r#"// +build windows

package proc

func FindPids() []int { return findPidsInternal() }
func findPidsInternal() []int { return windowsHelper() }
func windowsHelper() []int { return nil }
"#,
    )
    .unwrap();

    // Unrelated package with a build-tagged symbol of the same name must NOT become live.
    fs::write(
        root.join("otherpkg/other_linux.go"),
        r#"//go:build linux

package otherpkg

func FindPids() []int { return nil }
"#,
    )
    .unwrap();

    // Two unconstrained files in the same package must NOT equate symbols across files.
    fs::write(
        root.join("unconstrained/a.go"),
        r#"package unconstrained

func Run() { helper() }
func helper() {}
"#,
    )
    .unwrap();
    fs::write(
        root.join("unconstrained/b.go"),
        r#"package unconstrained

func helper() { deadUnconstrainedHelper() }
func deadUnconstrainedHelper() {}
"#,
    )
    .unwrap();

    fs::write(
        root.join("cmd/app/main.go"),
        r#"package main

import (
	"demo/proc"
	"demo/unconstrained"
)

func main() {
	_ = proc.FindPids()
	unconstrained.Run()
}
"#,
    )
    .unwrap();

    let ignores = KagamiConfig::default().build_ignore_globset().unwrap();
    let files = discover_files(root, &ignores, None).unwrap();
    let graph = CodeGraph::build(root, &files, false).unwrap();
    let opts = dead_opts(DeadKinds::Callables);

    // Verify both full CodeGraph and cached GraphSnapshot paths agree.
    let dead_full = analyze_dead(&graph, &opts);
    let snap = kagami::cache::GraphSnapshot::from_graph_parts(
        [0; 32],
        &graph.symbols,
        &graph.edges,
        &graph.interface_impls,
        &graph.unresolved_doc_links,
        &graph.file_doc_refs,
        &graph.go_build_tagged_files,
    )
    .unwrap();
    let dead_snap = analyze_dead_snapshot(&snap, &opts);

    for (label, report) in [("full", &dead_full), ("snapshot", &dead_snap)] {
        let is_dead = |file_suffix: &str, sym: &str| {
            report
                .symbols
                .iter()
                .any(|s| s.file.ends_with(file_suffix) && s.symbol == sym)
        };

        for (file, sym) in [
            ("proc/process_linux.go", "FindPids"),
            ("proc/process_linux.go", "findPidsInternal"),
            ("proc/process_linux.go", "linuxHelper"),
            ("proc/process_other.go", "FindPids"),
            ("proc/process_other.go", "findPidsInternal"),
            ("proc/process_other.go", "otherHelper"),
            ("proc/process_windows.go", "FindPids"),
            ("proc/process_windows.go", "findPidsInternal"),
            ("proc/process_windows.go", "windowsHelper"),
        ] {
            assert!(
                !is_dead(file, sym),
                "[{label}] expected {file}:{sym} to be live; dead={:?}",
                report.symbols
            );
        }

        // Unused build-tagged siblings stay dead.
        assert!(
            is_dead("proc/process_linux.go", "UnusedTagged"),
            "[{label}] expected UnusedTagged (linux) to stay dead"
        );
        assert!(
            is_dead("proc/process_other.go", "UnusedTagged"),
            "[{label}] expected UnusedTagged (other) to stay dead"
        );
        // Unrelated package with same symbol name stays dead.
        assert!(
            is_dead("otherpkg/other_linux.go", "FindPids"),
            "[{label}] expected otherpkg:FindPids to stay dead"
        );
        // Unconstrained duplicate file helper must NOT be equated.
        assert!(
            is_dead("unconstrained/b.go", "deadUnconstrainedHelper"),
            "[{label}] expected deadUnconstrainedHelper to stay dead"
        );
    }
}

#[test]
fn go_cstring_var_symmetry_with_build_tags() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir_all(root.join("cmd/app")).unwrap();
    fs::create_dir_all(root.join("cipher")).unwrap();

    fs::write(root.join("go.mod"), "module demo\n\ngo 1.22\n").unwrap();

    fs::write(
        root.join("cipher/names_cgo.go"),
        r#"//go:build cgo

package cipher

/*
#include <stdlib.h>
*/
import "C"

var Blowfish = C.CString("blowfish")
var UnusedCipher = C.CString("unused")
var UsedFlag = C.int(1)
"#,
    )
    .unwrap();

    fs::write(
        root.join("cipher/names_nocgo.go"),
        r#"//go:build !cgo

package cipher

var Blowfish = "blowfish"
var UnusedCipher = "unused"
var UsedFlag = 1
"#,
    )
    .unwrap();

    fs::write(
        root.join("cmd/app/main.go"),
        r#"package main

import "demo/cipher"

func main() {
	_ = cipher.Blowfish
	_ = cipher.UsedFlag
}
"#,
    )
    .unwrap();

    let ignores = KagamiConfig::default().build_ignore_globset().unwrap();
    let files = discover_files(root, &ignores, None).unwrap();
    let graph = CodeGraph::build(root, &files, false).unwrap();
    let report = analyze_dead(&graph, &dead_opts(DeadKinds::All));

    let is_dead = |file_suffix: &str, sym: &str| {
        report
            .symbols
            .iter()
            .any(|s| s.file.ends_with(file_suffix) && s.symbol == sym)
    };

    assert!(!is_dead("cipher/names_cgo.go", "Blowfish"));
    assert!(!is_dead("cipher/names_nocgo.go", "Blowfish"));
    assert!(!is_dead("cipher/names_cgo.go", "UsedFlag"));
    assert!(!is_dead("cipher/names_nocgo.go", "UsedFlag"));
    // Unused C.CString var must NOT be treated as an entrypoint; both cgo and !cgo variants are dead.
    assert!(
        is_dead("cipher/names_cgo.go", "UnusedCipher"),
        "expected cgo UnusedCipher to be dead; dead={:?}",
        report.symbols
    );
    assert!(
        is_dead("cipher/names_nocgo.go", "UnusedCipher"),
        "expected nocgo UnusedCipher to be dead; dead={:?}",
        report.symbols
    );
}

#[test]
fn go_stdlib_and_ecosystem_interfaces_are_rta_gated() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir_all(root.join("cmd/app")).unwrap();
    fs::create_dir_all(root.join("model")).unwrap();

    fs::write(root.join("go.mod"), "module demo\n\ngo 1.22\n").unwrap();

    fs::write(
        root.join("model/model.go"),
        r#"package model

type LiveModel struct{}

func (m *LiveModel) String() string { return "live" }
func (m *LiveModel) Error() string { return "err" }
func (m *LiveModel) Value() (any, error) { return valueHelper(), nil }
func (m *LiveModel) Scan(src any) error { return nil }
func (m *LiveModel) MarshalJSON() ([]byte, error) { return nil, nil }
func (m *LiveModel) UnmarshalJSON(b []byte) error { return nil }
func (m *LiveModel) MarshalText() ([]byte, error) { return nil, nil }
func (m *LiveModel) UnmarshalText(b []byte) error { return nil }
func (m *LiveModel) MarshalBinary() ([]byte, error) { return nil, nil }
func (m *LiveModel) UnmarshalBinary(b []byte) error { return nil }
func (m *LiveModel) MarshalXML(e any, start any) error { return nil }
func (m *LiveModel) UnmarshalXML(d any, start any) error { return nil }
func (m *LiveModel) MarshalYAML() (any, error) { return nil, nil }
func (m *LiveModel) UnmarshalYAML(n any) error { return nil }
func (m *LiveModel) MarshalZerologObject(e any) { zerologHelper() }
func (m *LiveModel) ServeHTTP(w any, r any) {}
func (m *LiveModel) LogValue() any { return nil }
func (m *LiveModel) Format(s any, verb rune) {}
func (m *LiveModel) Read(p []byte) (int, error) { return 0, nil }
func (m *LiveModel) Write(p []byte) (int, error) { return 0, nil }
func (m *LiveModel) Close() error { return nil }
func (m *LiveModel) GoString() string { return "LiveModel{}" }
func (m *LiveModel) Unwrap() error { return nil }
func (m *LiveModel) Is(target error) bool { return false }
func (m *LiveModel) As(target any) bool { return false }
func (m *LiveModel) UnusedCustomMethod() {}

func valueHelper() int { return 1 }
func zerologHelper() {}

type DeadModel struct{}

func (d *DeadModel) String() string { return deadStringHelper() }
func (d *DeadModel) MarshalZerologObject(e any) {}
func (d *DeadModel) Value() (any, error) { return nil, nil }
func (d *DeadModel) MarshalJSON() ([]byte, error) { return nil, nil }
func (d *DeadModel) ServeHTTP(w any, r any) {}
func deadStringHelper() string { return "dead" }
"#,
    )
    .unwrap();

    fs::write(
        root.join("cmd/app/main.go"),
        r#"package main

import "demo/model"

func main() {
	_ = &model.LiveModel{}
}
"#,
    )
    .unwrap();

    let ignores = KagamiConfig::default().build_ignore_globset().unwrap();
    let files = discover_files(root, &ignores, None).unwrap();
    let graph = CodeGraph::build(root, &files, false).unwrap();
    let report = analyze_dead(&graph, &dead_opts(DeadKinds::Callables));
    let is_dead = |sym: &str| report.symbols.iter().any(|s| s.symbol == sym);

    for live_sym in [
        "LiveModel.String",
        "LiveModel.Error",
        "LiveModel.Value",
        "LiveModel.Scan",
        "LiveModel.MarshalJSON",
        "LiveModel.UnmarshalJSON",
        "LiveModel.MarshalText",
        "LiveModel.UnmarshalText",
        "LiveModel.MarshalBinary",
        "LiveModel.UnmarshalBinary",
        "LiveModel.MarshalXML",
        "LiveModel.UnmarshalXML",
        "LiveModel.MarshalYAML",
        "LiveModel.UnmarshalYAML",
        "LiveModel.MarshalZerologObject",
        "LiveModel.ServeHTTP",
        "LiveModel.LogValue",
        "LiveModel.Format",
        "LiveModel.Read",
        "LiveModel.Write",
        "LiveModel.Close",
        "LiveModel.GoString",
        "LiveModel.Unwrap",
        "LiveModel.Is",
        "LiveModel.As",
        "valueHelper",
        "zerologHelper",
    ] {
        assert!(
            !is_dead(live_sym),
            "expected {live_sym} to be live; dead={:?}",
            report.symbols
        );
    }

    assert!(
        is_dead("LiveModel.UnusedCustomMethod"),
        "expected LiveModel.UnusedCustomMethod to stay dead"
    );

    // Dead receiver type's stdlib/ecosystem interface methods must stay DEAD (RTA-gated).
    for dead_sym in [
        "DeadModel.String",
        "DeadModel.MarshalZerologObject",
        "DeadModel.Value",
        "DeadModel.MarshalJSON",
        "DeadModel.ServeHTTP",
        "deadStringHelper",
    ] {
        assert!(
            is_dead(dead_sym),
            "expected {dead_sym} to stay dead (RTA-gated); dead={:?}",
            report.symbols
        );
    }
}

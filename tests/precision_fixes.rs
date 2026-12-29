use kagami::config::KagamiConfig;
use kagami::graph::CodeGraph;
use kagami::graph::dead::{DeadKinds, DeadOptions, DeadScope, analyze_dead};
use kagami::ir::IrNode;
use kagami::ir::similar::pair_similarity;
use kagami::lang;
use kagami::model::{Confidence, Language};
use kagami::walker::discover_files;
use std::fs;
use tempfile::TempDir;

#[test]
fn test_vite_spa_main_ts_links_svelte_app() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("src/lib")).unwrap();

    fs::write(
        root.join("src/main.ts"),
        "import { mount } from \"svelte\";\nimport App from \"./App.svelte\";\nimport { bootApp as start } from \"./lib/setup\";\n\nstart();\nmount(App, { target: rootEl });\n",
    ).unwrap();

    let tag_open = concat!("<", "script lang=\"ts\">");
    let tag_close = concat!("</", "script>");
    fs::write(
        root.join("src/App.svelte"),
        format!("{}\nimport Child from \"./Child.svelte\";\nfunction handleClick() {{}}\n{}\n<Child />\n<div>{{handleClick()}}</div>\n", tag_open, tag_close),
    ).unwrap();
    fs::write(
        root.join("src/Child.svelte"),
        format!(
            "{}\nfunction childWork() {{}}\nchildWork();\n{}\n<div>Hi</div>\n",
            tag_open, tag_close
        ),
    )
    .unwrap();
    fs::write(
        root.join("src/Orphan.svelte"),
        format!(
            "{}\nfunction orphanWork() {{}}\n{}\n<div>Orphan</div>\n",
            tag_open, tag_close
        ),
    )
    .unwrap();
    fs::write(
        root.join("src/lib/setup.ts"),
        "export function bootApp() {}\nexport function deadUtil() {}\n",
    )
    .unwrap();

    let ignores = KagamiConfig::default().build_ignore_globset().unwrap();
    let files = discover_files(root, &ignores, None).unwrap();
    let graph = CodeGraph::build(root, &files, false).unwrap();

    let has_resolved_app_edge = graph.edges.iter().any(|e| {
        e.file == "src/main.ts"
            && e.from.contains("<module>")
            && e.to.starts_with("src/App.svelte::App@")
            && e.confidence == Confidence::Resolved
    });
    assert!(
        has_resolved_app_edge,
        "expected Confidence::Resolved edge from src/main.ts::<module> to src/App.svelte::App"
    );

    let dead = analyze_dead(
        &graph,
        &DeadOptions {
            scope: DeadScope::Prod,
            langs: None,
            allowlist: Default::default(),
            include_clusters: true,
            path_filter: None,
            exact_paths: None,
            min_confidence: Confidence::Heuristic,
            kinds: DeadKinds::Callables,
        },
    );
    let has = |sym: &str| dead.symbols.iter().any(|s| s.symbol == sym);
    assert!(
        !has("App"),
        "App.svelte must be live via main.ts mount(App, ...)"
    );
    assert!(!has("Child"), "Child.svelte must be live via App.svelte");
    assert!(
        !has("handleClick"),
        "handleClick must be live via App.svelte template"
    );
    assert!(
        !has("childWork"),
        "childWork must be live via Child.svelte <module>"
    );
    assert!(
        !has("bootApp"),
        "bootApp must be live via aliased relative import start()"
    );
    assert!(has("Orphan"), "Orphan.svelte should be dead");
    assert!(has("deadUtil"), "deadUtil should be dead");
}

#[test]
fn test_go_cross_pkg_receiver_var_method_and_testsupport() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("internal/hints")).unwrap();
    fs::create_dir_all(root.join("internal/testsupport")).unwrap();
    fs::create_dir_all(root.join("custom_helpers")).unwrap();
    fs::create_dir_all(root.join("cmd/app")).unwrap();

    fs::write(
        root.join(".kagami.toml"),
        "test_paths = [\"custom_helpers/**\"]\n",
    )
    .unwrap();
    fs::write(
        root.join("internal/hints/hints.go"),
        "package hints\ntype SelectionHints struct{}\nfunc (h *SelectionHints) ActionAt() {}\nfunc (h *SelectionHints) UnusedAction() {}\n",
    ).unwrap();
    fs::write(
        root.join("internal/testsupport/fixture.go"),
        "package testsupport\nfunc MakeFixture() {}\n",
    )
    .unwrap();
    fs::write(
        root.join("custom_helpers/helper.go"),
        "package custom_helpers\nfunc CustomHelper() {}\n",
    )
    .unwrap();
    fs::write(
        root.join("cmd/app/main.go"),
        "package main\nimport \"demo.local/app/internal/hints\"\nfunc main() {\n    var receiverVar *hints.SelectionHints\n    receiverVar.ActionAt()\n}\n",
    ).unwrap();

    let cfg = KagamiConfig::load(root).unwrap();
    let ignores = cfg.build_ignore_globset().unwrap();
    let test_paths = cfg.build_test_paths_globset().unwrap();
    let files = discover_files(root, &ignores, None).unwrap();
    let mut graph = CodeGraph::build(root, &files, false).unwrap();
    if let Some(ref tp) = test_paths {
        graph.apply_test_paths(tp);
    }

    let dead = analyze_dead(
        &graph,
        &DeadOptions {
            scope: DeadScope::Prod,
            langs: None,
            allowlist: Default::default(),
            include_clusters: true,
            path_filter: None,
            exact_paths: None,
            min_confidence: Confidence::Heuristic,
            kinds: DeadKinds::Callables,
        },
    );
    let has = |sym: &str| dead.symbols.iter().any(|s| s.symbol == sym);
    assert!(
        !has("SelectionHints.ActionAt"),
        "cross-pkg receiver-var call must keep ActionAt alive"
    );
    assert!(
        has("SelectionHints.UnusedAction"),
        "uncalled method should be dead"
    );
    assert!(
        !has("MakeFixture"),
        "testsupport/ package must be classified as is_test: true"
    );
    assert!(
        !has("CustomHelper"),
        "test_paths glob in .kagami.toml must mark custom_helpers as is_test: true"
    );
}

#[test]
fn test_dead_min_confidence_filters_heuristic() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::write(
        root.join("main.go"),
        "package main\ntype Svc struct{}\nfunc (s *Svc) DynamicMethod() {}\nfunc UnusedFunc() {}\nfunc main() {}\n",
    ).unwrap();

    let ignores = KagamiConfig::default().build_ignore_globset().unwrap();
    let files = discover_files(root, &ignores, None).unwrap();
    let graph = CodeGraph::build(root, &files, false).unwrap();

    let all_dead = analyze_dead(
        &graph,
        &DeadOptions {
            scope: DeadScope::Prod,
            langs: None,
            allowlist: Default::default(),
            include_clusters: true,
            path_filter: None,
            exact_paths: None,
            min_confidence: Confidence::Heuristic,
            kinds: DeadKinds::Callables,
        },
    );
    assert_eq!(
        all_dead.total_dead,
        all_dead.unreferenced + all_dead.unreachable_clusters
    );
    assert!(
        all_dead
            .symbols
            .iter()
            .any(|s| s.symbol == "Svc.DynamicMethod" && s.confidence == Confidence::Heuristic)
    );
    assert!(
        all_dead
            .symbols
            .iter()
            .any(|s| s.symbol == "UnusedFunc" && s.confidence == Confidence::Resolved)
    );

    let resolved_only = analyze_dead(
        &graph,
        &DeadOptions {
            scope: DeadScope::Prod,
            langs: None,
            allowlist: Default::default(),
            include_clusters: true,
            path_filter: None,
            exact_paths: None,
            min_confidence: Confidence::Resolved,
            kinds: DeadKinds::Callables,
        },
    );
    assert_eq!(
        resolved_only.total_dead,
        resolved_only.unreferenced + resolved_only.unreachable_clusters
    );
    assert!(
        !resolved_only
            .symbols
            .iter()
            .any(|s| s.symbol == "Svc.DynamicMethod")
    );
    assert!(
        resolved_only
            .symbols
            .iter()
            .any(|s| s.symbol == "UnusedFunc")
    );

    let exact_only = analyze_dead(
        &graph,
        &DeadOptions {
            scope: DeadScope::Prod,
            langs: None,
            allowlist: Default::default(),
            include_clusters: true,
            path_filter: None,
            exact_paths: None,
            min_confidence: Confidence::Exact,
            kinds: DeadKinds::Callables,
        },
    );
    assert_eq!(exact_only.total_dead, 0);
}

#[test]
fn test_ts_richer_ir_lowering_and_equivalence() {
    let src_a = "async function processItems(items: number[], flag: boolean) {\n  try {\n    const mapped = mapItems(items, (x) => x + 1);\n    const payload = await fetchData({ mapped, list: [2, 5, ...mapped] });\n    return flag ? payload.ok : false;\n  } catch (err) {\n    throw err;\n  } finally {\n    cleanup();\n  }\n}\n";
    let src_b = "async function handleValues(vals: number[], active: boolean) {\n  try {\n    const mapped = mapItems(vals, (v) => v + 1);\n    const resp = await fetchData({ mapped: mapped, list: [3, 7, ...mapped] });\n    return active ? resp.ok : false;\n  } catch (e) {\n    throw e;\n  } finally {\n    cleanup();\n  }\n}\n";

    let ext_a = lang::extract_file("a.ts", Language::TypeScript, src_a, "a1".into()).unwrap();
    let ext_b = lang::extract_file("b.ts", Language::TypeScript, src_b, "b1".into()).unwrap();
    assert_eq!(ext_a.ir_funcs.len(), 1);
    assert_eq!(ext_b.ir_funcs.len(), 1);

    fn has_opaque(n: &IrNode) -> bool {
        match n {
            IrNode::Opaque(_) => true,
            IrNode::Seq(items) => items.iter().any(has_opaque),
            IrNode::Branch {
                cond,
                then_br,
                else_br,
            } => {
                has_opaque(cond)
                    || has_opaque(then_br)
                    || else_br.as_deref().map(has_opaque).unwrap_or(false)
            }
            IrNode::Call { args, .. } => args.iter().any(has_opaque),
            IrNode::Assign { val, .. }
            | IrNode::PropagateErr(val)
            | IrNode::UnOp { expr: val, .. }
            | IrNode::Member { obj: val, .. } => has_opaque(val),
            IrNode::Return(v) => v.as_deref().map(has_opaque).unwrap_or(false),
            IrNode::BinOp { lhs, rhs, .. } => has_opaque(lhs) || has_opaque(rhs),
            IrNode::Index { obj, idx } => has_opaque(obj) || has_opaque(idx),
            _ => false,
        }
    }

    assert!(
        !has_opaque(&ext_a.ir_funcs[0].body),
        "expected zero Opaque nodes, got {:?}",
        ext_a.ir_funcs[0].body
    );
    assert!(
        !has_opaque(&ext_b.ir_funcs[0].body),
        "expected zero Opaque nodes, got {:?}",
        ext_b.ir_funcs[0].body
    );
    let score = pair_similarity(&ext_a.ir_funcs[0], &ext_b.ir_funcs[0], false);
    assert!(
        score >= 0.95,
        "expected high similarity for equivalent TS funcs, got {}",
        score
    );
}

#[test]
fn test_review_fixes_default_export_shadowing_typeof_and_computed_key() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("src/worker")).unwrap();

    // Renamed default export + shadowed parameter + typeof type query + module path priority
    fs::write(
        root.join("src/worker.ts"),
        "export default function initialize() {}\nexport { run } from \"./impl\";\n",
    )
    .unwrap();
    fs::write(
        root.join("src/worker/index.ts"),
        "export function run() {}\n",
    )
    .unwrap();
    let tag_open = concat!("<", "script lang=\"ts\">");
    let tag_close = concat!("</", "script>");
    fs::write(
        root.join("src/UnusedComp.svelte"),
        format!(
            "{}\nfunction unusedWork() {{}}\n{}\n<div>No</div>\n",
            tag_open, tag_close
        ),
    )
    .unwrap();
    fs::write(
        root.join("src/main.ts"),
        "import start from \"./worker\";\nimport { run as launch } from \"./worker\";\nimport UnusedComp from \"./UnusedComp.svelte\";\ntype CompType = typeof UnusedComp;\nfunction preview(UnusedComp: unknown) { return UnusedComp; }\nstart();\nlaunch();\npreview(null);\n",
    ).unwrap();

    let ignores = KagamiConfig::default().build_ignore_globset().unwrap();
    let files = discover_files(root, &ignores, None).unwrap();
    let graph = CodeGraph::build(root, &files, false).unwrap();
    let dead = analyze_dead(
        &graph,
        &DeadOptions {
            scope: DeadScope::Prod,
            langs: None,
            allowlist: Default::default(),
            include_clusters: true,
            path_filter: None,
            exact_paths: None,
            min_confidence: Confidence::Heuristic,
            kinds: DeadKinds::Callables,
        },
    );
    let has = |file: &str, sym: &str| {
        dead.symbols
            .iter()
            .any(|s| s.file == file && s.symbol == sym)
    };
    assert!(
        !has("src/worker.ts", "initialize"),
        "renamed default import start() must keep initialize alive"
    );
    assert!(
        has("src/UnusedComp.svelte", "UnusedComp"),
        "typeof and shadowed param must not keep UnusedComp alive"
    );
    assert!(
        has("src/worker/index.ts", "run"),
        "import from ./worker must not falsely link worker/index.ts when worker.ts exists"
    );

    // Computed object key rename equivalence + spread vs non-spread distinction
    let c1 = "function f1(k: string, v: number) { return { [k]: v }; }\n";
    let c2 = "function f2(key: string, val: number) { return { [key]: val }; }\n";
    let ec1 = lang::extract_file("c1.ts", Language::TypeScript, c1, "c1".into()).unwrap();
    let ec2 = lang::extract_file("c2.ts", Language::TypeScript, c2, "c2".into()).unwrap();
    assert!(pair_similarity(&ec1.ir_funcs[0], &ec2.ir_funcs[0], false) >= 0.99);

    let s1 = "function g1(xs: number[]) { return send(...xs); }\n";
    let s2 = "function g2(xs: number[]) { return send(xs); }\n";
    let es1 = lang::extract_file("s1.ts", Language::TypeScript, s1, "s1".into()).unwrap();
    let es2 = lang::extract_file("s2.ts", Language::TypeScript, s2, "s2".into()).unwrap();
    assert!(pair_similarity(&es1.ir_funcs[0], &es2.ir_funcs[0], false) < 1.0);
}

#[test]
fn test_review_fixes_js_specifier_default_list_and_external_default() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("src")).unwrap();

    fs::write(root.join("src/esm.ts"), "export function esmRun() {}\n").unwrap();
    fs::write(
        root.join("src/list_def.ts"),
        "function listRun() {}\nexport { listRun as default };\n",
    )
    .unwrap();
    fs::write(
        root.join("src/wrapped.ts"),
        "function wrappedRun() {}\nexport default (wrappedRun);\n",
    )
    .unwrap();
    fs::write(
        root.join("src/unused_def.ts"),
        "export default function unusedLegacy() {}\n",
    )
    .unwrap();
    fs::write(
        root.join("src/main.ts"),
        "import extPkg from \"external-pkg\";\nimport { esmRun } from \"./esm.js\";\nimport listFn from \"./list_def\";\nimport wrappedFn from \"./wrapped\";\nextPkg();\nesmRun();\nlistFn();\nwrappedFn();\n",
    ).unwrap();

    let ignores = KagamiConfig::default().build_ignore_globset().unwrap();
    let files = discover_files(root, &ignores, None).unwrap();
    let graph = CodeGraph::build(root, &files, false).unwrap();
    let dead = analyze_dead(
        &graph,
        &DeadOptions {
            scope: DeadScope::Prod,
            langs: None,
            allowlist: Default::default(),
            include_clusters: true,
            path_filter: None,
            exact_paths: None,
            min_confidence: Confidence::Heuristic,
            kinds: DeadKinds::Callables,
        },
    );
    let has = |file: &str, sym: &str| {
        dead.symbols
            .iter()
            .any(|s| s.file == file && s.symbol == sym)
    };
    assert!(
        !has("src/esm.ts", "esmRun"),
        "./esm.js specifier must resolve to src/esm.ts"
    );
    assert!(
        !has("src/list_def.ts", "listRun"),
        "export {{ listRun as default }} must keep listRun alive"
    );
    assert!(
        !has("src/wrapped.ts", "wrappedRun"),
        "export default (wrappedRun) must keep wrappedRun alive"
    );
    assert!(
        has("src/unused_def.ts", "unusedLegacy"),
        "external default import must not keep unrelated local default export alive"
    );
}

#[test]
fn test_go_function_values_not_flagged_dead() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("cmd/app")).unwrap();
    fs::create_dir_all(root.join("internal/execscope")).unwrap();

    fs::write(
        root.join("internal/execscope/handlers.go"),
        r#"package execscope

type Painter struct {
	ActionLink func(string) string
}

func commandRunLink(s string) string { return s }
func readInterpreterFile(p string) string { return p }
func gnuSedArguments(a string) string { return a }
func bsdSedArguments(a string) string { return a }
func varDefaultHandler(a string) string { return a }
func retHandler(a string) string { return a }
func sliceHandlerA(a string) string { return a }
func sliceHandlerB(a string) string { return a }
func neverUsedFn(a string) string { return a }
func shadowedDeadFn(a string) string { return a }

var defaultHandler = varDefaultHandler

func pickReturned() func(string) string {
	return retHandler
}

func Run(useBSD bool) string {
	var p Painter
	p.ActionLink = commandRunLink
	read := readInterpreterFile
	parse := gnuSedArguments
	if useBSD {
		parse = bsdSedArguments
	}
	fns := []func(string) string{sliceHandlerA, sliceHandlerB}
	shadowedDeadFn := "local string, not the function"
	_ = shadowedDeadFn
	r := pickReturned()
	return p.ActionLink(read(parse(defaultHandler(r(fns[0]("x"))))))
}
"#,
    )
    .unwrap();

    fs::write(
        root.join("cmd/app/main.go"),
        r#"package main

import "demo/internal/execscope"

func main() {
	_ = execscope.Run(true)
}
"#,
    )
    .unwrap();

    let ignores = KagamiConfig::default().build_ignore_globset().unwrap();
    let files = discover_files(root, &ignores, None).unwrap();
    let graph = CodeGraph::build(root, &files, false).unwrap();
    let dead = analyze_dead(
        &graph,
        &DeadOptions {
            scope: DeadScope::Prod,
            langs: None,
            allowlist: Default::default(),
            include_clusters: true,
            path_filter: None,
            exact_paths: None,
            min_confidence: Confidence::Heuristic,
            kinds: DeadKinds::Callables,
        },
    );
    let is_dead = |sym: &str| dead.symbols.iter().any(|s| s.symbol == sym);

    for live_fn in [
        "commandRunLink",
        "readInterpreterFile",
        "gnuSedArguments",
        "bsdSedArguments",
        "varDefaultHandler",
        "retHandler",
        "sliceHandlerA",
        "sliceHandlerB",
    ] {
        assert!(
            !is_dead(live_fn),
            "Go function value {live_fn} must not be flagged dead; dead={:?}",
            dead.symbols
        );
    }
    assert!(
        is_dead("neverUsedFn"),
        "truly unused Go function must still be flagged dead"
    );
    assert!(
        is_dead("shadowedDeadFn"),
        "shadowed local variable must not keep dead function with same name alive"
    );
}

#[test]
fn test_go_interface_and_embedded_overrides_reachability() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("cmd/app")).unwrap();
    fs::create_dir_all(root.join("internal/srv")).unwrap();

    fs::write(
        root.join("internal/srv/srv.go"),
        r#"package srv

import (
	"net/http"
	"sync"
	"extparser/parser"
)

type Connector struct{}

func (c *Connector) ServeHTTP(w http.ResponseWriter, r *http.Request) {
	c.resource()
	refuse(w)
}

func (c *Connector) resource() {}
func refuse(w http.ResponseWriter) {}

type InputError struct{ msg string }
func (e *InputError) Error() string { return formatErr(e.msg) }
func (e *InputError) Unwrap() error { return nil }
func formatErr(s string) string { return s }

type DeadError struct{}
func (e *DeadError) Error() string { return deadErrHelper() }
func deadErrHelper() string { return "" }

type copyQuoteParser struct {
	parser.BlockParser
}

func (p *copyQuoteParser) Continue() int { return quoteHelper() }
func quoteHelper() int { return 1 }

type LockedCache struct {
	sync.Mutex
}

func (c *LockedCache) UnusedCacheMethod() {}

type Source interface {
	ActivityFacts() int
}

type UnusedIface interface {
	Ghost() int
}

type Entry struct{}

func (e Entry) ActivityFacts() int { return entryHelper() }
func (e Entry) Ghost() int { return 0 }
func entryHelper() int { return 42 }

type NativeAnswers struct{}

func (a NativeAnswers) PublicAnswer() string { return "unused" }

type SortItems []int
func (s SortItems) Len() int { return len(s) }
func (s SortItems) Less(i, j int) bool { return s[i] < s[j] }
func (s SortItems) Swap(i, j int) { s[i], s[j] = s[j], s[i] }

func Render(s Source) int { return s.ActivityFacts() }

func Start() {
	var _ http.Handler = &Connector{}
	_ = &InputError{msg: "bad"}
	_ = &copyQuoteParser{}
	_ = &LockedCache{}
	_ = NativeAnswers{}
	_ = SortItems{1, 2}
	_ = Render(Entry{})
}
"#,
    )
    .unwrap();

    fs::write(
        root.join("cmd/app/main.go"),
        r#"package main

import "demo/internal/srv"

func main() {
	srv.Start()
}
"#,
    )
    .unwrap();

    let ignores = KagamiConfig::default().build_ignore_globset().unwrap();
    let files = discover_files(root, &ignores, None).unwrap();
    let graph = CodeGraph::build(root, &files, false).unwrap();
    let dead = analyze_dead(
        &graph,
        &DeadOptions {
            scope: DeadScope::Prod,
            langs: None,
            allowlist: Default::default(),
            include_clusters: true,
            path_filter: None,
            exact_paths: None,
            min_confidence: Confidence::Heuristic,
            kinds: DeadKinds::Callables,
        },
    );
    let is_dead = |sym: &str| dead.symbols.iter().any(|s| s.symbol == sym);

    for live_sym in [
        "Connector.ServeHTTP",
        "Connector.resource",
        "refuse",
        "InputError.Error",
        "InputError.Unwrap",
        "formatErr",
        "copyQuoteParser.Continue",
        "quoteHelper",
        "Entry.ActivityFacts",
        "entryHelper",
        "SortItems.Len",
        "SortItems.Less",
        "SortItems.Swap",
    ] {
        assert!(
            !is_dead(live_sym),
            "Expected {live_sym} to be live via interface/embedded reachability; dead={:?}",
            dead.symbols
        );
    }

    for dead_sym in [
        "DeadError.Error",
        "deadErrHelper",
        "LockedCache.UnusedCacheMethod",
        "Entry.Ghost",
        "NativeAnswers.PublicAnswer",
    ] {
        assert!(
            is_dead(dead_sym),
            "Expected {dead_sym} to remain dead; dead={:?}",
            dead.symbols
        );
    }
}

#[test]
fn test_go_review_edge_cases_scoping_generics_promoted_and_grouped_vars() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("cmd/app")).unwrap();
    fs::create_dir_all(root.join("internal/edge")).unwrap();

    fs::write(
        root.join("internal/edge/edge.go"),
        r#"package edge

import (
	locks "sync"
)

func v() {}
func callback() {}
func selfShadowed() {}
func groupedCb() {}

var (
	groupedHandler = groupedCb
)

type Box[T any] struct{ Val T }
func (b Box[T]) MarshalJSON() ([]byte, error) { return boxHelper(), nil }
func boxHelper() []byte { return nil }

type AliasedLock struct {
	locks.Mutex
}
func (a *AliasedLock) DeadAfterAliasedMutex() {}

type Service interface {
	Start()
	Stop()
}

type Base struct{}
func (b *Base) Start() { baseStartHelper() }
func baseStartHelper() {}

type Worker struct {
	Base
}
func (w *Worker) Stop() {}

type ProdPartial struct{}
func (p *ProdPartial) PartialA() {}

type PartialIface interface {
	PartialA()
	PartialB()
}

func useService(s Service) { _ = s }
func usePartial(p PartialIface) { _ = p }

func Run(items []int) {
	callbacks := map[string]func(){"run": v}
	callbacks["run"]()
	for callback := range items {
		_ = callback
	}
	fn := callback
	fn()
	selfShadowed := selfShadowed
	selfShadowed()
	groupedHandler()
	_ = Box[int]{Val: 1}
	_ = &AliasedLock{}
	useService(&Worker{})
	usePartial(nil)
	_ = &ProdPartial{}
}
"#,
    )
    .unwrap();

    fs::write(
        root.join("internal/edge/edge_test.go"),
        r#"package edge

func (p *ProdPartial) PartialB() {}
"#,
    )
    .unwrap();

    fs::write(
        root.join("cmd/app/main.go"),
        r#"package main

import "demo/internal/edge"

func main() {
	edge.Run([]int{1})
}
"#,
    )
    .unwrap();

    let ignores = KagamiConfig::default().build_ignore_globset().unwrap();
    let files = discover_files(root, &ignores, None).unwrap();
    let graph = CodeGraph::build(root, &files, false).unwrap();
    let dead = analyze_dead(
        &graph,
        &DeadOptions {
            scope: DeadScope::Prod,
            langs: None,
            allowlist: Default::default(),
            include_clusters: true,
            path_filter: None,
            exact_paths: None,
            min_confidence: Confidence::Heuristic,
            kinds: DeadKinds::Callables,
        },
    );
    let is_dead = |sym: &str| dead.symbols.iter().any(|s| s.symbol == sym);

    for live_sym in [
        "v",
        "callback",
        "selfShadowed",
        "groupedCb",
        "Box.MarshalJSON",
        "boxHelper",
        "Base.Start",
        "baseStartHelper",
        "Worker.Stop",
    ] {
        assert!(
            !is_dead(live_sym),
            "Expected {live_sym} to be live; dead={:?}",
            dead.symbols
        );
    }
    for dead_sym in ["AliasedLock.DeadAfterAliasedMutex", "ProdPartial.PartialA"] {
        assert!(
            is_dead(dead_sym),
            "Expected {dead_sym} to remain dead; dead={:?}",
            dead.symbols
        );
    }
}

#[test]
fn test_go_chained_struct_embedded_and_cross_pkg_field_method_calls() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("internal/ui")).unwrap();
    fs::create_dir_all(root.join("internal/launch")).unwrap();
    fs::create_dir_all(root.join("cmd/app")).unwrap();

    fs::write(root.join("go.mod"), "module demo\n\ngo 1.24\n").unwrap();

    // Structs with overloaded method names (Update, Key, Render, Mouse)
    // across single-hop, multi-hop, embedded field, slice/map, and return-value chains.
    fs::write(
        root.join("internal/ui/components.go"),
        r#"package ui

type BTWDock struct{}
func (b *BTWDock) Update() { btwUpdateHelper() }
func (b *BTWDock) Key()    { btwKeyHelper() }
func (b *BTWDock) Render() { btwRenderHelper() }
func btwUpdateHelper() {}
func btwKeyHelper()    {}
func btwRenderHelper() {}

type Menu struct{}
func (m *Menu) Update() { menuUpdateHelper() }
func menuUpdateHelper() {}

type Dialog struct{}
func (d *Dialog) Key()   { dialogKeyHelper() }
func (d *Dialog) Mouse() { dialogMouseHelper() }
func dialogKeyHelper()   {}
func dialogMouseHelper() {}

type ContentDialog struct {
	Dialog
}
func (d *ContentDialog) Key()   { d.Dialog.Key() }
func (d *ContentDialog) Mouse() { d.Dialog.Mouse() }

type Item struct{}
func (i *Item) RenderIndexed() { itemIndexedHelper() }
func (i *Item) RenderRanged()  { itemRangedHelper() }
func itemIndexedHelper() {}
func itemRangedHelper()  {}

type Transcript struct{}
func (t *Transcript) Render() { transcriptRenderHelper() }
func transcriptRenderHelper() {}

type Main struct {
	BTW   *BTWDock
	Menu  *Menu
	Items []*Item
}
func (m *Main) Update() {
	m.Menu.Update()
	m.BTW.Update()
}
func (m *Main) Render() {
	m.BTW.Render()
	m.Items[0].RenderIndexed()
	for _, it := range m.Items {
		it.RenderRanged()
	}
}

type Attachment struct {
	Main *Main
}

type FrameInput struct {
	Main   *Main
	Dialog *ContentDialog
}
func (in FrameInput) displayedTranscript() *Transcript {
	return &Transcript{}
}
func (in FrameInput) Handle(anyVal any) {
	// Single-hop field calls
	in.Dialog.Key()
	in.Dialog.Mouse()
	// Local var initialized from struct field, then chained field call
	main, dlg := in.Main, in.Dialog
	main.BTW.Key()
	_ = dlg
	// Direct field call on receiver
	in.Main.Render()
	// Method-return chain
	in.displayedTranscript().Render()
	// Type assertion chain
	if cd, ok := anyVal.(*ContentDialog); ok {
		cd.Dialog.Key()
	}
}

func NewAttachment() *Attachment {
	return &Attachment{Main: &Main{BTW: &BTWDock{}, Menu: &Menu{}}}
}

// Truly unused structs/methods (including overloaded names) MUST remain dead.
type UnusedDock struct{}
func (u *UnusedDock) Update() {}
func (u *UnusedDock) Key()    {}
func (u *UnusedDock) Render() {}

type ComposerOperation struct{}
func (c *ComposerOperation) ClientLocal() {}

type NativeAnswers struct{}
func (n *NativeAnswers) PublicAnswer() {}
"#,
    )
    .unwrap();

    // Cross-package struct field chain: r.terminal (type *ui.Attachment) -> u.Main.Update()
    fs::write(
        root.join("internal/launch/renderer.go"),
        r#"package launch

import "demo/internal/ui"

type Renderer struct {
	terminal *ui.Attachment
}

func (r *Renderer) Step() {
	u := r.terminal
	u.Main.Update()
	// Function-return chain across packages
	ui.NewAttachment().Main.Render()
	in := ui.FrameInput{Main: u.Main, Dialog: &ui.ContentDialog{}}
	in.Handle(nil)
}

func Run() {
	r := &Renderer{terminal: ui.NewAttachment()}
	r.Step()
}
"#,
    )
    .unwrap();

    fs::write(
        root.join("cmd/app/main.go"),
        r#"package main

import "demo/internal/launch"

func main() {
	launch.Run()
}
"#,
    )
    .unwrap();

    let ignores = KagamiConfig::default().build_ignore_globset().unwrap();
    let files = discover_files(root, &ignores, None).unwrap();
    let graph = CodeGraph::build(root, &files, false).unwrap();
    let dead = analyze_dead(
        &graph,
        &DeadOptions {
            scope: DeadScope::Prod,
            langs: None,
            allowlist: Default::default(),
            include_clusters: true,
            path_filter: None,
            exact_paths: None,
            min_confidence: Confidence::Heuristic,
            kinds: DeadKinds::Callables,
        },
    );
    let is_dead = |sym: &str| dead.symbols.iter().any(|s| s.symbol == sym);
    let has_resolved_call = |from_qname: &str, to_qname: &str| {
        graph.edges.iter().any(|e| {
            e.kind == kagami::model::EdgeKind::Calls
                && e.confidence == Confidence::Resolved
                && graph
                    .symbols
                    .get(&e.from)
                    .map(|s| s.qualified_name.as_str())
                    == Some(from_qname)
                && graph.symbols.get(&e.to).map(|s| s.qualified_name.as_str()) == Some(to_qname)
        })
    };

    for (caller, callee) in [
        ("Main.Update", "BTWDock.Update"),
        ("Main.Update", "Menu.Update"),
        ("Main.Render", "BTWDock.Render"),
        ("Main.Render", "Item.RenderIndexed"),
        ("Main.Render", "Item.RenderRanged"),
        ("FrameInput.Handle", "ContentDialog.Key"),
        ("FrameInput.Handle", "ContentDialog.Mouse"),
        ("FrameInput.Handle", "BTWDock.Key"),
        ("FrameInput.Handle", "Main.Render"),
        ("FrameInput.Handle", "Transcript.Render"),
        ("ContentDialog.Key", "Dialog.Key"),
        ("ContentDialog.Mouse", "Dialog.Mouse"),
        ("Renderer.Step", "Main.Update"),
        ("Renderer.Step", "Main.Render"),
    ] {
        assert!(
            has_resolved_call(caller, callee),
            "Expected Resolved call edge {caller} -> {callee}"
        );
    }

    for live_sym in [
        "BTWDock.Update",
        "BTWDock.Key",
        "BTWDock.Render",
        "btwUpdateHelper",
        "btwKeyHelper",
        "btwRenderHelper",
        "Menu.Update",
        "menuUpdateHelper",
        "ContentDialog.Key",
        "ContentDialog.Mouse",
        "Dialog.Key",
        "Dialog.Mouse",
        "dialogKeyHelper",
        "dialogMouseHelper",
        "Main.Update",
        "Main.Render",
        "Item.RenderIndexed",
        "Item.RenderRanged",
        "itemIndexedHelper",
        "itemRangedHelper",
        "Transcript.Render",
        "transcriptRenderHelper",
    ] {
        assert!(
            !is_dead(live_sym),
            "Expected {live_sym} to be resolved and live; dead={:?}",
            dead.symbols
        );
    }

    for dead_sym in [
        "UnusedDock.Update",
        "UnusedDock.Key",
        "UnusedDock.Render",
        "ComposerOperation.ClientLocal",
        "NativeAnswers.PublicAnswer",
    ] {
        assert!(
            is_dead(dead_sym),
            "Expected truly unused {dead_sym} to remain dead; dead={:?}",
            dead.symbols
        );
    }
}

#[test]
fn test_go_receiver_chain_review_edge_cases() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("internal/cases")).unwrap();
    fs::create_dir_all(root.join("cmd/app")).unwrap();

    fs::write(root.join("go.mod"), "module demo\n\ngo 1.24\n").unwrap();

    fs::write(
        root.join("internal/cases/cases.go"),
        r#"package cases

import "time"

// 1. var _, worker = pair() must preserve result index 1 for worker
type First struct{}
func (f *First) Run() {}

type Second struct{}
func (s *Second) Run() {}

func pair() (*First, *Second) { return &First{}, &Second{} }

// 2. Shadowed factory parameter must not resolve to package build()
func build() *OldTarget { return &OldTarget{} }

func useShadowedFactory(build func() interface{ Exec() }) {
	build().Exec()
}

// 3. Shadowing local with unsupported type must mask outer receiver type
type OuterCfg struct {
	Worker *OuterWorker
}

func useShadowedCfg(cfg *OuterCfg) {
	_ = cfg
	fn := func(cfg struct{ Worker interface{ Work() } }) {
		cfg.Worker.Work()
	}
	fn(struct{ Worker interface{ Work() } }{})
}

// 4. Explicit anonymous interface var must not lock to initializer's concrete type
func useAnonIface() {
	var runner interface{ Ping() } = ImplA{}
	runner = ImplB{}
	runner.Ping()
}

// 5. Blank field _ time.Time must not act as an external embed
type BlankHolder struct {
	_ time.Time
}
func (b *BlankHolder) UnusedReload() {}

// 6. Callable field shadowing promoted method must block Base.Make
type BaseFactory struct{}
func (b *BaseFactory) Make() *First { return &First{} }

type WrapperFactory struct {
	BaseFactory
	Make func() *Second
}

// 7. Range assignment (=) and same-block reused local (:=) preserve existing receiver types
type Job struct{}
func (j *Job) Process() {}

func useRangeAndChan(jobs chan *Job) {
	var job *Job
	for job = range jobs {
		job.Process()
	}
	job, ok := <-jobs
	if ok {
		job.Process()
	}
}

func RunAll() {
	var _, worker = pair()
	worker.Run()
	useShadowedFactory(func() interface{ Exec() } { return nil })
	useShadowedCfg(&OuterCfg{})
	useAnonIface()
	_ = &BlankHolder{}
	w := &WrapperFactory{}
	_ = w.Make()
	useRangeAndChan(nil)
}
"#,
    )
    .unwrap();

    fs::write(
        root.join("internal/cases/impls.go"),
        r#"package cases

type ImplA struct{}
func (a ImplA) Ping() {}

type ImplB struct{}
func (b ImplB) Ping() {}

type OldTarget struct{}
func (o *OldTarget) Exec() {}

type NewTarget struct{}
func (n *NewTarget) Exec() {}

type OuterWorker struct{}
func (w *OuterWorker) Work() {}

type InnerWorker struct{}
func (w *InnerWorker) Work() {}
"#,
    )
    .unwrap();

    fs::write(
        root.join("internal/cases/cases_test.go"),
        r#"package cases

func (s *Second) TestHelperMethod() {}

func TestCallsHelper() {
	s := &Second{}
	s.TestHelperMethod()
}
"#,
    )
    .unwrap();

    fs::write(
        root.join("cmd/app/main.go"),
        r#"package main

import "demo/internal/cases"

func main() {
	cases.RunAll()
}
"#,
    )
    .unwrap();

    let ignores = KagamiConfig::default().build_ignore_globset().unwrap();
    let files = discover_files(root, &ignores, None).unwrap();
    let graph = CodeGraph::build(root, &files, false).unwrap();
    let dead = analyze_dead(
        &graph,
        &DeadOptions {
            scope: DeadScope::Prod,
            langs: None,
            allowlist: Default::default(),
            include_clusters: true,
            path_filter: None,
            exact_paths: None,
            min_confidence: Confidence::Heuristic,
            kinds: DeadKinds::Callables,
        },
    );
    let is_dead = |sym: &str| dead.symbols.iter().any(|s| s.symbol == sym);
    let has_resolved_call = |from_qname: &str, to_qname: &str| {
        graph.edges.iter().any(|e| {
            e.kind == kagami::model::EdgeKind::Calls
                && e.confidence == Confidence::Resolved
                && graph
                    .symbols
                    .get(&e.from)
                    .map(|s| s.qualified_name.as_str())
                    == Some(from_qname)
                && graph.symbols.get(&e.to).map(|s| s.qualified_name.as_str()) == Some(to_qname)
        })
    };

    assert!(has_resolved_call("RunAll", "Second.Run"));
    assert!(!has_resolved_call("RunAll", "First.Run"));
    assert!(!has_resolved_call("RunAll", "BaseFactory.Make"));
    assert!(!has_resolved_call("useShadowedFactory", "OldTarget.Exec"));
    assert!(!has_resolved_call("useShadowedCfg", "OuterWorker.Work"));
    assert!(!has_resolved_call("useAnonIface", "ImplA.Ping"));
    assert!(has_resolved_call("useRangeAndChan", "Job.Process"));
    assert!(has_resolved_call(
        "TestCallsHelper",
        "Second.TestHelperMethod"
    ));

    for dead_sym in ["First.Run", "BlankHolder.UnusedReload", "BaseFactory.Make"] {
        assert!(
            is_dead(dead_sym),
            "Expected {dead_sym} to remain dead; dead={:?}",
            dead.symbols
        );
    }
}

fn analyze_rust_dead(root: &std::path::Path) -> kagami::graph::dead::DeadReport {
    let cfg = KagamiConfig::default();
    let ignore = cfg.build_ignore_globset().unwrap();
    let files = kagami::walker::discover_files(root, &ignore, None).unwrap();
    let graph = CodeGraph::build(root, &files, false).unwrap();
    analyze_dead(
        &graph,
        &DeadOptions {
            scope: DeadScope::Prod,
            langs: Some(std::collections::HashSet::from([Language::Rust])),
            allowlist: std::collections::HashSet::new(),
            include_clusters: true,
            path_filter: None,
            exact_paths: None,
            min_confidence: Confidence::Heuristic,
            kinds: DeadKinds::Callables,
        },
    )
}

#[test]
fn test_rust_function_value_refs_and_shadowing() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let src_dir = root.join("crate-a/src");
    fs::create_dir_all(&src_dir).unwrap();

    fs::write(
        src_dir.join("main.rs"),
        r#"
fn internal_error(e: String) -> String { e }
fn is_retryable(x: &i32) -> bool { *x > 0 }
fn serialize_enum(v: i32) -> Option<String> { Some(v.to_string()) }
fn valid_row(r: &i32) -> bool { *r != 0 }
fn helper_val(x: i32) -> i32 { x + 1 }
fn arr_cb() {}
fn tup_cb() {}
fn field_cb() {}
fn parse_item<T>(x: T) -> T { x }
fn default_port() -> u16 { 8080 }
fn init_global() -> i32 { 42 }
fn inner_shadow() {}

fn shadowed_fn() {}
fn never_used() {}
fn only_used_in_test() {}
fn only_used_in_tokio_test() {}
fn only_used_in_cfg_test_mod() {}

#[derive(serde::Deserialize)]
struct Config {
    #[serde(default = "default_port")]
    port: u16,
}

struct Handler {
    cb: fn(),
}

static GLOBAL: LazyLock<i32> = LazyLock::new(init_global);

fn use_cb(f: fn()) { f(); }

fn main() {
    let _ = Err::<i32, String>("e".into()).map_err(internal_error);
    let nums = vec![1, 2, 3];
    let _ = nums.iter().any(is_retryable);
    let _ = Some(1).and_then(serialize_enum);
    let mut rows = vec![1, 0, 2];
    rows.retain(valid_row);
    let _ = rows.into_iter().filter(valid_row).map(parse_item::<i32>).count();
    let f = helper_val;
    let _ = f(1);
    let _arr: [fn(); 1] = [arr_cb];
    let _tup = (tup_cb,);
    let _h = Handler { cb: field_cb };
    let _c = Config { port: 0 };
    let _g = *GLOBAL;

    let shadowed_fn = 123;
    let _ = shadowed_fn;

    {
        let inner_shadow = 99;
        let _ = inner_shadow;
    }
    use_cb(inner_shadow);
}

#[test]
fn unit_test_only() {
    let _ = Some(1).map(|_| only_used_in_test);
}

#[tokio::test(flavor = "multi_thread")]
async fn async_test_only() {
    only_used_in_tokio_test();
}

#[cfg(test)]
mod tests {
    use super::*;
    fn helper() {
        only_used_in_cfg_test_mod();
    }
}
"#,
    )
    .unwrap();

    let dead = analyze_rust_dead(root);

    let is_dead = |sym: &str| dead.symbols.iter().any(|s| s.symbol == sym);
    for live_sym in [
        "internal_error",
        "is_retryable",
        "serialize_enum",
        "valid_row",
        "helper_val",
        "arr_cb",
        "tup_cb",
        "field_cb",
        "parse_item",
        "default_port",
        "init_global",
        "inner_shadow",
    ] {
        assert!(
            !is_dead(live_sym),
            "Expected {live_sym} to be live; dead={:?}",
            dead.symbols
        );
    }
    for dead_sym in [
        "shadowed_fn",
        "never_used",
        "only_used_in_test",
        "only_used_in_tokio_test",
        "only_used_in_cfg_test_mod",
    ] {
        assert!(
            is_dead(dead_sym),
            "Expected {dead_sym} to remain dead; dead={:?}",
            dead.symbols
        );
    }
}

#[test]
fn test_rust_macro_invocations_and_macro_rules_token_trees() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let src_dir = root.join("crate-m/src");
    fs::create_dir_all(&src_dir).unwrap();

    fs::write(
        src_dir.join("main.rs"),
        r#"
struct Inner;
impl Inner {
    fn poll_step(&self) {}
}

struct Stats {
    inner: Inner,
}
impl Stats {
    fn new() -> Self { Self { inner: Inner } }
    fn saved_percent(&self) -> f64 { 50.0 }
    fn report(&self) {
        tracing::debug!(saved = self.saved_percent(), "stats");
        tokio::select! {
            _ = self.inner.poll_step() => handle_select(cb_in_macro),
        }
    }
}

fn handle_select(cb: fn()) { cb(); }
fn cb_in_macro() {}
fn dead_in_test_macro() {}
fn dead_macro_target() {}

struct RemoteBoard;
impl RemoteBoard {
    fn new() -> Self { Self }
    fn call(&self) {}
}

macro_rules! operation {
    ($m:ident) => {
        fn $m(&self) {
            self.call();
        }
    };
}

trait Board {
    fn create(&self);
}

impl Board for RemoteBoard {
    operation!(create);
}

macro_rules! test_only_macro {
    () => {
        dead_macro_target();
    };
}

fn main() {
    let s = Stats::new();
    s.report();
    let _b = RemoteBoard::new();
}

#[test]
fn macro_test_only() {
    tracing::info!(val = dead_in_test_macro());
    test_only_macro!();
}
"#,
    )
    .unwrap();

    let dead = analyze_rust_dead(root);

    let is_dead = |sym: &str| dead.symbols.iter().any(|s| s.symbol == sym);
    for live_sym in [
        "Stats::saved_percent",
        "Inner::poll_step",
        "handle_select",
        "cb_in_macro",
        "RemoteBoard::call",
    ] {
        assert!(
            !is_dead(live_sym),
            "Expected {live_sym} to be live; dead={:?}",
            dead.symbols
        );
    }
    for dead_sym in ["dead_in_test_macro", "dead_macro_target"] {
        assert!(
            is_dead(dead_sym),
            "Expected {dead_sym} to remain dead; dead={:?}",
            dead.symbols
        );
    }
}

#[test]
fn test_rust_cfg_sibling_definitions() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let src_dir = root.join("crate-cfg/src");
    fs::create_dir_all(&src_dir).unwrap();

    fs::write(
        src_dir.join("main.rs"),
        r#"
struct Daemon;
impl Daemon {
    fn new() -> Self { Self }

    #[cfg(any(unix, windows))]
    fn managed_version(&self) -> Option<String> { Some("1.0".into()) }

    #[cfg(not(any(unix, windows)))]
    fn managed_version(&self) -> Option<String> { None }
}

#[cfg(unix)]
fn platform_open() {}

#[cfg(windows)]
fn platform_open() {}

#[cfg(unix)]
fn unused_cfg() {}

#[cfg(not(unix))]
fn unused_cfg() {}

#[cfg(unix)]
fn test_only_cfg() {}

#[cfg(not(unix))]
fn test_only_cfg() {}

fn main() {
    let d = Daemon::new();
    let _ = d.managed_version();
    platform_open();
}

#[test]
fn call_cfg_in_test() {
    test_only_cfg();
}
"#,
    )
    .unwrap();

    let dead = analyze_rust_dead(root);

    let dead_count = |sym: &str| dead.symbols.iter().filter(|s| s.symbol == sym).count();
    assert_eq!(
        dead_count("Daemon::managed_version"),
        0,
        "dead={:?}",
        dead.symbols
    );
    assert_eq!(dead_count("platform_open"), 0, "dead={:?}", dead.symbols);
    assert_eq!(
        dead_count("unused_cfg"),
        2,
        "both unused cfg siblings should be dead"
    );
    assert_eq!(
        dead_count("test_only_cfg"),
        2,
        "both test-only cfg siblings should be dead"
    );
}

#[test]
fn test_rust_receiver_chains_traits_and_smart_pointers() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let src_dir = root.join("crate-r/src");
    fs::create_dir_all(&src_dir).unwrap();

    fs::write(
        src_dir.join("auth.rs"),
        r#"
pub fn connect() {}
pub fn unused_auth() {}
"#,
    )
    .unwrap();

    fs::write(
        src_dir.join("widget_ext.rs"),
        r#"
impl super::SplitWidget {
    pub fn part_b(&self) {
        self.part_a();
    }
}
"#,
    )
    .unwrap();

    fs::write(
        src_dir.join("main.rs"),
        r#"
mod auth;
mod widget_ext;

struct UnloadingState;
impl UnloadingState {
    fn new() -> Self { Self }
    fn should_unload_now(&mut self) -> bool { true }
}

struct ProcessExecManager;
impl ProcessExecManager {
    fn connection_closed(&self) {}
}

struct ProcessExecProcessor {
    mgr: Arc<ProcessExecManager>,
}
impl ProcessExecProcessor {
    fn connection_closed(&self) {
        self.mgr.connection_closed();
    }
}

struct MessageProcessor {
    exec: Arc<ProcessExecProcessor>,
}
impl MessageProcessor {
    fn new() -> Self { Self { exec: Arc::new(ProcessExecProcessor { mgr: Arc::new(ProcessExecManager) }) } }
    fn connection_closed(&self) {
        self.exec.connection_closed();
    }
}

struct UnrelatedProcessor;
impl UnrelatedProcessor {
    fn connection_closed(&self) {}
}

struct LiveStruct;
impl LiveStruct {
    fn new() -> Self { Self }
    fn helper() {}
}
impl Drop for LiveStruct {
    fn drop(&mut self) {
        Self::helper();
    }
}
impl std::fmt::Display for LiveStruct {
    fn fmt(&self, _f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { Ok(()) }
}

struct DeadStruct;
impl Drop for DeadStruct {
    fn drop(&mut self) {}
}

trait LiveTrait {
    fn execute(&self);
}
trait DeadTrait {
    fn never_called(&self);
}
impl LiveTrait for LiveStruct {
    fn execute(&self) {}
}
impl LiveTrait for DeadStruct {
    fn execute(&self) {}
}
impl DeadTrait for LiveStruct {
    fn never_called(&self) {}
}

struct InnerTarget;
impl InnerTarget {
    fn deref_method(&self) {}
}
struct Wrapper(InnerTarget);
impl Wrapper {
    fn new() -> Self { Self(InnerTarget) }
}
impl std::ops::Deref for Wrapper {
    type Target = InnerTarget;
    fn deref(&self) -> &Self::Target { &self.0 }
}

pub struct SplitWidget;
impl SplitWidget {
    fn new() -> Self { Self }
    pub fn part_a(&self) {}
}

fn use_trait(t: &dyn LiveTrait) {
    t.execute();
}

async fn run() {
    let state = Arc::new(Mutex::new(UnloadingState::new()));
    let mut guard = state.lock().await;
    let _ = guard.should_unload_now();

    let processor = Arc::new(MessageProcessor::new());
    processor.connection_closed();

    let live = LiveStruct::new();
    use_trait(&live);

    let w = Wrapper::new();
    w.deref_method();

    let sw = SplitWidget::new();
    sw.part_b();

    auth::connect();
}

fn main() {
    let _ = run();
}
"#,
    )
    .unwrap();

    let dead = analyze_rust_dead(root);

    let is_dead = |sym: &str| dead.symbols.iter().any(|s| s.symbol == sym);
    for live_sym in [
        "UnloadingState::should_unload_now",
        "MessageProcessor::connection_closed",
        "ProcessExecProcessor::connection_closed",
        "ProcessExecManager::connection_closed",
        "LiveStruct::drop",
        "LiveStruct::helper",
        "LiveStruct::fmt",
        "LiveStruct::execute",
        "InnerTarget::deref_method",
        "SplitWidget::part_a",
        "SplitWidget::part_b",
        "connect",
    ] {
        assert!(
            !is_dead(live_sym),
            "Expected {live_sym} to be live; dead={:?}",
            dead.symbols
        );
    }
    for dead_sym in [
        "UnrelatedProcessor::connection_closed",
        "DeadStruct::drop",
        "DeadStruct::execute",
        "LiveStruct::never_called",
        "unused_auth",
    ] {
        assert!(
            is_dead(dead_sym),
            "Expected {dead_sym} to remain dead; dead={:?}",
            dead.symbols
        );
    }
}

#[test]
fn test_rust_review_edge_cases() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let src_dir = root.join("src");
    let tests_dir = root.join("tests");
    fs::create_dir_all(&src_dir).unwrap();
    fs::create_dir_all(&tests_dir).unwrap();

    fs::write(
        src_dir.join("remote.rs"),
        r#"
pub struct Worker;
impl Worker {
    pub fn remote_run(&self) {}
}
"#,
    )
    .unwrap();

    fs::write(
        tests_dir.join("smoke.rs"),
        r#"
fn smoke() {
    root_test_only_fn();
}
"#,
    )
    .unwrap();

    fs::write(
        src_dir.join("main.rs"),
        r#"
mod remote;

fn accepts(_x: i32) -> bool { true }
fn arm_shadowed() {}
fn mut_shadowed() {}
fn root_test_only_fn() {}
fn cli_feature_fn() {}
fn test_named_feature_fn() {}
const fn buf_capacity() -> usize { 8 }
fn rep_helper() {}

struct Registry<T>(std::marker::PhantomData<T>);
impl<T> Registry<T> {
    fn install() {}
}

type Buffer = [u8; buf_capacity()];

struct Worker;
impl Worker {
    fn new() -> Self { Self }
    fn run(&self) {}
}

trait UnusedTask {
    fn run(&self);
}
impl UnusedTask for Worker {
    fn run(&self) {}
}

struct Job;
impl Job {
    fn exec(&self) {}
}
struct Loader;
impl Loader {
    fn new() -> Self { Self }
    fn load(&self) -> Job { Job }
}

trait Display {}
struct Status;
impl Status {
    fn new() -> Self { Self }
}
impl std::fmt::Display for Status {
    fn fmt(&self, _f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { Ok(()) }
}

macro_rules! call_many {
    ($($x:expr),*) => {
        $(
            let _ = $x;
            rep_helper();
        )*
    };
}

#[cfg(any(test, feature = "cli"))]
fn run_cli_entry() {
    cli_feature_fn();
}

#[cfg(feature = "test")]
fn run_test_feature_entry() {
    test_named_feature_fn();
}

#[cfg(test,)]
fn trailing_comma_test_only() {}

mod mod_a {
    #[cfg(unix)]
    pub fn scoped_cfg() {}
}
mod mod_b {
    #[cfg(unix)]
    pub fn scoped_cfg() {}
}

fn start_remote(w: remote::Worker) {
    w.remote_run();
}

fn main() {
    match 1 {
        arm_shadowed if accepts(arm_shadowed) => {
            let _ = arm_shadowed;
        }
        _ => {}
    }
    let (mut mut_shadowed,) = (1,);
    let _ = mut_shadowed;
    Registry::<i32>::install();
    let _b: Buffer = [0; 8];
    let w = Worker::new();
    w.run();
    let loader = Loader::new();
    loader.load().exec();
    let _s = Status::new();
    call_many!(1, 2);
    run_cli_entry();
    run_test_feature_entry();
    mod_a::scoped_cfg();
    start_remote(remote::Worker);
}
"#,
    )
    .unwrap();

    let dead = analyze_rust_dead(root);
    let is_dead = |sym: &str| dead.symbols.iter().any(|s| s.symbol == sym);

    for live_sym in [
        "accepts",
        "Registry::install",
        "buf_capacity",
        "Job::exec",
        "Status::fmt",
        "rep_helper",
        "cli_feature_fn",
        "test_named_feature_fn",
        "Worker::remote_run",
        "trailing_comma_test_only",
    ] {
        assert!(
            !is_dead(live_sym),
            "Expected {live_sym} to be live; dead={:?}",
            dead.symbols
        );
    }
    for dead_sym in ["arm_shadowed", "mut_shadowed", "root_test_only_fn"] {
        assert!(
            is_dead(dead_sym),
            "Expected {dead_sym} to remain dead; dead={:?}",
            dead.symbols
        );
    }
    // Inherent Worker::run is live, while UnusedTask::run on Worker must remain dead.
    let dead_worker_runs: Vec<_> = dead
        .symbols
        .iter()
        .filter(|s| s.symbol == "Worker::run")
        .collect();
    assert_eq!(
        dead_worker_runs.len(),
        1,
        "Only trait impl Worker::run should be dead; got {:?}",
        dead_worker_runs
    );
    // mod_a::scoped_cfg is live; mod_b::scoped_cfg must remain dead (not grouped across inline mods).
    let dead_scoped_cfgs: Vec<_> = dead
        .symbols
        .iter()
        .filter(|s| s.symbol == "scoped_cfg")
        .collect();
    assert_eq!(
        dead_scoped_cfgs.len(),
        1,
        "Only mod_b::scoped_cfg should be dead; got {:?}",
        dead_scoped_cfgs
    );
}

#[test]
fn test_rust_bare_call_method_shadowing_and_aliased_use() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("src/main.rs"),
        r#"
struct PidBackend;

impl PidBackend {
    fn terminate_process(&self, pid: u32) {
        terminate_process(pid);
    }

    fn dead_method(&self) {}
}

#[cfg(unix)]
fn terminate_process(_pid: u32) {}

#[cfg(not(any(unix, windows)))]
fn terminate_process(_pid: u32) {}

#[cfg(windows)]
fn force_terminate_process(_pid: u32) {}

#[cfg(windows)]
use force_terminate_process as terminate_process;

struct ConfigManager;

impl ConfigManager {
    fn apply_runtime(&self) {
        apply_runtime();
    }
}

fn apply_runtime() {}
fn never_called() {}
fn prod_test_only_fn() {}
fn prod_test_only_aliased() {}

#[cfg(test)]
mod tests {
    use super::prod_test_only_aliased as test_alias;
    use super::prod_test_only_fn;

    #[test]
    fn exercises_prod_only_in_tests() {
        prod_test_only_fn();
        test_alias();
    }
}

fn main() {
    let b = PidBackend;
    b.terminate_process(42);
    let c = ConfigManager;
    c.apply_runtime();
}
"#,
    )
    .unwrap();

    let dead = analyze_rust_dead(root);
    let is_dead = |sym: &str| dead.symbols.iter().any(|s| s.symbol == sym);

    for live_sym in [
        "PidBackend::terminate_process",
        "terminate_process",
        "force_terminate_process",
        "ConfigManager::apply_runtime",
        "apply_runtime",
    ] {
        assert!(
            !is_dead(live_sym),
            "Expected {live_sym} to be live; dead={:?}",
            dead.symbols
        );
    }
    for dead_sym in [
        "PidBackend::dead_method",
        "never_called",
        "prod_test_only_fn",
        "prod_test_only_aliased",
    ] {
        assert!(
            is_dead(dead_sym),
            "Expected {dead_sym} to remain dead; dead={:?}",
            dead.symbols
        );
    }
}

#[test]
fn test_rust_cargo_crate_name_mapping_and_pub_use_reexports() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("crates/app-server-daemon/src/backend")).unwrap();
    fs::create_dir_all(root.join("crates/cli/src")).unwrap();
    fs::create_dir_all(root.join("crates/cli/tests")).unwrap();

    fs::write(
        root.join("crates/app-server-daemon/Cargo.toml"),
        r#"
[package]
name = "codex-app-server-daemon"
version = "0.1.0"

[lib]
name = "codex_app_server_daemon"
path = "src/lib.rs"
"#,
    )
    .unwrap();
    fs::write(
        root.join("crates/app-server-daemon/src/lib.rs"),
        r#"
pub mod backend;
pub mod launch;
pub mod transport;

pub use backend::stderr_log::stderr_writer;
pub use launch::start_with_features;
pub use launch::unused_reexported_fn;
pub use transport::start_control_socket_acceptor;

pub fn run() {}
"#,
    )
    .unwrap();
    fs::write(
        root.join("crates/app-server-daemon/src/launch.rs"),
        r#"
pub fn start_with_features() {}
pub fn unused_reexported_fn() {}
"#,
    )
    .unwrap();
    fs::write(
        root.join("crates/app-server-daemon/src/backend/mod.rs"),
        "pub mod stderr_log;\n",
    )
    .unwrap();
    fs::write(
        root.join("crates/app-server-daemon/src/backend/stderr_log.rs"),
        "pub fn stderr_writer() {}\n",
    )
    .unwrap();
    fs::write(
        root.join("crates/app-server-daemon/src/transport.rs"),
        "pub fn start_control_socket_acceptor() {}\n",
    )
    .unwrap();
    fs::write(
        root.join("crates/cli/Cargo.toml"),
        "[package]\nname = \"codex-cli\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(
        root.join("crates/cli/src/main.rs"),
        r#"
use codex_app_server_daemon::stderr_writer;

fn main() {
    codex_app_server_daemon::run();
    codex_app_server_daemon::start_with_features();
    stderr_writer();
}
"#,
    )
    .unwrap();
    fs::write(
        root.join("crates/cli/tests/integration_test.rs"),
        r#"
#[test]
fn only_tests_call_acceptor() {
    codex_app_server_daemon::start_control_socket_acceptor();
}
"#,
    )
    .unwrap();

    let dead = analyze_rust_dead(root);
    let is_dead = |sym: &str| dead.symbols.iter().any(|s| s.symbol == sym);

    for live_sym in ["run", "start_with_features", "stderr_writer"] {
        assert!(
            !is_dead(live_sym),
            "Expected {live_sym} to be live; dead={:?}",
            dead.symbols
        );
    }
    for dead_sym in ["start_control_socket_acceptor", "unused_reexported_fn"] {
        assert!(
            is_dead(dead_sym),
            "Expected {dead_sym} to remain dead; dead={:?}",
            dead.symbols
        );
    }
}

#[test]
fn test_rust_for_loop_mut_ref_and_iterator_closure_inference() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("src/main.rs"),
        r#"
struct SelectionAccumulator<'a> {
    tag: &'a str,
}

impl<'a> SelectionAccumulator<'a> {
    fn new(tag: &'a str) -> Self {
        Self { tag }
    }

    fn wants(&self) -> bool {
        !self.tag.is_empty()
    }

    fn accept(&mut self) {}

    fn finish(self) {}

    fn unused_method(&self) {}
}

fn maybe_acc() -> Option<SelectionAccumulator<'static>> {
    Some(SelectionAccumulator::new("x"))
}

fn main() {
    let mut states: Vec<SelectionAccumulator<'_>> = vec![SelectionAccumulator::new("a")];
    if states.iter().any(|state| state.wants()) {
        for state in &mut states {
            state.accept();
        }
    }
    let _done: Vec<()> = states.into_iter().map(|state| state.finish()).collect();
    if let Some(mut acc) = maybe_acc() {
        acc.accept();
    }
}
"#,
    )
    .unwrap();

    let dead = analyze_rust_dead(root);
    let is_dead = |sym: &str| dead.symbols.iter().any(|s| s.symbol == sym);

    for live_sym in [
        "SelectionAccumulator::new",
        "SelectionAccumulator::wants",
        "SelectionAccumulator::accept",
        "SelectionAccumulator::finish",
    ] {
        assert!(
            !is_dead(live_sym),
            "Expected {live_sym} to be live; dead={:?}",
            dead.symbols
        );
    }
    assert!(
        is_dead("SelectionAccumulator::unused_method"),
        "Expected unused_method to remain dead; dead={:?}",
        dead.symbols
    );
}

#[test]
fn test_rust_type_alias_wrapper_receiver_chains() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("src/main.rs"),
        r#"
use std::sync::Arc;

struct EnrollmentState;

impl EnrollmentState {
    fn new() -> Self {
        Self
    }

    fn lock_for_request(&self) {}

    fn record_retry_after(&self) {}

    fn ping(&self) {}

    fn unused_method(&self) {}

    fn test_only_method(&self) {}
}

type CurrentEnrollment = Arc<EnrollmentState>;
type StateList = Vec<EnrollmentState>;

struct Session {
    current_enrollment: CurrentEnrollment,
}

impl Session {
    fn start_pairing(&self) {
        self.current_enrollment.lock_for_request();
    }
}

fn connect(current_enrollment: &CurrentEnrollment) {
    current_enrollment.record_retry_after();
}

fn ping_all(mut list: StateList) {
    for s in &mut list {
        s.ping();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calls_test_only_method() {
        let e: CurrentEnrollment = Arc::new(EnrollmentState::new());
        e.test_only_method();
    }
}

fn main() {
    let e: CurrentEnrollment = Arc::new(EnrollmentState::new());
    connect(&e);
    let s = Session { current_enrollment: e };
    s.start_pairing();
    ping_all(vec![EnrollmentState::new()]);
}
"#,
    )
    .unwrap();

    let dead = analyze_rust_dead(root);
    let is_dead = |sym: &str| dead.symbols.iter().any(|s| s.symbol == sym);

    for live_sym in [
        "EnrollmentState::new",
        "EnrollmentState::lock_for_request",
        "EnrollmentState::record_retry_after",
        "EnrollmentState::ping",
        "Session::start_pairing",
    ] {
        assert!(
            !is_dead(live_sym),
            "Expected {live_sym} to be live; dead={:?}",
            dead.symbols
        );
    }
    for dead_sym in [
        "EnrollmentState::unused_method",
        "EnrollmentState::test_only_method",
    ] {
        assert!(
            is_dead(dead_sym),
            "Expected {dead_sym} to remain dead; dead={:?}",
            dead.symbols
        );
    }
}

#[test]
fn test_rust_batch2_review_edge_cases() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("crates/custom-lib/src")).unwrap();
    fs::create_dir_all(root.join("crates/app/src")).unwrap();

    // Custom [lib].path = "src/api.rs" + sibling src/main.rs
    fs::write(
        root.join("crates/custom-lib/Cargo.toml"),
        r#"
[package]
name = "custom-lib"
version = "0.1.0"

[lib]
name = "custom_lib"
path = "src/api.rs"
"#,
    )
    .unwrap();
    fs::write(
        root.join("crates/custom-lib/src/api.rs"),
        r#"
pub mod backend;
pub use backend::start as run;
"#,
    )
    .unwrap();
    fs::write(
        root.join("crates/custom-lib/src/backend.rs"),
        "pub fn start() {}\n",
    )
    .unwrap();
    fs::write(
        root.join("crates/custom-lib/src/main.rs"),
        "fn run() {}\nfn main() {}\n",
    )
    .unwrap();

    fs::write(
        root.join("crates/app/Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(root.join("crates/app/src/spare.rs"), "pub fn run() {}\n").unwrap();
    fs::write(root.join("crates/app/src/real.rs"), "pub fn run() {}\n").unwrap();
    fs::write(root.join("crates/app/src/unix.rs"), "pub fn init() {}\n").unwrap();
    fs::write(
        root.join("crates/app/src/portable.rs"),
        "pub fn init() {}\n",
    )
    .unwrap();
    fs::write(
        root.join("crates/app/src/factory.rs"),
        r#"
pub struct MadeWorker;
impl MadeWorker {
    pub fn do_work(&self) {}
    pub fn inline_work(&self) {}
}
pub fn make_worker() -> MadeWorker {
    MadeWorker
}
"#,
    )
    .unwrap();
    fs::write(
        root.join("crates/app/src/main.rs"),
        r#"
use std::sync::Arc;
mod factory;
mod portable;
mod real;
mod spare;
mod unix;

mod unused_inline {
    use crate::spare as backend;
    fn dead_inline() {
        backend::run();
    }
}

use crate::factory::make_worker;
use crate::real as backend;

#[cfg(unix)]
use crate::unix as platform;
#[cfg(not(unix))]
use crate::portable as platform;

struct Output;
struct Decoy;
impl Decoy {
    fn finish(&self) {}
}
impl Output {
    fn finish(&self) {}
}
struct Failure;
impl Failure {
    fn report(&self) {}
}

fn compute() -> Result<Output, Failure> {
    Ok(Output)
}

struct InnerWorker;
impl InnerWorker {
    fn new() -> Self {
        Self
    }
}
type SharedWorker = Arc<InnerWorker>;

fn collide() {}
macro_rules! collide {
    () => {
        macro_only_helper()
    };
}
fn macro_only_helper() {}

fn collide_m() {}
macro_rules! collide_m {
    () => {
        macro_called_helper()
    };
}
fn macro_called_helper() {}

macro_rules! inner_m {
    () => {
        nested_macro_helper()
    };
}
macro_rules! outer_m {
    () => {
        inner_m!()
    };
}
fn nested_macro_helper() {}

macro_rules! alias_target_m {
    () => {
        aliased_macro_helper()
    };
}
fn aliased_macro_helper() {}
use alias_target_m as aliased_m;

fn root_reimport_helper() {}

mod inline_tools {
    use crate::factory::MadeWorker as LocalWorker;
    use self::inline_helper as inline_alias;
    use super::root_reimport_helper;
    use self::root_reimport_helper as reimport_alias;
    fn inline_helper() {}
    pub fn run_inline(w: LocalWorker) {
        inline_alias();
        reimport_alias();
        w.inline_work();
    }
}

fn main() {
    custom_lib::run();
    backend::run();
    platform::init();
    make_worker().do_work();
    let _ = compute().map_or_else(|err| err.report(), /* handle success */ |ok| ok.finish());
    let _w = SharedWorker::new(InnerWorker);
    collide();
    collide_m!();
    outer_m!();
    aliased_m!();
    inline_tools::run_inline(make_worker());
}
"#,
    )
    .unwrap();

    let dead = analyze_rust_dead(root);
    let is_dead_in = |file_suffix: &str, sym: &str| {
        dead.symbols
            .iter()
            .any(|s| s.file.ends_with(file_suffix) && s.symbol == sym)
    };

    for (file, sym) in [
        ("custom-lib/src/backend.rs", "start"),
        ("app/src/real.rs", "run"),
        ("app/src/unix.rs", "init"),
        ("app/src/portable.rs", "init"),
        ("app/src/factory.rs", "MadeWorker::do_work"),
        ("app/src/factory.rs", "MadeWorker::inline_work"),
        ("app/src/main.rs", "Output::finish"),
        ("app/src/main.rs", "Failure::report"),
        ("app/src/main.rs", "collide"),
        ("app/src/main.rs", "macro_called_helper"),
        ("app/src/main.rs", "nested_macro_helper"),
        ("app/src/main.rs", "aliased_macro_helper"),
        ("app/src/main.rs", "root_reimport_helper"),
        ("app/src/main.rs", "inline_helper"),
    ] {
        assert!(
            !is_dead_in(file, sym),
            "Expected {file}::{sym} to be live; dead={:?}",
            dead.symbols
        );
    }
    for (file, sym) in [
        ("custom-lib/src/main.rs", "run"),
        ("app/src/spare.rs", "run"),
        ("app/src/main.rs", "InnerWorker::new"),
        ("app/src/main.rs", "macro_only_helper"),
        ("app/src/main.rs", "collide_m"),
        ("app/src/main.rs", "Decoy::finish"),
    ] {
        assert!(
            is_dead_in(file, sym),
            "Expected {file}::{sym} to remain dead; dead={:?}",
            dead.symbols
        );
    }
}

#[test]
fn test_rust_batch3_enum_patterns_transparent_wrappers_and_closure_params() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir_all(root.join("src")).unwrap();

    fs::write(
        root.join("Cargo.toml"),
        r#"[package]
name = "batch3-demo"
version = "0.1.0"
edition = "2021"
"#,
    )
    .unwrap();

    fs::write(
        root.join("src/helpers.rs"),
        r#"use std::collections::HashMap;

pub struct RemoteState;
impl RemoteState {
    pub fn touch_generic(&mut self) {}
    pub fn touch_impl_fn(&mut self) {}
    pub fn unused_remote(&mut self) {}
}

pub struct RemoteItem;
impl RemoteItem {
    pub fn mark(&self) {}
}

pub fn with_remote_pair<F: FnMut(&mut HashMap<String, RemoteState>, &RemoteItem)>(mut f: F) {
    let mut map = HashMap::new();
    let item = RemoteItem;
    f(&mut map, &item);
}

pub fn with_impl_fn(f: impl Fn(&mut RemoteState)) {
    let mut s = RemoteState;
    f(&mut s);
}

pub struct Weak;
impl Weak {
    pub fn refresh(&self) {}
}
"#,
    )
    .unwrap();

    fs::write(
        root.join("src/main.rs"),
        r#"mod helpers;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};
use helpers::{RemoteState, with_impl_fn, with_remote_pair};
use crate::Decoy as CallbackWorker;

// --- Category 1: Enum variant fields & pattern bindings ---
struct Projector;
impl Projector {
    fn push(&mut self) {}
    fn finish(&mut self) {}
    fn reset(&mut self) {}
    fn tuple_ping(&mut self) {}
    fn mutex_touch(&mut self) {}
    fn map_touch(&mut self) {}
    fn dead_projector_method(&mut self) {}
}

struct Decoy;
impl Decoy {
    fn push(&mut self) {}
    fn terminate(&self) {}
    fn upsert_thread(&mut self) {}
    fn work(&self) {}
    fn refresh(&self) {}
    fn slot_tuple_finish(&self) {}
    fn slot_closure_finish(&self) {}
    fn imported_pair_finish(&self) {}
}

struct FirstSlot;
impl FirstSlot {
    fn slot_tuple_finish(&self) {}
    fn slot_closure_finish(&self) {}
}

struct SecondSlot;
impl SecondSlot {
    fn slot_tuple_finish(&self) {}
    fn slot_closure_finish(&self) {}
}

struct SlotPair(FirstSlot, SecondSlot);
impl SlotPair {
    fn imported_pair_finish(&self) {}
}

fn with_slot_pair(f: impl Fn(FirstSlot, SecondSlot)) {
    f(FirstSlot, SecondSlot);
}

struct AliasWorker;
impl AliasWorker {
    fn work(&self) {}
}

mod api {
    use super::AliasWorker as CallbackWorker;
    use super::SlotPair as LocalPair;
    use super::{FirstSlot, SecondSlot};
    pub fn with_aliased_worker(f: impl Fn(CallbackWorker)) {
        f(CallbackWorker);
    }
    pub fn run_imported_ctor() {
        LocalPair(FirstSlot, SecondSlot).imported_pair_finish();
    }
}

enum Mode {
    Heredoc { py: Projector },
    Inline { py: Projector },
    Wrapped { inner: Option<Projector> },
}

struct Runner {
    mode: Mode,
}
impl Runner {
    fn step(&mut self) {
        match &mut self.mode {
            Mode::Heredoc { py } => {
                py.push();
                py.finish();
            }
            Mode::Inline { py, .. } => py.finish(),
            Mode::Wrapped { inner: Some(p) } => p.reset(),
            Mode::Wrapped { inner: None } => {}
        }
    }
}

struct Terminator;
impl Terminator {
    #[cfg(unix)]
    fn terminate(&self) {}
    #[cfg(windows)]
    fn terminate(&self) {}
    #[cfg(not(any(unix, windows)))]
    fn terminate(&self) {}

    fn terminate_discovery(&self) -> Result<(), ()> {
        Ok(())
    }
    fn dead_terminator_method(&self) {}
}

enum ProcessKind {
    Local(Option<Terminator>),
    Empty,
}

struct ProcessHandle {
    kind: ProcessKind,
}
impl ProcessHandle {
    fn terminate_discovery(&self) -> Result<(), ()> {
        let ProcessKind::Local(Some(terminator)) = &self.kind else {
            return Err(());
        };
        terminator
            .terminate_discovery()
            .inspect_err(|_| terminator.terminate())
    }
    fn terminate(&self) {
        if let ProcessKind::Local(Some(terminator)) = &self.kind {
            terminator.terminate();
        }
    }
    fn dead_handle_method(&self) {}
}

struct TupleWrap(Projector);

// --- Category 2: Transparent Option/Result/Weak/Mutex unwrapping ---
struct Cleanup {
    process: Weak<ProcessHandle>,
    cache: Mutex<Projector>,
    map: HashMap<String, Projector>,
}
impl Cleanup {
    fn run(&mut self) -> Result<(), ()> {
        let process = self.process.upgrade();
        process.ok_or_else(|| ())?.terminate_discovery()?;
        if let Some(p) = self.process.upgrade() {
            p.terminate();
        }
        if let Ok(p) = self.cache.get_mut() {
            p.mutex_touch();
        }
        if let Some(p) = self.map.get_mut("k") {
            p.map_touch();
        }
        Ok(())
    }
}

// --- Category 3: Closure parameter type inference from callee Fn* signatures ---
struct WatchState;
impl WatchState {
    fn upsert_thread(&mut self) {}
    fn remove_thread(&mut self) {}
    fn explicit_self_call(&mut self) {}
    fn ufcs_call(&mut self) {}
    fn dead_watch_method(&mut self) {}
    fn test_only_prod_method(&mut self) {}
}

struct Watcher {
    state: WatchState,
}
impl Watcher {
    fn mutate_and_publish<F>(&mut self, mutate: F)
    where
        F: FnOnce(&mut WatchState) -> Option<()>,
    {
        let _ = mutate(&mut self.state);
    }
    fn with_arc_self(self: Arc<Self>, f: impl FnOnce(&mut WatchState)) {
        let mut s = WatchState;
        f(&mut s);
    }
    fn with_ufcs_self(&self, f: impl FnOnce(&mut WatchState)) {
        let mut s = WatchState;
        f(&mut s);
    }
    fn upsert(&mut self) {
        self.mutate_and_publish(move |state| {
            state.upsert_thread();
            None
        });
    }
    fn remove(&mut self) {
        self.mutate_and_publish(|state| {
            state.remove_thread();
            None
        });
    }
}

fn test_only_free_fn() {}

fn main() {
    let mut r = Runner {
        mode: Mode::Heredoc { py: Projector },
    };
    r.step();
    let TupleWrap(mut inner) = TupleWrap(Projector);
    inner.tuple_ping();

    let SlotPair(_, second) = SlotPair(FirstSlot, SecondSlot);
    second.slot_tuple_finish();
    with_slot_pair(|/* skip */ _, s| s.slot_closure_finish());
    api::with_aliased_worker(|w| w.work());
    api::run_imported_ctor();
    let local_weak: helpers::Weak = helpers::Weak;
    local_weak.refresh();

    let h = Arc::new(ProcessHandle {
        kind: ProcessKind::Local(Some(Terminator)),
    });
    let mut c = Cleanup {
        process: Arc::downgrade(&h),
        cache: Mutex::new(Projector),
        map: HashMap::new(),
    };
    let _ = c.run();

    let mut w = Watcher { state: WatchState };
    w.upsert();
    w.remove();
    let arc_w = Arc::new(Watcher { state: WatchState });
    arc_w.with_arc_self(|st| st.explicit_self_call());
    Watcher::with_ufcs_self(&w, |st| st.ufcs_call());

    with_remote_pair(|map, item| {
        if let Some(st) = map.get_mut("a") {
            st.touch_generic();
        }
        item.mark();
    });
    with_impl_fn(|st| st.touch_impl_fn());
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_tests_call_these() {
        let mut ws = WatchState;
        ws.test_only_prod_method();
        test_only_free_fn();
    }
}
"#,
    )
    .unwrap();

    let dead = analyze_rust_dead(root);
    let is_dead_in = |file_suffix: &str, sym: &str| {
        dead.symbols
            .iter()
            .any(|s| s.file.ends_with(file_suffix) && s.symbol == sym)
    };

    for (file, sym) in [
        ("src/main.rs", "Projector::push"),
        ("src/main.rs", "Projector::finish"),
        ("src/main.rs", "Projector::reset"),
        ("src/main.rs", "Projector::tuple_ping"),
        ("src/main.rs", "Projector::mutex_touch"),
        ("src/main.rs", "Projector::map_touch"),
        ("src/main.rs", "Terminator::terminate"),
        ("src/main.rs", "Terminator::terminate_discovery"),
        ("src/main.rs", "ProcessHandle::terminate_discovery"),
        ("src/main.rs", "ProcessHandle::terminate"),
        ("src/main.rs", "WatchState::upsert_thread"),
        ("src/main.rs", "WatchState::remove_thread"),
        ("src/main.rs", "WatchState::explicit_self_call"),
        ("src/main.rs", "WatchState::ufcs_call"),
        ("src/main.rs", "SecondSlot::slot_tuple_finish"),
        ("src/main.rs", "SecondSlot::slot_closure_finish"),
        ("src/main.rs", "SlotPair::imported_pair_finish"),
        ("src/main.rs", "AliasWorker::work"),
        ("src/helpers.rs", "RemoteState::touch_generic"),
        ("src/helpers.rs", "RemoteState::touch_impl_fn"),
        ("src/helpers.rs", "RemoteItem::mark"),
        ("src/helpers.rs", "Weak::refresh"),
    ] {
        assert!(
            !is_dead_in(file, sym),
            "Expected {file}::{sym} to be live; dead={:?}",
            dead.symbols
        );
    }

    for (file, sym) in [
        ("src/main.rs", "Projector::dead_projector_method"),
        ("src/main.rs", "Terminator::dead_terminator_method"),
        ("src/main.rs", "ProcessHandle::dead_handle_method"),
        ("src/main.rs", "WatchState::dead_watch_method"),
        ("src/main.rs", "WatchState::test_only_prod_method"),
        ("src/main.rs", "test_only_free_fn"),
        ("src/main.rs", "FirstSlot::slot_tuple_finish"),
        ("src/main.rs", "FirstSlot::slot_closure_finish"),
        ("src/main.rs", "Decoy::push"),
        ("src/main.rs", "Decoy::terminate"),
        ("src/main.rs", "Decoy::upsert_thread"),
        ("src/main.rs", "Decoy::work"),
        ("src/main.rs", "Decoy::refresh"),
        ("src/main.rs", "Decoy::slot_tuple_finish"),
        ("src/main.rs", "Decoy::slot_closure_finish"),
        ("src/main.rs", "Decoy::imported_pair_finish"),
        ("src/helpers.rs", "RemoteState::unused_remote"),
    ] {
        assert!(
            is_dead_in(file, sym),
            "Expected {file}::{sym} to remain dead; dead={:?}",
            dead.symbols
        );
    }
}
#[test]
fn test_ts_js_function_value_refs_getters_and_lexical_shadowing() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("src/__tests__")).unwrap();

    std::fs::write(
        root.join("src/helpers.ts"),
        r#"
export function importedCallback(x: number): number {
  return x + 1;
}

export function testOnlyProdFn(): number {
  return 42;
}

export function testOnlyCallback(x: number): number {
  return x * 2;
}

export function unrelatedFreeFn(): string {
  return "never-called";
}

export class StateBox {
  get preset(): string {
    return "zen";
  }

  get unusedGetter(): string {
    return "dead";
  }
}

export class Delegate {
  authorize(token: string): boolean {
    return token.length > 0;
  }

  deadDelegate(): void {}
}
"#,
    )
    .unwrap();

    std::fs::write(
        root.join("src/main.ts"),
        r#"
import { importedCallback, StateBox, Delegate } from "./helpers";

function onLinkClick(_e: Event) {}
function mapItem(x: number) { return x * 2; }
function filterItem(x: number) { return x > 0; }
function eachItem(_x: number) {}
function timerCb() {}
function objValFn() {}
function shorthandFn() {}
function assignedFn() {}
function returnedFn() {}
function arrayFn() {}
function deadShadowedParam() {}
function deadShadowedBlock() {}
function trulyDeadTsFn() {}

class Wrapper {
  private inner = new Delegate();
  authorize(token: string): boolean {
    return this.inner.authorize(token);
  }
}

function getReturned() {
  return returnedFn;
}

function runShadowCheck(deadShadowedParam: () => void) {
  deadShadowedParam();
  {
    const deadShadowedBlock = () => {};
    deadShadowedBlock();
  }
}

function boot(node: HTMLElement, box: StateBox, obj: { unrelatedFreeFn: number }) {
  node.addEventListener("click", onLinkClick);
  node.removeEventListener("click", onLinkClick);
  [1, 2, 3].map(mapItem).filter(filterItem).forEach(eachItem);
  [1, 2].map(importedCallback);
  setTimeout(timerCb, 10);
  const handlers = { handler: objValFn, shorthandFn };
  const ref = assignedFn;
  const arr = [arrayFn];
  const _ret = getReturned();
  const _preset = box.preset;
  const _prop = obj.unrelatedFreeFn;
  const w = new Wrapper();
  w.authorize("tok");
  runShadowCheck(() => {});
  void handlers;
  void ref;
  void arr;
  void _ret;
  void _preset;
  void _prop;
}

boot(document.body, new StateBox(), { unrelatedFreeFn: 1 });
"#,
    )
    .unwrap();

    // Test-only callers MUST NOT keep production TS functions alive
    std::fs::write(
        root.join("src/helpers.test.ts"),
        r#"
import { testOnlyProdFn, testOnlyCallback } from "./helpers";
testOnlyProdFn();
[1, 2].map(testOnlyCallback);
"#,
    )
    .unwrap();

    std::fs::write(
        root.join("src/__tests__/extra.spec.ts"),
        r#"
import { testOnlyProdFn } from "../helpers";
testOnlyProdFn();
"#,
    )
    .unwrap();

    let ignores = KagamiConfig::default().build_ignore_globset().unwrap();
    let files = discover_files(root, &ignores, None).unwrap();
    let graph = CodeGraph::build(root, &files, false).unwrap();
    let dead = analyze_dead(
        &graph,
        &DeadOptions {
            scope: DeadScope::Prod,
            langs: None,
            allowlist: std::collections::HashSet::new(),
            include_clusters: true,
            path_filter: None,
            exact_paths: None,
            min_confidence: Confidence::Heuristic,
            kinds: DeadKinds::Callables,
        },
    );

    let is_dead = |file_suffix: &str, sym: &str| {
        dead.symbols
            .iter()
            .any(|s| s.file.ends_with(file_suffix) && s.symbol == sym)
    };

    for (file, sym) in [
        ("src/main.ts", "onLinkClick"),
        ("src/main.ts", "mapItem"),
        ("src/main.ts", "filterItem"),
        ("src/main.ts", "eachItem"),
        ("src/main.ts", "timerCb"),
        ("src/main.ts", "objValFn"),
        ("src/main.ts", "shorthandFn"),
        ("src/main.ts", "assignedFn"),
        ("src/main.ts", "returnedFn"),
        ("src/main.ts", "arrayFn"),
        ("src/helpers.ts", "importedCallback"),
        ("src/helpers.ts", "StateBox.preset"),
        ("src/helpers.ts", "Delegate.authorize"),
    ] {
        assert!(
            !is_dead(file, sym),
            "Expected {file}::{sym} to be live; dead={:?}",
            dead.symbols
        );
    }

    for (file, sym) in [
        ("src/main.ts", "deadShadowedParam"),
        ("src/main.ts", "deadShadowedBlock"),
        ("src/main.ts", "trulyDeadTsFn"),
        ("src/helpers.ts", "testOnlyProdFn"),
        ("src/helpers.ts", "testOnlyCallback"),
        ("src/helpers.ts", "unrelatedFreeFn"),
        ("src/helpers.ts", "StateBox.unusedGetter"),
        ("src/helpers.ts", "Delegate.deadDelegate"),
    ] {
        assert!(
            is_dead(file, sym),
            "Expected {file}::{sym} to remain dead; dead={:?}",
            dead.symbols
        );
    }
}

#[test]
fn test_svelte5_templates_bind_this_barrels_and_routes() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("src/lib/ui/card")).unwrap();
    std::fs::create_dir_all(root.join("src/routes")).unwrap();

    std::fs::write(
        root.join("src/lib/actions.ts"),
        r#"
export function followBottom(_node: HTMLElement) {}
export function atomicInput(_node: HTMLElement, _get: () => unknown) {}
export function fadeAnim(_node: HTMLElement) {}
export function formatLabel(s: string) { return s.trim(); }
export function testOnlyHelper() { return 1; }
"#,
    )
    .unwrap();

    std::fs::write(
        root.join("src/lib/ui/card/card.svelte"),
        r#"<script lang="ts">
  export function cardLiveHelper() {}
  cardLiveHelper();
</script>
<div><slot /></div>
"#,
    )
    .unwrap();

    std::fs::write(
        root.join("src/lib/ui/card/card-unused.svelte"),
        r#"<script lang="ts">
  export function neverUsed() {}
</script>
<div>unused</div>
"#,
    )
    .unwrap();

    std::fs::write(
        root.join("src/lib/ui/card/index.ts"),
        r#"
import Root from "./card.svelte";
import Unused from "./card-unused.svelte";
export { Root, Root as Card, Unused };
"#,
    )
    .unwrap();

    std::fs::write(
        root.join("src/lib/Attachments.svelte"),
        r#"<script lang="ts">
  export function pick() {}
  export function addRef(_x: string) {}
  export function unusedExport() {}
  function removeItem(_id: string) {}
  function deadSvelteFn() {}
</script>
<button onclick={() => removeItem("a")}>Remove</button>
"#,
    )
    .unwrap();

    std::fs::write(
        root.join("src/routes/+page.svelte"),
        r#"<script lang="ts">
  import Attachments from "$lib/Attachments.svelte";
  import * as Card from "$lib/ui/card";
  import { followBottom, atomicInput, fadeAnim, formatLabel } from "$lib/actions";

  let tray = $state<ReturnType<typeof Attachments>>();
  let items = ["a", "b"];
  let live = false;

  const fences = (_h: string) => (_node: HTMLElement) => {};
  const measureHook = (_node: HTMLElement) => {};
  function thought(t: string) { return t; }
  function keyFor(x: string) { return x; }
  function computeConst(x: string) { return x.toUpperCase(); }
  function renderHtml() { return "<b>hi</b>"; }
  function onKeyDown(_e: KeyboardEvent) {}
  function commentedOutFn() {}

  function pushRef() {
    tray?.addRef("x");
  }
  pushRef();
</script>

<!-- {@attach commentedOutFn} -->
<Card.Root heading={live ? "Thinking" : thought("hi")} aria-label="Item {formatLabel('x')}">
  <div {@attach fences("html")} {@attach measureHook} use:followBottom use:atomicInput={() => ({ items })} transition:fadeAnim|global {onKeyDown}>
    {@html renderHtml()}
    {#each items as item (keyFor(item))}
      {@const upper = computeConst(item)}
      <span>{upper}</span>
    {/each}
  </div>
  <Attachments bind:this={tray} />
  <button onclick={() => tray?.pick()}>Pick</button>
</Card.Root>

<style>
  .unused { color: red; }
</style>
"#,
    )
    .unwrap();

    std::fs::write(
        root.join("src/routes/+page.ts"),
        r#"
export const load = () => ({ ok: true });
function deadRouteHelper() {}
"#,
    )
    .unwrap();

    std::fs::write(
        root.join("src/lib/actions.test.ts"),
        r#"
import { testOnlyHelper } from "./actions";
testOnlyHelper();
"#,
    )
    .unwrap();

    let ignores = KagamiConfig::default().build_ignore_globset().unwrap();
    let files = discover_files(root, &ignores, None).unwrap();
    let graph = CodeGraph::build(root, &files, false).unwrap();
    let dead = analyze_dead(
        &graph,
        &DeadOptions {
            scope: DeadScope::Prod,
            langs: None,
            allowlist: std::collections::HashSet::new(),
            include_clusters: true,
            path_filter: None,
            exact_paths: None,
            min_confidence: Confidence::Heuristic,
            kinds: DeadKinds::Callables,
        },
    );

    let is_dead = |file_suffix: &str, sym: &str| {
        dead.symbols
            .iter()
            .any(|s| s.file.ends_with(file_suffix) && s.symbol == sym)
    };

    for (file, sym) in [
        ("src/lib/Attachments.svelte", "Attachments"),
        ("src/lib/Attachments.svelte", "pick"),
        ("src/lib/Attachments.svelte", "addRef"),
        ("src/lib/Attachments.svelte", "removeItem"),
        ("src/lib/ui/card/card.svelte", "card"),
        ("src/lib/ui/card/card.svelte", "cardLiveHelper"),
        ("src/lib/actions.ts", "followBottom"),
        ("src/lib/actions.ts", "atomicInput"),
        ("src/lib/actions.ts", "fadeAnim"),
        ("src/lib/actions.ts", "formatLabel"),
        ("src/routes/+page.svelte", "fences"),
        ("src/routes/+page.svelte", "measureHook"),
        ("src/routes/+page.svelte", "thought"),
        ("src/routes/+page.svelte", "keyFor"),
        ("src/routes/+page.svelte", "computeConst"),
        ("src/routes/+page.svelte", "renderHtml"),
        ("src/routes/+page.svelte", "onKeyDown"),
        ("src/routes/+page.ts", "load"),
    ] {
        assert!(
            !is_dead(file, sym),
            "Expected {file}::{sym} to be live; dead={:?}",
            dead.symbols
        );
    }

    for (file, sym) in [
        ("src/lib/Attachments.svelte", "unusedExport"),
        ("src/lib/Attachments.svelte", "deadSvelteFn"),
        ("src/lib/ui/card/card-unused.svelte", "card-unused"),
        ("src/lib/ui/card/card-unused.svelte", "neverUsed"),
        ("src/routes/+page.svelte", "commentedOutFn"),
        ("src/routes/+page.ts", "deadRouteHelper"),
        ("src/lib/actions.ts", "testOnlyHelper"),
    ] {
        assert!(
            is_dead(file, sym),
            "Expected {file}::{sym} to remain dead; dead={:?}",
            dead.symbols
        );
    }
}
#[test]
fn test_svelte5_ts_review_edge_cases() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("src/routes")).unwrap();
    std::fs::create_dir_all(root.join("src/ui")).unwrap();

    // 1. Same-file property read must not hide unused free function;
    //    hoisted local function / var must shadow imported function;
    //    for..of & catch destructuring defaults and assignment targets must stay live;
    //    this.run() on Worker in a.ts must not mark Worker.run in b.ts live.
    std::fs::write(
        root.join("src/imported.ts"),
        r#"
export function unusedImportedForHoistFn() {}
export function unusedImportedForHoistVar() {}
export function liveAfterBlockFn() {}
export function liveAfterObjMethodVar() {}
export function unusedBareLoopOrCatchImport() {}
export function unusedSwitchHoistImport() {}
export function unusedMethodVarHoistImport() {}
"#,
    )
    .unwrap();

    std::fs::write(
        root.join("src/b.ts"),
        r#"
export class Worker {
  run(): void {}
}

export class BaseWorker {
  inheritedRun(): void {}
}

export class NsBase {
  nsRun(): void {}
}
"#,
    )
    .unwrap();

    std::fs::write(
        root.join("src/js_inherit.js"),
        r#"
class JsBase {
  jsRun() {}
}
class JsChild extends JsBase {
  constructor() {
    super();
    this.jsRun();
  }
}
new JsChild();
"#,
    )
    .unwrap();

    std::fs::write(
        root.join("src/a.ts"),
        r#"
import {
  unusedImportedForHoistFn as hoistedFn,
  unusedImportedForHoistVar as hoistedVar,
  liveAfterBlockFn,
  liveAfterObjMethodVar,
  unusedBareLoopOrCatchImport,
  unusedSwitchHoistImport,
  unusedMethodVarHoistImport,
} from "./imported";
import { BaseWorker } from "./b";
import * as bNs from "./b";

function sameFileFormat() {}
function makeId() { return "id"; }
function getIndex() { return 0; }
function fallbackMessage() { return "err"; }
function makeMethodKey() { return "dyn"; }

class Worker {
  start(): void {
    this.run();
  }
  run(): void {}
}

class UnrelatedLocal {
  inheritedRun(): void {}
}

class ChildWorker extends BaseWorker {
  go(): void {
    this.inheritedRun();
  }
}

class NsChild extends bNs.NsBase {
  runNs(): void {
    this.nsRun();
  }
}

function boot(config: { sameFileFormat: string }, rows: Array<{ id?: string }>, target: number[]) {
  console.log(config.sameFileFormat);
  hoistedFn();
  function hoistedFn() {}
  if (rows.length >= 0) {
    var hoistedVar = () => {};
    function liveAfterBlockFn() {}
    liveAfterBlockFn();
  }
  hoistedVar();
  liveAfterBlockFn();
  const helperObj = {
    prepare() {
      var liveAfterObjMethodVar = 1;
      return liveAfterObjMethodVar;
    },
    [makeMethodKey()]() {},
    nestedHoist() {
      const invoke = () => unusedMethodVarHoistImport();
      var unusedMethodVarHoistImport = () => {};
      invoke();
    },
  };
  void helperObj;
  liveAfterObjMethodVar();
  switch (rows.length) {
    case 0:
      unusedSwitchHoistImport();
      break;
    case 1:
      function unusedSwitchHoistImport() {}
      break;
  }
  for (const { id = makeId() } of rows) {
    console.log(id);
  }
  for (const unusedBareLoopOrCatchImport of rows) {
    void unusedBareLoopOrCatchImport;
  }
  for (target[getIndex()] of [1]) {
    void target;
  }
  try {
    new Worker().start();
    new ChildWorker().go();
    new NsChild().runNs();
  } catch ({ message = fallbackMessage() }: any) {
    console.log(message);
  }
  try {
    void rows;
  } catch (unusedBareLoopOrCatchImport) {
    void unusedBareLoopOrCatchImport;
  }
}

boot({ sameFileFormat: "x" }, [], []);
"#,
    )
    .unwrap();

    // 2. Custom alias Svelte component import (@ui/CustomBtn.svelte)
    std::fs::write(
        root.join("src/ui/CustomBtn.svelte"),
        "<button>Click</button>",
    )
    .unwrap();
    std::fs::write(root.join("src/ui/Panel.svelte"), "<div><slot /></div>").unwrap();
    std::fs::write(root.join("src/ui/UnusedWidget.svelte"), "<div>unused</div>").unwrap();
    std::fs::write(root.join("src/ui/SlotWidget.svelte"), "<div>slot</div>").unwrap();

    // 3. Script string containing "<!--" must not hide template;
    //    {#each} / {@const} bindings must shadow unused script functions inside block,
    //    while outer callable resolves again after block closes.
    std::fs::write(
        root.join("src/routes/+page.svelte"),
        r#"<script lang="ts">
  import PrimaryBtn from "@ui/CustomBtn.svelte";
  import Panel from "../ui/Panel.svelte";
  import UnusedWidget from "../ui/UnusedWidget.svelte";
  import SlotWidget from "../ui/SlotWidget.svelte";
  const marker = "<!--";
  function renderLabel() { return marker; }
  function label() { return "unused"; }
  function afterBlock() { return "used-after"; }
  function afterPanel() { return "used-after-panel"; }
  let labels = ["a", "b"];
  let widgets: any[] = [];
</script>

<PrimaryBtn />
<p>{renderLabel()}</p>
<Panel>
  <svelte:fragment slot="header">{@const SlotWidget = "preview"}<span>{SlotWidget}</span></svelte:fragment>
  <SlotWidget />
  {@const afterPanel = "local"}{afterPanel}
</Panel>
<p>{afterPanel()}</p>
{#each widgets as UnusedWidget}
  <UnusedWidget />
{/each}
{#each labels as label (label)}
  <span>{label.toUpperCase()}</span>
{/each}
{#each labels as afterBlock}
  <span>{afterBlock}</span>
{/each}
<span>{afterBlock()}</span>
"#,
    )
    .unwrap();

    let ignores = KagamiConfig::default().build_ignore_globset().unwrap();
    let files = discover_files(root, &ignores, None).unwrap();
    let graph = CodeGraph::build(root, &files, false).unwrap();
    let dead = analyze_dead(
        &graph,
        &DeadOptions {
            scope: DeadScope::Prod,
            langs: None,
            allowlist: std::collections::HashSet::new(),
            include_clusters: true,
            path_filter: None,
            exact_paths: None,
            min_confidence: Confidence::Heuristic,
            kinds: DeadKinds::Callables,
        },
    );

    let is_dead = |file_suffix: &str, sym: &str| {
        dead.symbols
            .iter()
            .any(|s| s.file.ends_with(file_suffix) && s.symbol == sym)
    };

    for (file, sym) in [
        ("src/a.ts", "makeId"),
        ("src/a.ts", "getIndex"),
        ("src/a.ts", "fallbackMessage"),
        ("src/a.ts", "makeMethodKey"),
        ("src/a.ts", "Worker.run"),
        ("src/b.ts", "BaseWorker.inheritedRun"),
        ("src/b.ts", "NsBase.nsRun"),
        ("src/js_inherit.js", "JsBase.jsRun"),
        ("src/imported.ts", "liveAfterBlockFn"),
        ("src/imported.ts", "liveAfterObjMethodVar"),
        ("src/ui/CustomBtn.svelte", "CustomBtn"),
        ("src/ui/Panel.svelte", "Panel"),
        ("src/ui/SlotWidget.svelte", "SlotWidget"),
        ("src/routes/+page.svelte", "renderLabel"),
        ("src/routes/+page.svelte", "afterBlock"),
        ("src/routes/+page.svelte", "afterPanel"),
    ] {
        assert!(
            !is_dead(file, sym),
            "Expected {file}::{sym} to be live; dead={:?}",
            dead.symbols
        );
    }

    for (file, sym) in [
        ("src/a.ts", "sameFileFormat"),
        ("src/imported.ts", "unusedImportedForHoistFn"),
        ("src/imported.ts", "unusedImportedForHoistVar"),
        ("src/imported.ts", "unusedBareLoopOrCatchImport"),
        ("src/imported.ts", "unusedSwitchHoistImport"),
        ("src/imported.ts", "unusedMethodVarHoistImport"),
        ("src/a.ts", "UnrelatedLocal.inheritedRun"),
        ("src/b.ts", "Worker.run"),
        ("src/routes/+page.svelte", "label"),
        ("src/ui/UnusedWidget.svelte", "UnusedWidget"),
    ] {
        assert!(
            is_dead(file, sym),
            "Expected {file}::{sym} to remain dead; dead={:?}",
            dead.symbols
        );
    }
}

#[test]
fn test_ts_js_class_field_receiver_resolution() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("src")).unwrap();

    std::fs::write(
        root.join("src/transport.ts"),
        r#"
export class Connector {
  authorize(token: string): void {
    void token;
  }
  onTick(): void {}
  info(): string {
    return "unused";
  }
  respondError(msg: string): void {
    void msg;
  }
  neverCalledFromInnerFn(): void {}
}

export class OptionalService {
  ping(): void {}
  poke(): void {}
  unusedOpt(): void {}
}

export class InjectedSvc {
  dispatch(): void {}
  unusedInjected(): void {}
}

export class NsSvc {
  sync(): void {}
}

export class TypeOnlySvc {
  run(): void {}
  unusedTypeOnly(): void {}
}

export class SharedSvc {
  reset(): void {}
}

export class DecoyConnector {
  authorize(token: string): void {
    void token;
  }
  neverCalledFromInnerFn(): void {}
}

export function testOnlyHelper(): number {
  return 42;
}
"#,
    )
    .unwrap();

    std::fs::write(
        root.join("src/js_helper.js"),
        r#"
export class JsHelper {
  execute() {
    return 1;
  }
  runAlt() {
    return 2;
  }
  unusedJsMethod() {
    return 0;
  }
}

export class JsConsumer {
  #helper = new JsHelper();
  constructor() {
    this.alt = new JsHelper();
  }
  runConsumer() {
    this.#helper.execute();
    this.alt.runAlt();
  }
}

const jc = new JsConsumer();
jc.runConsumer();
"#,
    )
    .unwrap();

    std::fs::write(
        root.join("src/machine.ts"),
        r#"
import { Connector, OptionalService, InjectedSvc, SharedSvc } from "./transport";
import type { TypeOnlySvc } from "./transport";
import * as ns from "./transport";

class LocalHelper {
  assist(): void {}
  unusedLocal(): void {}
}

export class Machine {
  static #shared = new SharedSvc();
  #connector: Connector;
  #maybe: OptionalService | null = null;
  #local = new LocalHelper();
  #typeOnly: TypeOnlySvc;
  public pubConnector = new Connector();

  constructor(
    private injected: InjectedSvc,
    readonly nsSvc: ns.NsSvc,
    typeOnly: TypeOnlySvc,
  ) {
    this.#connector = new Connector();
    this.#typeOnly = typeOnly;
  }

  static resetAll(): void {
    this.#shared.reset();
  }

  authorize(token: string): void {
    this.#connector.authorize(token);
    const tick = () => this.#connector.onTick();
    tick();
    this.#maybe?.ping();
    this.#maybe!.poke();
    this.injected.dispatch();
    this.nsSvc.sync();
    this.#typeOnly.run();
    this.#local.assist();
    this.neverCalledFromInnerFn();
  }

  neverCalledFromInnerFn(): void {
    const rebound = function () {
      // Rebound `this` must not resolve against Machine's fields
      // @ts-ignore
      this.#connector.neverCalledFromInnerFn();
    };
    void rebound;
  }
}

const m = new Machine(new InjectedSvc(), new ns.NsSvc(), new (class {} as any)());
m.authorize("secret");
Machine.resetAll();
"#,
    )
    .unwrap();

    std::fs::write(
        root.join("src/transport.test.ts"),
        r#"
import { testOnlyHelper } from "./transport";
testOnlyHelper();
"#,
    )
    .unwrap();

    let ignores = KagamiConfig::default().build_ignore_globset().unwrap();
    let files = discover_files(root, &ignores, None).unwrap();
    let graph = CodeGraph::build(root, &files, false).unwrap();

    // Verify Machine.authorize -> Connector.authorize is a Confidence::Resolved edge
    let has_resolved_auth_edge = graph.edges.iter().any(|e| {
        graph
            .symbols
            .get(&e.from)
            .map(|s| s.qualified_name == "Machine.authorize")
            .unwrap_or(false)
            && graph
                .symbols
                .get(&e.to)
                .map(|s| s.qualified_name == "Connector.authorize")
                .unwrap_or(false)
            && e.confidence == Confidence::Resolved
    });
    assert!(
        has_resolved_auth_edge,
        "Expected Machine.authorize -> Connector.authorize at Confidence::Resolved"
    );
    for (from_q, to_q) in [
        ("JsConsumer.runConsumer", "JsHelper.execute"),
        ("JsConsumer.runConsumer", "JsHelper.runAlt"),
    ] {
        let has_edge = graph.edges.iter().any(|e| {
            graph
                .symbols
                .get(&e.from)
                .is_some_and(|s| s.qualified_name == from_q)
                && graph
                    .symbols
                    .get(&e.to)
                    .is_some_and(|s| s.qualified_name == to_q)
                && e.confidence == Confidence::Resolved
        });
        assert!(
            has_edge,
            "Expected {from_q} -> {to_q} at Confidence::Resolved"
        );
    }
    let has_resolved_rebound_ref = graph.extracts.iter().any(|ext| {
        ext.refs
            .iter()
            .any(|r| r.target_name == "Connector.neverCalledFromInnerFn")
    });
    assert!(
        !has_resolved_rebound_ref,
        "Rebound `this` inside non-arrow function must not resolve Machine's field to Connector"
    );

    let dead = analyze_dead(
        &graph,
        &DeadOptions {
            scope: DeadScope::Prod,
            langs: None,
            allowlist: std::collections::HashSet::new(),
            include_clusters: true,
            path_filter: None,
            exact_paths: None,
            min_confidence: Confidence::Heuristic,
            kinds: DeadKinds::Callables,
        },
    );

    let is_dead = |file_suffix: &str, sym: &str| {
        dead.symbols
            .iter()
            .any(|s| s.file.ends_with(file_suffix) && s.symbol == sym)
    };

    for (file, sym) in [
        ("src/transport.ts", "Connector.authorize"),
        ("src/transport.ts", "Connector.onTick"),
        ("src/transport.ts", "OptionalService.ping"),
        ("src/transport.ts", "OptionalService.poke"),
        ("src/transport.ts", "InjectedSvc.dispatch"),
        ("src/transport.ts", "NsSvc.sync"),
        ("src/transport.ts", "TypeOnlySvc.run"),
        ("src/transport.ts", "SharedSvc.reset"),
        ("src/machine.ts", "LocalHelper.assist"),
        ("src/js_helper.js", "JsHelper.execute"),
        ("src/js_helper.js", "JsHelper.runAlt"),
    ] {
        assert!(
            !is_dead(file, sym),
            "Expected {file}::{sym} to be live; dead={:?}",
            dead.symbols
        );
    }

    for (file, sym) in [
        ("src/transport.ts", "Connector.info"),
        ("src/transport.ts", "Connector.respondError"),
        ("src/transport.ts", "DecoyConnector.authorize"),
        ("src/transport.ts", "OptionalService.unusedOpt"),
        ("src/transport.ts", "InjectedSvc.unusedInjected"),
        ("src/transport.ts", "TypeOnlySvc.unusedTypeOnly"),
        ("src/transport.ts", "testOnlyHelper"),
        ("src/machine.ts", "LocalHelper.unusedLocal"),
        ("src/js_helper.js", "JsHelper.unusedJsMethod"),
    ] {
        assert!(
            is_dead(file, sym),
            "Expected {file}::{sym} to remain dead; dead={:?}",
            dead.symbols
        );
    }
}

#[test]
fn test_ts_js_class_field_review_edge_cases() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("src")).unwrap();

    std::fs::write(
        root.join("src/base.ts"),
        r#"
export class BaseWorker {
  baseRun(): void {}
  overriddenRun(): void {}
}

export class SubWorker extends BaseWorker {
  overriddenRun(): void {}
}

export class DefaultWorker {
  work(): void {}
}

export class FastWorker {
  work(): void {}
}

export class RealWorker {
  serve(): void {}
}

export class OtherWorker {
  serve(): void {}
}

export class NullishFirstSvc {
  ping(): void {}
}
"#,
    )
    .unwrap();

    std::fs::write(
        root.join("src/default_svc.ts"),
        r#"
export default class DefaultExportedSvc {
  handle(): void {}
  unusedDefault(): void {}
}
"#,
    )
    .unwrap();

    std::fs::write(
        root.join("src/real_aliased.ts"),
        r#"
export class RealAliasedSvc {
  invoke(): void {}
  unusedAliased(): void {}
}
"#,
    )
    .unwrap();

    std::fs::write(
        root.join("src/barrel.ts"),
        r#"
export { RealAliasedSvc as AliasedSvc } from "./real_aliased";
"#,
    )
    .unwrap();

    std::fs::write(
        root.join("src/consumer.ts"),
        r#"
import {
  BaseWorker,
  SubWorker,
  DefaultWorker,
  FastWorker,
  RealWorker,
  OtherWorker,
  NullishFirstSvc,
} from "./base";
import DefaultSvc from "./default_svc";
import { AliasedSvc } from "./barrel";

export class Consumer {
  #sub = new SubWorker();
  readonly poly: BaseWorker = new SubWorker();
  worker = new DefaultWorker();
  #real: RealWorker;
  #nullishFirst: null | undefined | NullishFirstSvc = null;
  #defSvc = new DefaultSvc();
  #aliased = new AliasedSvc();

  constructor() {
    this.worker = new FastWorker();
    this.#real = new RealWorker();
    const opts = {
      init() {
        this.#real = new OtherWorker();
      },
    };
    void opts;
  }

  makeBase() {
    return class {};
  }

  run(): void {
    this.#sub.baseRun();
    this.poly.overriddenRun();
    this.worker.work();
    this.#real.serve();
    this.#nullishFirst?.ping();
    this.#defSvc.handle();
    this.#aliased.invoke();
    class Nested extends this.makeBase() {}
    void Nested;
  }
}

new Consumer().run();
"#,
    )
    .unwrap();

    let ignores = KagamiConfig::default().build_ignore_globset().unwrap();
    let files = discover_files(root, &ignores, None).unwrap();
    let graph = CodeGraph::build(root, &files, false).unwrap();
    for (from_q, to_q) in [
        ("Consumer.run", "BaseWorker.baseRun"),
        ("Consumer.run", "SubWorker.overriddenRun"),
        ("Consumer.run", "FastWorker.work"),
        ("Consumer.run", "RealWorker.serve"),
        ("Consumer.run", "NullishFirstSvc.ping"),
        ("Consumer.run", "DefaultExportedSvc.handle"),
        ("Consumer.run", "RealAliasedSvc.invoke"),
        ("Consumer.run", "Consumer.makeBase"),
    ] {
        let has_edge = graph.edges.iter().any(|e| {
            graph
                .symbols
                .get(&e.from)
                .is_some_and(|s| s.qualified_name == from_q)
                && graph
                    .symbols
                    .get(&e.to)
                    .is_some_and(|s| s.qualified_name == to_q)
                && e.confidence == Confidence::Resolved
        });
        assert!(
            has_edge,
            "Expected {from_q} -> {to_q} at Confidence::Resolved"
        );
    }
    let dead = analyze_dead(
        &graph,
        &DeadOptions {
            scope: DeadScope::Prod,
            langs: None,
            allowlist: std::collections::HashSet::new(),
            include_clusters: true,
            path_filter: None,
            exact_paths: None,
            min_confidence: Confidence::Heuristic,
            kinds: DeadKinds::Callables,
        },
    );

    let is_dead = |file_suffix: &str, sym: &str| {
        dead.symbols
            .iter()
            .any(|s| s.file.ends_with(file_suffix) && s.symbol == sym)
    };

    for (file, sym) in [
        ("src/base.ts", "BaseWorker.baseRun"),
        ("src/base.ts", "SubWorker.overriddenRun"),
        ("src/base.ts", "FastWorker.work"),
        ("src/base.ts", "RealWorker.serve"),
        ("src/base.ts", "NullishFirstSvc.ping"),
        ("src/default_svc.ts", "DefaultExportedSvc.handle"),
        ("src/real_aliased.ts", "RealAliasedSvc.invoke"),
        ("src/consumer.ts", "Consumer.makeBase"),
    ] {
        assert!(
            !is_dead(file, sym),
            "Expected {file}::{sym} to be live; dead={:?}",
            dead.symbols
        );
    }

    for (file, sym) in [
        ("src/base.ts", "DefaultWorker.work"),
        ("src/base.ts", "OtherWorker.serve"),
        ("src/default_svc.ts", "DefaultExportedSvc.unusedDefault"),
        ("src/real_aliased.ts", "RealAliasedSvc.unusedAliased"),
    ] {
        assert!(
            is_dead(file, sym),
            "Expected {file}::{sym} to remain dead; dead={:?}",
            dead.symbols
        );
    }
}

#[test]
fn bash_group_here_string_preserves_later_callers() {
    // With the preceding conditional and heredoc, tree-sitter-bash can
    // consume the rest of the file as a second heredoc starting at <<<.
    let script = r#"#!/usr/bin/env bash
row() { echo data; }
leaf() { echo live; }
helper() { leaf; }
unused() { echo dead; }
show() {
  if [ -n "${mode:-}" ] \
    && [ "${name:-default}" = "${value:-}" ]; then
    if check "$@"; then
      return 0
    else
      [ "$?" -eq 2 ] || return 1
    fi
  fi
  cat - "$input" "$@" <<'END'
unused
END
}

read_row() {
  { read -r field; } <<<"$(row)"
}
cycle_a() { cycle_b; }
cycle_b() { cycle_a; }
run() { read_row; helper; show; }
run
"#;
    let graph =
        CodeGraph::build_from_sources(&[("run.sh", script.as_bytes())], &Default::default())
            .unwrap();
    let report = analyze_dead(&graph, &DeadOptions::default());
    let mut dead: Vec<_> = report
        .symbols
        .iter()
        .map(|s| (s.symbol.as_str(), s.reason.as_str()))
        .collect();
    dead.sort_unstable();
    assert_eq!(
        dead,
        [
            ("cycle_a", "unreachable_cluster"),
            ("cycle_b", "unreachable_cluster"),
            ("unused", "unreferenced"),
        ]
    );
}

#[test]
fn test_bash_trap_just_default_and_dead_sort_order() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("scripts")).unwrap();

    fs::write(
        root.join("scripts/run.sh"),
        r#"#!/usr/bin/env bash
cleanup_simple() { echo "simple"; }
cleanup_compound_a() { echo "a"; }
cleanup_compound_b() { echo "b"; }
cleanup_dashdash() { echo "dd"; }
dead_helper() { echo "dead"; }
cycle_x() { cycle_y; }
cycle_y() { cycle_x; }

trap cleanup_simple EXIT INT TERM
trap 'cleanup_compound_a "$1"; cleanup_compound_b' HUP
trap -- cleanup_dashdash ERR
trap - EXIT
trap '' INT
trap -p EXIT
"#,
    )
    .unwrap();

    fs::write(
        root.join("justfile"),
        r#"
[private]
default:
    echo "first private recipe is bare just entrypoint"

build:
    ./scripts/run.sh

[private, default]
explicit_default:
    echo "explicit [default]"

[private]
unused_private_helper:
    echo "should stay dead"
"#,
    )
    .unwrap();

    let ignores = KagamiConfig::default().build_ignore_globset().unwrap();
    let files = discover_files(root, &ignores, None).unwrap();
    let graph = CodeGraph::build_for_graph(root, &files, true).unwrap();
    let opts = DeadOptions {
        scope: DeadScope::Prod,
        langs: None,
        allowlist: std::collections::HashSet::new(),
        include_clusters: true,
        path_filter: None,
        exact_paths: None,
        min_confidence: Confidence::Heuristic,
        kinds: DeadKinds::Callables,
    };

    let dead = analyze_dead(&graph, &opts);
    let snap = CodeGraph::try_load_cached_snapshot(root, &files).expect("cached snapshot");
    let dead_snap = kagami::graph::dead::analyze_dead_snapshot(&snap, &opts);

    for report in [&dead, &dead_snap] {
        let names: Vec<&str> = report.symbols.iter().map(|s| s.symbol.as_str()).collect();
        for live in [
            "cleanup_simple",
            "cleanup_compound_a",
            "cleanup_compound_b",
            "cleanup_dashdash",
            "default",
            "explicit_default",
        ] {
            assert!(
                !names.contains(&live),
                "Expected {live} to be live; dead={:?}",
                report.symbols
            );
        }
        for expected_dead in ["dead_helper", "unused_private_helper", "cycle_x", "cycle_y"] {
            assert!(
                names.contains(&expected_dead),
                "Expected {expected_dead} to be dead; dead={:?}",
                report.symbols
            );
        }
        // Verify unreferenced symbols sort strictly before unreachable_cluster symbols
        let first_cluster = report
            .symbols
            .iter()
            .position(|s| s.reason == "unreachable_cluster")
            .expect("expected unreachable_cluster entries");
        let last_unreferenced = report
            .symbols
            .iter()
            .rposition(|s| s.reason == "unreferenced")
            .expect("expected unreferenced entries");
        assert!(
            last_unreferenced < first_cluster,
            "Expected all unreferenced entries before unreachable_cluster; got {:?}",
            report.symbols
        );
    }
}

#[test]
fn test_rust_attr_callbacks_mod_path_and_top_level_macros() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("crate-a/src")).unwrap();

    fs::write(
        root.join("crate-a/Cargo.toml"),
        "[package]\nname = \"crate-a\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();

    fs::write(
        root.join("crate-a/src/custom_framing.rs"),
        r#"
pub(crate) fn contains_envelope(s: &str) -> bool { !s.is_empty() }
pub(crate) fn unused_framing_fn() {}
"#,
    )
    .unwrap();

    fs::write(
        root.join("crate-a/src/telemetry.rs"),
        r#"
pub(crate) fn trace_process_id(id: &str) -> &str { id }
pub(crate) fn dead_telemetry_fn() {}
"#,
    )
    .unwrap();

    fs::write(
        root.join("crate-a/src/main.rs"),
        r#"
#[path = "custom_framing.rs"]
mod framing;
mod telemetry;

pub(crate) use framing::contains_envelope as contains_source_envelope;

fn parse_socket_path(s: &str) -> String { s.to_string() }
fn configure_help() {}
fn positive_budget_limit_schema() {}
fn positive_count() {}
fn nullable<T>() {}
fn hook_scope_label(s: &str) -> &str { s }
fn unused_attr_callback() {}

struct Handler {
    event: String,
}
impl Handler {
    fn execution_mode(&self) -> &str { &self.event }
}

#[command(defer(configure_help))]
struct CliArgs {
    #[arg(long = "sock", value_parser = parse_socket_path)]
    sock: String,
    #[schemars(schema_with = "positive_budget_limit_schema")]
    budget: f64,
}

struct UnusedCliArgs {
    #[arg(value_parser = unused_attr_callback)]
    x: String,
}

#[derive(Deserialize)]
struct HistoryListWindows {
    #[serde(default, deserialize_with = "positive_count")]
    limit: Option<usize>,
    #[schemars(default, schema_with = "nullable::<String>")]
    name: Option<String>,
}

#[tracing::instrument(
    level = "trace",
    skip_all,
    fields(
        process.id = crate::telemetry::trace_process_id(id),
        hook.scope = hook_scope_label(handler.execution_mode()),
    )
)]
fn run_hook(id: &str, handler: &Handler) {
    let _ = contains_source_envelope(id);
}

fn merge_otel_metadata() {}
fn dead_macro_helper() {}

struct HelperTargets;
impl HelperTargets {
    fn merge_layer(&self) {}
}

macro_rules! otel_merge_functions {
    ($($field:ident),+ $(,)?) => {
        pub(crate) fn merge_otel_requirements(targets: &HelperTargets) {
            merge_otel_metadata();
            targets.merge_layer();
        }
    };
}

otel_merge_functions!(a, b);

macro_rules! unused_gen_macro {
    () => {
        fn never_called_generated() {
            dead_macro_helper();
        }
    };
}

unused_gen_macro!();

macro_rules! register_tools {
    ($($req:ty),+ $(,)?) => {
        pub(crate) fn history_notes_tools() {
            tool_spec();
        }
    };
}

fn tool_spec() {}

register_tools!(HistoryListWindows);

fn main() {
    let _args = CliArgs { sock: String::new(), budget: 1.0 };
    let h = Handler { event: "ok".into() };
    run_hook("1", &h);
    let t = HelperTargets;
    merge_otel_requirements(&t);
    history_notes_tools();
}
"#,
    )
    .unwrap();

    let dead = analyze_rust_dead(root);
    let is_dead = |sym: &str| dead.symbols.iter().any(|s| s.symbol == sym);

    for live_sym in [
        "contains_envelope",
        "trace_process_id",
        "parse_socket_path",
        "configure_help",
        "positive_budget_limit_schema",
        "positive_count",
        "nullable",
        "hook_scope_label",
        "Handler::execution_mode",
        "merge_otel_metadata",
        "HelperTargets::merge_layer",
        "tool_spec",
    ] {
        assert!(
            !is_dead(live_sym),
            "Expected {live_sym} to be live; dead={:?}",
            dead.symbols
        );
    }

    for dead_sym in [
        "unused_framing_fn",
        "dead_telemetry_fn",
        "unused_attr_callback",
        "dead_macro_helper",
    ] {
        assert!(
            is_dead(dead_sym),
            "Expected {dead_sym} to remain dead; dead={:?}",
            dead.symbols
        );
    }
}

#[test]
fn test_rust_cfg_test_propagation_type_lookup_and_attrs() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("src/a")).unwrap();
    fs::create_dir_all(root.join("src/b")).unwrap();
    fs::create_dir_all(root.join("src/sub")).unwrap();
    fs::create_dir_all(root.join("src/test_support")).unwrap();
    fs::create_dir_all(root.join("benches")).unwrap();

    fs::write(
        root.join("Cargo.toml"),
        r#"
[package]
name = "cfg_prop_demo"
version = "0.1.0"
"#,
    )
    .unwrap();

    fs::write(
        root.join("src/test_support.rs"),
        r#"
mod nested_fixture;
pub fn make_test_env() {
    nested_fixture::seed();
}
"#,
    )
    .unwrap();

    fs::write(
        root.join("src/test_support/nested_fixture.rs"),
        r#"
pub fn seed() {}
"#,
    )
    .unwrap();

    fs::write(
        root.join("src/inner_cfg_test.rs"),
        r#"
#![cfg(test)]
pub fn inner_test_helper() {}
"#,
    )
    .unwrap();

    // Associated type `type Selection` in module a must not shadow `struct Selection` in module b.
    fs::write(
        root.join("src/a/mod.rs"),
        r#"
pub trait HasSelection {
    type Selection;
}
pub struct Decoy;
impl HasSelection for Decoy {
    type Selection = u8;
}
pub struct Session;
impl Session {
    pub fn decoy_run(&self) {}
}
"#,
    )
    .unwrap();

    fs::write(
        root.join("src/b/mod.rs"),
        r#"
pub struct Selection;
impl Selection {
    pub fn apply(&self) {}
    pub fn unused_sel(&self) {}
}
pub struct Session;
impl Session {
    pub fn real_run(&self) {}
}
"#,
    )
    .unwrap();

    // Parent module with private `use ... as SessionAlias;` inherited by submodule via `use super::*;`.
    fs::write(
        root.join("src/sub/mod.rs"),
        r#"
use crate::b::Session as SessionAlias;
pub mod child;
pub fn run_parent() {
    let s = SessionAlias;
    child::drive(&s);
}
"#,
    )
    .unwrap();

    fs::write(
        root.join("src/sub/child.rs"),
        r#"
use super::*;
pub fn drive(s: &SessionAlias) {
    s.real_run();
}
"#,
    )
    .unwrap();

    fs::write(
        root.join("src/platform.rs"),
        r#"
pub struct Platform;
impl Platform {
    pub fn open() -> Self { Self }
    pub fn service(&self) {}
}
"#,
    )
    .unwrap();

    fs::write(
        root.join("src/platform_fallback.rs"),
        r#"
pub struct Platform;
impl Platform {
    pub fn open() -> Self { Self }
    pub fn service(&self) {}
}
"#,
    )
    .unwrap();

    fs::write(
        root.join("src/platform_win.rs"),
        r#"
pub struct Platform;
impl Platform {
    pub fn open() -> Self { Self }
    pub fn service(&self) {}
}
"#,
    )
    .unwrap();

    fs::write(
        root.join("src/linux_warn.rs"),
        r#"
pub fn system_warning() {}
"#,
    )
    .unwrap();

    fs::write(
        root.join("benches/perf.rs"),
        r#"
fn bench_helper() {}
#[divan::bench]
fn bench_entry() {
    bench_helper();
}
"#,
    )
    .unwrap();

    fs::write(
        root.join("src/main.rs"),
        r#"
mod a;
mod b;
mod sub;
mod linux_warn;
#[cfg(test)]
// Comment between #[cfg(test)] and mod item must not wipe pending_attrs!
mod test_support;
mod inner_cfg_test;

#[cfg_attr(target_os = "macos", path = "platform_fallback.rs")]
#[cfg_attr(target_os = "windows", path = "platform_win.rs")]
mod platform;

#[cfg(target_os = "linux")]
pub use linux_warn::system_warning;
#[cfg(not(target_os = "linux"))]
pub fn system_warning() {}

#[ctor::ctor]
fn init_global() {
    ctor_helper();
}
fn ctor_helper() {}

fn use_selection(sel: &crate::b::Selection) {
    sel.apply();
}

fn dead_prod_fn() {}

fn main() {
    use_selection(&b::Selection);
    sub::run_parent();
    let p = platform::Platform::open();
    p.service();
    system_warning();
}
"#,
    )
    .unwrap();

    let dead_prod = analyze_rust_dead(root);
    let is_dead_prod = |file_suffix: &str, sym: &str| {
        dead_prod
            .symbols
            .iter()
            .any(|s| s.file.ends_with(file_suffix) && s.symbol == sym)
    };

    for (file, sym) in [
        ("src/test_support.rs", "make_test_env"),
        ("src/test_support/nested_fixture.rs", "seed"),
        ("src/inner_cfg_test.rs", "inner_test_helper"),
        ("benches/perf.rs", "bench_entry"),
        ("benches/perf.rs", "bench_helper"),
        ("src/b/mod.rs", "Selection::apply"),
        ("src/b/mod.rs", "Session::real_run"),
        ("src/platform.rs", "Platform::open"),
        ("src/platform.rs", "Platform::service"),
        ("src/platform_fallback.rs", "Platform::open"),
        ("src/platform_fallback.rs", "Platform::service"),
        ("src/platform_win.rs", "Platform::open"),
        ("src/platform_win.rs", "Platform::service"),
        ("src/linux_warn.rs", "system_warning"),
        ("src/main.rs", "system_warning"),
        ("src/main.rs", "init_global"),
        ("src/main.rs", "ctor_helper"),
    ] {
        assert!(
            !is_dead_prod(file, sym),
            "Expected {file}::{sym} to be live/excluded in prod; dead={:?}",
            dead_prod.symbols
        );
    }

    for (file, sym) in [
        ("src/a/mod.rs", "Session::decoy_run"),
        ("src/b/mod.rs", "Selection::unused_sel"),
        ("src/main.rs", "dead_prod_fn"),
    ] {
        assert!(
            is_dead_prod(file, sym),
            "Expected {file}::{sym} to remain dead in prod; dead={:?}",
            dead_prod.symbols
        );
    }
}

#[test]
fn test_rust_tuples_generics_select_cfg_and_ext_traits() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("src")).unwrap();

    fs::write(
        root.join("Cargo.toml"),
        r#"
[package]
name = "rust_batch3_demo"
version = "0.1.0"
"#,
    )
    .unwrap();

    fs::write(
        root.join("src/ext.rs"),
        r#"
pub trait ForeignConnExt {
    fn write_query(&self);
}
impl ForeignConnExt for external_db::Conn {
    fn write_query(&self) {
        ext_impl_helper();
    }
}
fn ext_impl_helper() {}

pub trait AccessBase {
    fn base_call(&self);
}
pub trait AccessExt: AccessBase {
    fn get_env_var(&self);
}
impl<T: AccessBase + ?Sized> AccessExt for T {
    fn get_env_var(&self) {
        blanket_ext_helper();
    }
}
fn blanket_ext_helper() {}
"#,
    )
    .unwrap();

    fs::write(
        root.join("src/unix_obs.rs"),
        r#"
pub struct UnixObserver;
impl UnixObserver {
    pub fn observe(&self) {}
}
"#,
    )
    .unwrap();

    fs::write(
        root.join("src/win_obs.rs"),
        r#"
pub struct WinObserver;
impl WinObserver {
    pub fn observe(&self) {}
}
"#,
    )
    .unwrap();

    fs::write(
        root.join("src/main.rs"),
        r#"
mod ext;
mod unix_obs;
mod win_obs;

use ext::{AccessBase, AccessExt, ForeignConnExt};
use std::sync::Arc;

#[cfg(unix)]
use unix_obs as imp;
#[cfg(windows)]
use win_obs as imp;

pub struct CustomError;
impl CustomError {
    pub fn sub_error_type(&self) {}
}

pub struct ViewSpec;
impl ViewSpec {
    pub fn label(&self) {}
}

const VIEWS: [ViewSpec; 1] = [ViewSpec];

pub enum DisplayTab {
    Analytics,
}
impl DisplayTab {
    pub fn tab_title(&self) {}
}

pub struct HintItem;
impl HintItem {
    pub fn render_hint(&self) {}
}

pub struct FieldEntry;
impl FieldEntry {
    pub fn field_key(&self) {}
}

pub struct InputEntry;
impl InputEntry {
    pub fn input_text(&self) {}
}

pub struct NetPerms;
impl NetPerms {
    pub fn is_empty(&self) -> bool { false }
}

pub struct TypeMapItem;
impl TypeMapItem {
    pub fn from_typemap(&self) {}
    pub fn from_init(&self) {}
}

pub struct Value;
impl Value {
    pub fn render_val(&self) {}
}

pub trait DiffConsumer {
    fn consume_diff(&mut self);
}
#[derive(Default)]
pub struct PatchConsumer;
impl DiffConsumer for PatchConsumer {
    fn consume_diff(&mut self) {
        patch_consumer_helper();
    }
}
fn patch_consumer_helper() {}

pub struct Watcher {
    #[cfg(unix)]
    inner: unix_obs::UnixObserver,
    #[cfg(windows)]
    inner: win_obs::WinObserver,
}
impl Watcher {
    fn poll(&self) {
        self.inner.observe();
    }
}

pub struct Client {
    label: String,
}
impl Client {
    fn fail_fast(&self) {}
}

pub struct SessionHolder {
    cached: Option<Client>,
}
impl SessionHolder {
    fn cached_client(&self) -> Option<Client> { None }
    fn run_fail_fast(&self) {
        let client = match self.cached_client() {
            Some(c) => c,
            None => return,
        };
        client.fail_fast();
    }
}

pub struct SelectTarget;
impl SelectTarget {
    fn on_select(&self) {}
    fn needs_refresh(&self) -> bool { true }
}

pub struct SelectWrapper {
    inner: std::cell::RefCell<SelectTarget>,
}

mod inline_serde {
    pub fn serialize() {}
    pub fn deserialize() {}
}

#[derive(serde::Serialize)]
pub struct TupleModel(#[serde(with = "inline_serde")] u64);

fn make_tooltip_data() {}
lazy_static::lazy_static! {
    static ref ALL_TOOLTIPS: Vec<&'static str> = {
        make_tooltip_data();
        vec![]
    };
}

fn fallible_op() -> Result<NetPerms, CustomError> {
    Err(CustomError)
}

fn get_pair() -> Option<(u64, Arc<HintItem>)> {
    None
}

fn get_entries() -> Vec<(FieldEntry, InputEntry)> {
    Vec::new()
}

fn run_ext_conn(conn: &external_db::Conn, access: &dyn AccessBase) {
    conn.write_query();
    access.get_env_var();
}

fn use_typemap(ext: &external::Extensions) {
    if let Some(item) = ext.get::<TypeMapItem>() {
        item.from_typemap();
    }
    let init = ext.get_or_insert_with(TypeMapItem::default);
    init.from_init();
}

fn unused_fn_marker() {}

fn main() {
    let _ = ALL_TOOLTIPS.len();
    let _ = TupleModel(1);
    VIEWS[0].label();
    DisplayTab::Analytics.tab_title();
    let v = Value;
    v.render_val();

    if let Err(err) = fallible_op() {
        err.sub_error_type();
    }
    let _ = fallible_op().ok().filter(|p| !p.is_empty());

    let pair = get_pair();
    match (pair, Some(HintItem)) {
        (Some((_, h1)), Some(h2)) => {
            h1.render_hint();
            h2.render_hint();
        }
        _ => {}
    }
    for (_i, (f, inp)) in get_entries().iter().enumerate() {
        f.field_key();
        inp.input_text();
    }

    let mut consumer: Option<(u64, Box<dyn DiffConsumer>)> =
        Some((0, Box::<PatchConsumer>::default()));
    if let Some((_, c)) = consumer.as_mut() {
        c.consume_diff();
    }

    let w = Watcher { inner: unix_obs::UnixObserver };
    w.poll();
    let _ = imp::UnixObserver;

    let sh = SessionHolder { cached: None };
    sh.run_fail_fast();

    let sel_wrap = SelectWrapper {
        inner: std::cell::RefCell::new(SelectTarget),
    };
    let sel_target = SelectTarget;
    tokio::select! {
        _ = async {} => {
            sel_target.on_select();
        }
    }
    let _ = matches!(sel_wrap.inner.borrow().needs_refresh(), true);
    let _ = (run_ext_conn, use_typemap);
}
"#,
    )
    .unwrap();

    let dead = analyze_rust_dead(root);
    let is_dead = |sym: &str| dead.symbols.iter().any(|s| s.symbol == sym);

    for live_sym in [
        "CustomError::sub_error_type",
        "ViewSpec::label",
        "DisplayTab::tab_title",
        "HintItem::render_hint",
        "FieldEntry::field_key",
        "InputEntry::input_text",
        "NetPerms::is_empty",
        "TypeMapItem::from_typemap",
        "TypeMapItem::from_init",
        "Value::render_val",
        "PatchConsumer::consume_diff",
        "patch_consumer_helper",
        "UnixObserver::observe",
        "WinObserver::observe",
        "Client::fail_fast",
        "SelectTarget::on_select",
        "SelectTarget::needs_refresh",
        "serialize",
        "deserialize",
        "make_tooltip_data",
        "ext_impl_helper",
        "blanket_ext_helper",
    ] {
        assert!(
            !is_dead(live_sym),
            "Expected {live_sym} to be live; dead={:?}",
            dead.symbols
        );
    }

    assert!(
        is_dead("unused_fn_marker"),
        "Expected unused_fn_marker to remain dead; dead={:?}",
        dead.symbols
    );
}

#[test]
fn test_ts_generators_tests_dir_and_qualifier_disambiguation() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("sdk/src")).unwrap();
    fs::create_dir_all(root.join("sdk/tests")).unwrap();
    fs::create_dir_all(root.join("src/routes/tests")).unwrap();
    fs::create_dir_all(root.join("src/lib")).unwrap();
    fs::create_dir_all(root.join("tests/routes")).unwrap();

    fs::write(
        root.join("sdk/src/thread.ts"),
        r#"
export class Thread {
  run(): string {
    return "ok";
  }
  start(): void {}
  unusedThreadMethod(): void {}
}
"#,
    )
    .unwrap();

    fs::write(
        root.join("sdk/src/worker.ts"),
        r#"
export class Worker {
  start(): void {}
}
export function makeWorker(): any {
  return new Worker();
}
"#,
    )
    .unwrap();

    fs::write(
        root.join("sdk/src/gen.ts"),
        r#"
export function* prodGenLive() {
  yield 1;
}
export function* prodGenDead() {
  yield 2;
}
"#,
    )
    .unwrap();

    fs::write(
        root.join("src/lib/results.ts"),
        r#"
import { makeWorker } from "../../sdk/src/worker";
import { prodGenLive } from "../../sdk/src/gen";

export function fetchResults() {
  const thread = makeWorker();
  thread.start();
  return [...prodGenLive()];
}
"#,
    )
    .unwrap();

    fs::write(
        root.join("src/lib/route_builder.ts"),
        r#"
export function buildRoute() {
  return "/tests";
}
"#,
    )
    .unwrap();

    fs::write(
        root.join("tests/routes/setup.ts"),
        r#"
import { buildRoute } from "../../src/lib/route_builder";
buildRoute();
"#,
    )
    .unwrap();

    fs::write(
        root.join("src/routes/tests/queries.ts"),
        r#"
import { fetchResults } from "../../lib/results";

export function loadTestQueries() {
  return fetchResults();
}
"#,
    )
    .unwrap();

    fs::write(
        root.join("src/routes/tests/+page.ts"),
        r#"
import { loadTestQueries } from "./queries";

export function load() {
  return loadTestQueries();
}
"#,
    )
    .unwrap();

    fs::write(
        root.join("sdk/src/exec.ts"),
        r#"
export class CodexExec {
  run(): string {
    return "exec";
  }
}
"#,
    )
    .unwrap();

    fs::write(
        root.join("sdk/tests/proxy.ts"),
        r#"
export function* genStream() {
  yield 1;
}
export function helperInTestsDir() {
  return [...genStream()];
}
"#,
    )
    .unwrap();

    fs::write(
        root.join("sdk/tests/run.test.ts"),
        r#"
import { helperInTestsDir } from "./proxy";

function testRun(thread: any) {
  helperInTestsDir();
  return thread.run();
}
testRun({});
"#,
    )
    .unwrap();

    let ignores = KagamiConfig::default().build_ignore_globset().unwrap();
    let files = discover_files(root, &ignores, None).unwrap();
    let graph = CodeGraph::build(root, &files, false).unwrap();

    let dead_all = analyze_dead(
        &graph,
        &DeadOptions {
            scope: DeadScope::All,
            langs: None,
            allowlist: std::collections::HashSet::new(),
            include_clusters: true,
            path_filter: None,
            exact_paths: None,
            min_confidence: Confidence::Heuristic,
            kinds: DeadKinds::Callables,
        },
    );
    let is_dead_all = |sym: &str| dead_all.symbols.iter().any(|s| s.symbol == sym);

    assert!(
        graph.symbols.values().any(|s| s.name == "genStream"),
        "Expected generator function genStream to be extracted into graph.symbols"
    );
    assert!(
        graph.symbols.values().any(|s| s.name == "prodGenLive"),
        "Expected generator function prodGenLive to be extracted into graph.symbols"
    );
    assert!(
        graph.symbols.values().any(|s| s.name == "prodGenDead"),
        "Expected generator function prodGenDead to be extracted into graph.symbols"
    );
    assert!(
        !is_dead_all("genStream"),
        "Expected generator function genStream to be live; dead={:?}",
        dead_all.symbols
    );
    assert!(
        !is_dead_all("prodGenLive"),
        "Expected called production generator prodGenLive to be live; dead={:?}",
        dead_all.symbols
    );
    assert!(
        is_dead_all("prodGenDead"),
        "Expected uncalled production generator prodGenDead to be dead; dead={:?}",
        dead_all.symbols
    );
    assert!(
        !is_dead_all("Worker.start"),
        "Expected Worker.start to stay live when variable named thread holds a Worker; dead={:?}",
        dead_all.symbols
    );
    assert!(
        !is_dead_all("Thread.run"),
        "Expected Thread.run to be resolved via qualifier disambiguation; dead={:?}",
        dead_all.symbols
    );
    assert!(
        is_dead_all("CodexExec.run"),
        "Expected CodexExec.run to remain dead when only thread.run() is called; dead={:?}",
        dead_all.symbols
    );
    assert!(
        is_dead_all("Thread.unusedThreadMethod"),
        "Expected Thread.unusedThreadMethod to remain dead; dead={:?}",
        dead_all.symbols
    );

    let dead_prod = analyze_dead(
        &graph,
        &DeadOptions {
            scope: DeadScope::Prod,
            langs: None,
            allowlist: std::collections::HashSet::new(),
            include_clusters: true,
            path_filter: None,
            exact_paths: None,
            min_confidence: Confidence::Heuristic,
            kinds: DeadKinds::Callables,
        },
    );
    assert!(
        !dead_prod
            .symbols
            .iter()
            .any(|s| s.file.contains("sdk/tests/")),
        "Expected files under sdk/tests/ to be excluded from --scope prod; dead={:?}",
        dead_prod.symbols
    );
    assert!(
        !dead_prod
            .symbols
            .iter()
            .any(|s| s.symbol == "loadTestQueries"),
        "Expected colocated helper src/routes/tests/queries.ts to stay live in --scope prod; dead={:?}",
        dead_prod.symbols
    );
    assert!(
        !dead_prod.symbols.iter().any(|s| s.symbol == "fetchResults"),
        "Expected helper called by SvelteKit route src/routes/tests/+page.ts to stay live in --scope prod; dead={:?}",
        dead_prod.symbols
    );
    assert!(
        !dead_prod.symbols.iter().any(|s| s.symbol == "prodGenLive"),
        "Expected prodGenLive called via src/routes/tests/+page.ts to stay live in --scope prod; dead={:?}",
        dead_prod.symbols
    );
    assert!(
        dead_prod.symbols.iter().any(|s| s.symbol == "prodGenDead"),
        "Expected uncalled prodGenDead to be dead in --scope prod; dead={:?}",
        dead_prod.symbols
    );
    assert!(
        dead_prod.symbols.iter().any(|s| s.symbol == "buildRoute"),
        "Expected tests/routes/setup.ts to stay classified as test so buildRoute is dead in --scope prod; dead={:?}",
        dead_prod.symbols
    );
}

#[test]
fn test_rust_pr20_review_regressions() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("src/outer/inner")).unwrap();
    fs::create_dir_all(root.join("src/bin/tools")).unwrap();
    fs::create_dir_all(root.join("src/bin/subbin/tools")).unwrap();
    fs::create_dir_all(root.join("src/bin/tool")).unwrap();
    fs::create_dir_all(root.join("src/helpers")).unwrap();
    fs::create_dir_all(root.join("src/feature/helpers")).unwrap();
    fs::create_dir_all(root.join("src/platform/support")).unwrap();
    fs::create_dir_all(root.join("src/examples/client")).unwrap();
    fs::create_dir_all(root.join("src/dir_worker")).unwrap();
    fs::create_dir_all(root.join("src/branch/selected")).unwrap();
    fs::create_dir_all(root.join("src/bin/custom_entry")).unwrap();
    fs::create_dir_all(root.join("src/adapters")).unwrap();
    fs::create_dir_all(root.join("src/other")).unwrap();
    fs::create_dir_all(root.join("src/nested_outer/inner_ov")).unwrap();
    fs::create_dir_all(root.join("src/cond_support")).unwrap();
    fs::create_dir_all(root.join("src/cond_alt")).unwrap();
    fs::create_dir_all(root.join("src/bin/server")).unwrap();
    fs::create_dir_all(root.join("src/unix_layout")).unwrap();
    fs::create_dir_all(root.join("src/portable_layout")).unwrap();
    fs::create_dir_all(root.join("src/exh_layout")).unwrap();
    fs::create_dir_all(root.join("src/exh_unix")).unwrap();
    fs::create_dir_all(root.join("src/exh_portable")).unwrap();
    fs::create_dir_all(root.join("src/test_sel")).unwrap();
    fs::create_dir_all(root.join("src/prod_sel")).unwrap();
    fs::create_dir_all(root.join("named_pkg/src/bin")).unwrap();
    fs::create_dir_all(root.join("cli/src")).unwrap();
    fs::create_dir_all(root.join("shared/sub")).unwrap();
    fs::create_dir_all(root.join("app")).unwrap();

    fs::write(
        root.join("Cargo.toml"),
        r#"[package]
name = "review_reg"
version = "0.1.0"
edition = "2024"

[[bin]]
name = "custom_app"
path = "app/entry.rs"

[[bin]]
name = "custom_entry_bin"
path = "src/bin/custom_entry/entry.rs"

[[bin]]
name = "standalone_api_bin"
path = "src/bin/api.rs"
"#,
    )
    .unwrap();

    // Standalone explicit binary src/bin/api.rs alongside auto-discovered src/bin/server/main.rs
    fs::write(
        root.join("src/bin/api.rs"),
        r#"
pub fn srv_api_run() {}
fn main() {}
"#,
    )
    .unwrap();
    fs::write(
        root.join("src/bin/server/main.rs"),
        r#"
mod api;
mod worker;
fn main() {
    worker::run();
}
"#,
    )
    .unwrap();
    fs::write(
        root.join("src/bin/server/api.rs"),
        r#"
pub fn srv_api_run() {}
"#,
    )
    .unwrap();
    fs::write(
        root.join("src/bin/server/worker.rs"),
        r#"
pub fn run() {
    crate::api::srv_api_run();
}
"#,
    )
    .unwrap();

    // Conditional-before-unconditional #[path] + exhaustive complementary cfg_attr
    fs::write(
        root.join("src/unix_layout/fixtures.rs"),
        r#"
pub fn unix_layout_fixture() {}
"#,
    )
    .unwrap();
    fs::write(
        root.join("src/portable_layout/fixtures.rs"),
        r#"
pub fn portable_layout_fixture() {}
"#,
    )
    .unwrap();
    fs::write(
        root.join("src/exh_layout/fixtures.rs"),
        r#"
pub fn orphan_default_layout_fn() {}
"#,
    )
    .unwrap();
    fs::write(
        root.join("src/exh_unix/fixtures.rs"),
        r#"
pub fn exh_unix_fixture() {}
"#,
    )
    .unwrap();
    fs::write(
        root.join("src/exh_portable/fixtures.rs"),
        r#"
pub fn exh_portable_fixture() {}
"#,
    )
    .unwrap();

    // #[cfg_attr(test, path = "test_sel")] before #[path = "prod_sel"]: test variant must not keep prod probe live
    fs::write(
        root.join("src/test_sel/backend.rs"),
        r#"
pub fn run_sel() {
    crate::test_only_probe();
}
"#,
    )
    .unwrap();
    fs::write(
        root.join("src/prod_sel/backend.rs"),
        r#"
pub fn run_sel() {}
"#,
    )
    .unwrap();

    // Name-only [[bin]] with autobins = false
    fs::write(
        root.join("named_pkg/Cargo.toml"),
        r#"[package]
name = "named_pkg"
version = "0.1.0"
edition = "2024"
autobins = false

[[bin]]
name = "named_only"
"#,
    )
    .unwrap();
    fs::write(root.join("named_pkg/src/lib.rs"), "").unwrap();
    fs::write(
        root.join("named_pkg/src/bin/named_only.rs"),
        r#"
#[cfg(test)]
mod fixtures;
fn main() {}
"#,
    )
    .unwrap();
    fs::write(
        root.join("named_pkg/src/bin/fixtures.rs"),
        r#"
pub fn named_only_bin_fixture() {}
"#,
    )
    .unwrap();

    // Custom entry filename under src/bin/custom_entry/entry.rs with sibling worker.rs calling crate::api::custom_entry_run()
    fs::write(
        root.join("src/bin/custom_entry/entry.rs"),
        r#"
mod api;
mod worker;
fn main() {
    worker::start();
}
"#,
    )
    .unwrap();
    fs::write(
        root.join("src/bin/custom_entry/api.rs"),
        r#"
pub fn custom_entry_run() {}
"#,
    )
    .unwrap();
    fs::write(
        root.join("src/bin/custom_entry/worker.rs"),
        r#"
pub fn start() {
    crate::api::custom_entry_run();
}
"#,
    )
    .unwrap();

    // Nested #[path] inside a #[path]-loaded file + same-named competing module
    fs::write(
        root.join("src/worker_impl.rs"),
        r#"
pub mod adapters {
    #[path = "custom.rs"]
    pub mod chosen;
    pub fn invoke() {
        chosen::run_nested();
    }
}
"#,
    )
    .unwrap();
    fs::write(
        root.join("src/adapters/custom.rs"),
        r#"
pub fn run_nested() {}
"#,
    )
    .unwrap();
    fs::write(
        root.join("src/other/chosen.rs"),
        r#"
pub fn run_nested() {}
"#,
    )
    .unwrap();

    // Inline #[path = "."] mod support { #[cfg(test)] #[path = "fixture_impl.rs"] mod fixtures; }
    fs::write(
        root.join("src/fixture_impl.rs"),
        r#"
pub fn inline_dot_path_fixture() {}
"#,
    )
    .unwrap();

    // Nested inline #[path] beneath an ordinary inline module: outer/inner_ov/fixtures.rs
    fs::write(
        root.join("src/nested_outer/inner_ov/fixtures.rs"),
        r#"
pub fn nested_inline_override_fixture() {}
"#,
    )
    .unwrap();

    // Conditional #[cfg_attr(..., path = "cond_alt")] on inline mod keeps both default and alt fixtures
    fs::write(
        root.join("src/cond_support/fixtures.rs"),
        r#"
pub fn cond_default_fixture() {}
"#,
    )
    .unwrap();
    fs::write(
        root.join("src/cond_alt/fixtures.rs"),
        r#"
pub fn cond_alt_fixture() {}
"#,
    )
    .unwrap();

    // Binary crate root src/bin/admin.rs -> src/bin/tools/fixtures.rs
    fs::write(
        root.join("src/bin/admin.rs"),
        r#"
mod tools {
    #[cfg(test)]
    mod fixtures;
}
fn main() {}
"#,
    )
    .unwrap();
    fs::write(
        root.join("src/bin/tools/fixtures.rs"),
        r#"
pub fn bin_fixture_helper() {}
"#,
    )
    .unwrap();

    // Custom [[bin]] root app/entry.rs calling crate::api::make().go()
    fs::write(
        root.join("app/entry.rs"),
        r#"
#[cfg(test)]
mod fixtures;

pub struct CustomClient;
impl CustomClient {
    pub fn go(&self) {}
}
mod api {
    use super::CustomClient;
    pub fn make() -> CustomClient {
        CustomClient
    }
}
fn main() {
    let c = crate::api::make();
    c.go();
}
"#,
    )
    .unwrap();
    fs::write(
        root.join("app/fixtures.rs"),
        r#"
pub fn custom_bin_fixture() {}
"#,
    )
    .unwrap();

    // Binary child module src/bin/subbin/main.rs -> tools.rs -> tools/fixtures.rs
    fs::write(
        root.join("src/bin/subbin/main.rs"),
        r#"
mod tools;
fn main() {}
"#,
    )
    .unwrap();
    fs::write(
        root.join("src/bin/subbin/tools.rs"),
        r#"
#[cfg(test)]
mod fixtures;
"#,
    )
    .unwrap();
    fs::write(
        root.join("src/bin/subbin/tools/fixtures.rs"),
        r#"
pub fn subbin_tool_fixture() {}
"#,
    )
    .unwrap();

    // Disjoint same-named fixtures: src/helpers/fixtures.rs (test-only from main.rs)
    // vs src/feature/helpers/fixtures.rs (prod from feature.rs)
    fs::write(
        root.join("src/helpers/fixtures.rs"),
        r#"
pub fn root_test_fixture() {}
"#,
    )
    .unwrap();
    fs::write(
        root.join("src/feature.rs"),
        r#"
pub mod helpers {
    pub mod fixtures;
}
"#,
    )
    .unwrap();
    fs::write(
        root.join("src/feature/helpers/fixtures.rs"),
        r#"
pub fn feature_prod_fixture() {}
"#,
    )
    .unwrap();

    // Parent-relative Cargo target path: cli/Cargo.toml -> ../shared/entry.rs
    fs::write(
        root.join("cli/Cargo.toml"),
        r#"[package]
name = "cli_app"
version = "0.1.0"
edition = "2024"

[[bin]]
name = "shared_cli"
path = "../shared/entry.rs"
"#,
    )
    .unwrap();
    fs::write(root.join("cli/src/lib.rs"), "").unwrap();
    fs::write(
        root.join("shared/entry.rs"),
        r#"
mod sub {
    #[cfg(test)]
    mod fixtures;
}
fn main() {}
"#,
    )
    .unwrap();
    fs::write(
        root.join("shared/sub/fixtures.rs"),
        r#"
pub fn shared_cli_fixture() {}
"#,
    )
    .unwrap();

    // Binary under src/bin/tool/main.rs with inline mod api vs library src/api.rs
    fs::write(
        root.join("src/bin/tool/main.rs"),
        r#"
mod api {
    pub fn bin_api_run() {}
}
fn main() {
    crate::api::bin_api_run();
}
"#,
    )
    .unwrap();

    // #[path = "platform/linux.rs"] mod platform_mod; -> src/platform/support/fixtures.rs
    fs::write(
        root.join("src/platform/linux.rs"),
        r#"
mod support {
    #[cfg(test)]
    mod fixtures;
}
"#,
    )
    .unwrap();
    fs::write(
        root.join("src/platform/support/fixtures.rs"),
        r#"
pub fn path_override_fixture() {}
"#,
    )
    .unwrap();

    // Ordinary module under src/examples/ (not a Cargo example target) -> src/examples/client/fixtures.rs
    fs::write(
        root.join("src/examples.rs"),
        r#"
pub mod client;
"#,
    )
    .unwrap();
    fs::write(
        root.join("src/examples/client.rs"),
        r#"
#[cfg(test)]
mod fixtures;
"#,
    )
    .unwrap();
    fs::write(
        root.join("src/examples/client/fixtures.rs"),
        r#"
pub fn src_examples_client_fixture() {}
"#,
    )
    .unwrap();

    // Cross-file crate::api::nested::make() must resolve to src/api.rs, not worker.rs's inline api::nested
    fs::write(
        root.join("src/api.rs"),
        r#"
pub fn bin_api_run() {}
pub fn api_init() {}
pub mod nested {
    pub fn make() {}
}
"#,
    )
    .unwrap();

    // Directory module src/dir_worker/mod.rs calling crate::api::api_init() must reach src/api.rs, not local inline api
    fs::write(
        root.join("src/dir_worker/mod.rs"),
        r#"
mod api {
    pub fn api_init() {}
}
pub fn run_dir_worker() {
    crate::api::api_init();
}
"#,
    )
    .unwrap();

    // Top-level #[path = "selected.rs"] in src/branch.rs must NOT mark src/branch/selected.rs as path-loaded
    fs::write(
        root.join("src/selected.rs"),
        r#"
pub fn chosen_selected() {}
"#,
    )
    .unwrap();
    fs::write(
        root.join("src/branch.rs"),
        r#"
#[path = "selected.rs"]
pub mod chosen;
pub mod selected;
"#,
    )
    .unwrap();
    fs::write(
        root.join("src/branch/selected.rs"),
        r#"
#[cfg(test)]
mod fixtures;
"#,
    )
    .unwrap();
    fs::write(
        root.join("src/branch/selected/fixtures.rs"),
        r#"
pub fn branch_selected_fixture() {}
"#,
    )
    .unwrap();
    fs::write(
        root.join("src/worker.rs"),
        r#"
mod api {
    pub mod nested {
        pub fn make() {}
    }
}
pub fn run_worker() {
    crate::api::nested::make();
}
"#,
    )
    .unwrap();

    // Nested inline module inside non-root file outer.rs -> outer/inner/fixtures.rs
    fs::write(
        root.join("src/outer.rs"),
        r#"
pub mod inner {
    #[cfg(test)]
    mod fixtures;
}
"#,
    )
    .unwrap();

    fs::write(
        root.join("src/outer/inner/fixtures.rs"),
        r#"
pub fn nested_fixture_helper() {}
"#,
    )
    .unwrap();

    // Multi-platform constructor with short method name go() (below 5-char fallback)
    fs::write(
        root.join("src/plat_unix.rs"),
        r#"
pub struct Plat;
impl Plat {
    pub fn open() -> Self { Self }
    pub fn go(&self) {}
}
"#,
    )
    .unwrap();
    fs::write(
        root.join("src/plat_win.rs"),
        r#"
pub struct Plat;
impl Plat {
    pub fn open() -> Self { Self }
    pub fn go(&self) {}
}
"#,
    )
    .unwrap();
    fs::write(
        root.join("src/plat_mac.rs"),
        r#"
pub struct Plat;
impl Plat {
    pub fn open() -> Self { Self }
    pub fn go(&self) {}
}
"#,
    )
    .unwrap();

    // Re-exported platform function
    fs::write(
        root.join("src/windows.rs"),
        r#"
pub fn run_windows() {}
"#,
    )
    .unwrap();

    // Separate modules for map_err error-type test
    fs::write(
        root.join("src/raw_err.rs"),
        r#"
pub struct RawError;
impl RawError {
    pub fn report(&self) {}
}
pub fn parse_raw() -> Result<(), RawError> {
    Err(RawError)
}
"#,
    )
    .unwrap();
    fs::write(
        root.join("src/pub_err.rs"),
        r#"
pub struct PublicError;
impl PublicError {
    pub fn report(&self) {}
}
"#,
    )
    .unwrap();

    fs::write(
        root.join("src/main.rs"),
        r#"
mod outer;
mod windows;
mod raw_err;
mod pub_err;
mod feature;
mod api;
mod worker;
mod dir_worker;
mod branch;
mod examples;
#[path = "platform/linux.rs"]
mod platform_mod;
#[path = "worker_impl.rs"]
mod path_worker;
#[path = "."]
mod inline_dot_support {
    #[cfg(test)]
    #[path = "fixture_impl.rs"]
    mod fixtures;
}
mod nested_outer {
    #[path = "inner_ov"]
    mod inner {
        #[cfg(test)]
        mod fixtures;
    }
}
#[cfg_attr(feature = "alternate", path = "cond_alt")]
mod cond_support {
    #[cfg(test)]
    mod fixtures;
}
#[cfg_attr(unix, path = "unix_layout")]
#[path = "portable_layout"]
mod cond_before_fallback {
    #[cfg(test)]
    mod fixtures;
}
#[cfg_attr(unix, path = "exh_unix")]
#[cfg_attr(not(unix), path = "exh_portable")]
mod exh_layout {
    #[cfg(test)]
    mod fixtures;
}
#[cfg_attr(all(test, unix), path = "test_sel")]
#[path = "prod_sel"]
mod test_vs_prod_sel {
    pub mod backend;
}
fn test_only_probe() {}

mod helpers {
    #[cfg(test)]
    mod fixtures;
}

#[cfg_attr(target_os = "linux", path = "plat_unix.rs")]
#[cfg_attr(target_os = "windows", path = "plat_win.rs")]
#[cfg_attr(target_os = "macos", path = "plat_mac.rs")]
mod plat;

#[cfg(unix)]
mod imp {
    pub fn run() {}
}
#[cfg(windows)]
mod imp {
    pub use crate::windows::run_windows as run;
}

// Doc mentioning "criterion" must NOT mark prod code as test
#[doc = "Updates the selection criterion."]
fn update_criterion() {
    criterion_prod_helper();
}
fn criterion_prod_helper() {}

// Out-of-scope inline module trait must NOT be kept live by stdlib text.trim()
mod legacy {
    pub trait Trim {
        fn trim(&self) {
            legacy_cleanup();
        }
    }
    fn legacy_cleanup() {}
}

// Aliased parent extension trait import (`use super::Ext as Alias;`)
mod ext_parent {
    pub trait CheckExt {
        fn check_val(&self) {
            record_check();
        }
    }
    impl CheckExt for str {}
    fn record_check() {}

    pub mod inner {
        use super::CheckExt as Alias;
        pub fn run_check() {
            "text".check_val();
        }
    }
}

fn main() {
    update_criterion();
    imp::run();
    ext_parent::inner::run_check();
    worker::run_worker();
    dir_worker::run_dir_worker();
    branch::chosen::chosen_selected();
    path_worker::adapters::invoke();
    test_vs_prod_sel::backend::run_sel();
    feature::helpers::fixtures::feature_prod_fixture();
    let p = plat::Plat::open();
    p.go();
    let text = String::from(" hi ");
    let _ = text.trim();
    if let Err(err) = raw_err::parse_raw().map_err(|_| pub_err::PublicError) {
        err.report();
    }
}
"#,
    )
    .unwrap();

    let dead_prod = analyze_rust_dead(root);
    let is_dead = |file_suffix: &str, sym: &str| {
        dead_prod
            .symbols
            .iter()
            .any(|s| s.file.ends_with(file_suffix) && s.symbol == sym)
    };

    assert!(
        !is_dead("src/outer/inner/fixtures.rs", "nested_fixture_helper"),
        "Expected nested #[cfg(test)] fixture under outer/inner/ to be excluded from prod; dead={:?}",
        dead_prod.symbols
    );
    assert!(
        !is_dead("src/bin/tools/fixtures.rs", "bin_fixture_helper"),
        "Expected src/bin/admin.rs #[cfg(test)] fixture under src/bin/tools/ to be excluded from prod; dead={:?}",
        dead_prod.symbols
    );
    assert!(
        !is_dead("app/entry.rs", "CustomClient::go"),
        "Expected crate::api::make().go() in custom [[bin]] app/entry.rs to keep CustomClient::go live; dead={:?}",
        dead_prod.symbols
    );
    assert!(
        !is_dead("app/fixtures.rs", "custom_bin_fixture"),
        "Expected custom [[bin]] top-level #[cfg(test)] mod fixtures to exclude app/fixtures.rs from prod; dead={:?}",
        dead_prod.symbols
    );
    assert!(
        !is_dead("src/bin/subbin/tools/fixtures.rs", "subbin_tool_fixture"),
        "Expected binary child module src/bin/subbin/tools.rs #[cfg(test)] fixture to be excluded from prod; dead={:?}",
        dead_prod.symbols
    );
    assert!(
        !is_dead("src/helpers/fixtures.rs", "root_test_fixture"),
        "Expected src/helpers/fixtures.rs to remain test-only and not be adopted by src/feature.rs; dead={:?}",
        dead_prod.symbols
    );
    assert!(
        !is_dead("src/api.rs", "make"),
        "Expected crate::api::nested::make() from worker.rs to resolve to src/api.rs; dead={:?}",
        dead_prod.symbols
    );
    assert!(
        is_dead("src/worker.rs", "make"),
        "Expected shadowing inline worker::api::nested::make to remain dead; dead={:?}",
        dead_prod.symbols
    );
    assert!(
        !is_dead("src/bin/tool/main.rs", "bin_api_run"),
        "Expected src/bin/tool/main.rs crate::api::bin_api_run() to stay live; dead={:?}",
        dead_prod.symbols
    );
    assert!(
        is_dead("src/api.rs", "bin_api_run"),
        "Expected library src/api.rs::bin_api_run to stay dead when only bin/tool calls crate::api::bin_api_run(); dead={:?}",
        dead_prod.symbols
    );
    assert!(
        !is_dead("src/api.rs", "api_init"),
        "Expected src/dir_worker/mod.rs crate::api::api_init() to resolve to src/api.rs; dead={:?}",
        dead_prod.symbols
    );
    assert!(
        is_dead("src/dir_worker/mod.rs", "api_init"),
        "Expected shadowing inline dir_worker::api::api_init to remain dead; dead={:?}",
        dead_prod.symbols
    );
    assert!(
        !is_dead("src/branch/selected/fixtures.rs", "branch_selected_fixture"),
        "Expected ordinary src/branch/selected.rs #[cfg(test)] fixture to be excluded from prod; dead={:?}",
        dead_prod.symbols
    );
    assert!(
        !is_dead("src/platform/support/fixtures.rs", "path_override_fixture"),
        "Expected #[path]-loaded module's inline #[cfg(test)] fixture to be excluded from prod; dead={:?}",
        dead_prod.symbols
    );
    assert!(
        !is_dead(
            "src/examples/client/fixtures.rs",
            "src_examples_client_fixture"
        ),
        "Expected ordinary src/examples/client.rs #[cfg(test)] fixture to be excluded from prod; dead={:?}",
        dead_prod.symbols
    );
    assert!(
        !is_dead("shared/sub/fixtures.rs", "shared_cli_fixture"),
        "Expected normalized ../shared/entry.rs binary root #[cfg(test)] fixture to be excluded from prod; dead={:?}",
        dead_prod.symbols
    );
    assert!(
        !is_dead("named_pkg/src/bin/fixtures.rs", "named_only_bin_fixture"),
        "Expected name-only [[bin]] with autobins=false fixture to be excluded from prod; dead={:?}",
        dead_prod.symbols
    );
    assert!(
        !is_dead("src/bin/custom_entry/api.rs", "custom_entry_run"),
        "Expected sibling module under custom-entry binary to resolve crate::api::custom_entry_run(); dead={:?}",
        dead_prod.symbols
    );
    assert!(
        !is_dead("src/adapters/custom.rs", "run_nested"),
        "Expected nested #[path] inside #[path]-loaded file to keep src/adapters/custom.rs::run_nested live; dead={:?}",
        dead_prod.symbols
    );
    assert!(
        is_dead("src/other/chosen.rs", "run_nested"),
        "Expected competing src/other/chosen.rs::run_nested to remain dead; dead={:?}",
        dead_prod.symbols
    );
    assert!(
        !is_dead("src/fixture_impl.rs", "inline_dot_path_fixture"),
        "Expected #[path = \".\"] inline module #[cfg(test)] fixture to be excluded from prod; dead={:?}",
        dead_prod.symbols
    );
    assert!(
        !is_dead(
            "src/nested_outer/inner_ov/fixtures.rs",
            "nested_inline_override_fixture"
        ),
        "Expected nested inline #[path] under ordinary inline mod to exclude outer/inner_ov/fixtures.rs; dead={:?}",
        dead_prod.symbols
    );
    assert!(
        !is_dead("src/cond_support/fixtures.rs", "cond_default_fixture"),
        "Expected conditional #[cfg_attr(..., path = ...)] inline mod to retain default fixture dir; dead={:?}",
        dead_prod.symbols
    );
    assert!(
        !is_dead("src/cond_alt/fixtures.rs", "cond_alt_fixture"),
        "Expected conditional #[cfg_attr(..., path = ...)] inline mod to also cover alt fixture dir; dead={:?}",
        dead_prod.symbols
    );
    assert!(
        !is_dead("src/bin/server/api.rs", "srv_api_run"),
        "Expected src/bin/server/worker.rs crate::api::srv_api_run() to resolve to src/bin/server/api.rs; dead={:?}",
        dead_prod.symbols
    );
    assert!(
        is_dead("src/bin/api.rs", "srv_api_run"),
        "Expected standalone src/bin/api.rs::srv_api_run to remain dead; dead={:?}",
        dead_prod.symbols
    );
    assert!(
        !is_dead("src/unix_layout/fixtures.rs", "unix_layout_fixture"),
        "Expected conditional #[cfg_attr(unix, path = ...)] before #[path = ...] to exclude unix_layout/fixtures.rs; dead={:?}",
        dead_prod.symbols
    );
    assert!(
        !is_dead("src/portable_layout/fixtures.rs", "portable_layout_fixture"),
        "Expected fallback #[path = ...] fixture to be excluded; dead={:?}",
        dead_prod.symbols
    );
    assert!(
        is_dead("src/exh_layout/fixtures.rs", "orphan_default_layout_fn"),
        "Expected orphan file in unreachable default dir of exhaustive cfg_attr to remain reportable; dead={:?}",
        dead_prod.symbols
    );
    assert!(
        !is_dead("src/exh_unix/fixtures.rs", "exh_unix_fixture"),
        "Expected exhaustive cfg_attr unix fixture to be excluded; dead={:?}",
        dead_prod.symbols
    );
    assert!(
        !is_dead("src/exh_portable/fixtures.rs", "exh_portable_fixture"),
        "Expected exhaustive cfg_attr portable fixture to be excluded; dead={:?}",
        dead_prod.symbols
    );
    assert!(
        is_dead("src/main.rs", "test_only_probe"),
        "Expected symbol called only by #[cfg_attr(test, path = ...)] backend to remain dead in --scope prod; dead={:?}",
        dead_prod.symbols
    );
    assert!(
        !is_dead("src/main.rs", "record_check"),
        "Expected aliased parent trait import (use super::CheckExt as Alias) to keep record_check live; dead={:?}",
        dead_prod.symbols
    );
    assert!(
        !is_dead("src/main.rs", "criterion_prod_helper"),
        "Expected helper called by #[doc = \"...criterion...\"] fn to stay live in prod; dead={:?}",
        dead_prod.symbols
    );
    assert!(
        !is_dead("src/windows.rs", "run_windows"),
        "Expected Windows inline mod re-export run_windows to stay live; dead={:?}",
        dead_prod.symbols
    );
    for f in ["src/plat_unix.rs", "src/plat_win.rs", "src/plat_mac.rs"] {
        assert!(
            !is_dead(f, "Plat::go"),
            "Expected platform variant {f} Plat::go to stay live; dead={:?}",
            dead_prod.symbols
        );
    }
    assert!(
        is_dead("src/main.rs", "legacy_cleanup"),
        "Expected out-of-scope legacy::Trim helper legacy_cleanup to remain dead; dead={:?}",
        dead_prod.symbols
    );
    assert!(
        !is_dead("src/pub_err.rs", "PublicError::report"),
        "Expected PublicError::report to stay live after map_err; dead={:?}",
        dead_prod.symbols
    );
}

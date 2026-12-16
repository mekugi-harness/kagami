use kagami::config::KagamiConfig;
use kagami::graph::blast::{BlastOptions, Direction, analyze_blast_radius};
use kagami::graph::dead::{DeadOptions, analyze_dead};
use kagami::graph::{CodeGraph, SourceBuildOptions};
use kagami::model::EdgeKind;
use kagami::walker::discover_files;
use std::collections::HashSet;
use tempfile::TempDir;

#[test]
fn test_nextjs_app_router_and_js_config_entrypoints() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();

    std::fs::create_dir_all(root.join("docs/app/api/items")).unwrap();
    std::fs::create_dir_all(root.join("docs/components")).unwrap();
    std::fs::create_dir_all(root.join("docs/lib")).unwrap();

    std::fs::write(
        root.join("docs/components/Hero.tsx"),
        r#"export function Hero() {
  return <section>Welcome</section>;
}
export function unusedComponent() {
  return <div />;
}
"#,
    )
    .unwrap();

    std::fs::write(
        root.join("docs/app/page.tsx"),
        r#"import { Hero } from "../components/Hero";

function pageHelper() {
  return "ok";
}

function deadPageHelper() {
  return "dead";
}

export const revalidate = 60;

export async function generateMetadata() {
  return { title: pageHelper() };
}

export default function Page() {
  return <Hero />;
}
"#,
    )
    .unwrap();

    std::fs::write(
        root.join("docs/app/layout.tsx"),
        r#"export const metadata = { title: "Docs" };
export const runtime = "edge";

export default function RootLayout({ children }: { children: any }) {
  return <html><body>{children}</body></html>;
}
"#,
    )
    .unwrap();

    std::fs::write(
        root.join("docs/app/api/items/route.ts"),
        r#"function loadItems() {
  return [];
}

export async function GET() {
  return loadItems();
}
"#,
    )
    .unwrap();

    std::fs::write(
        root.join("docs/mdx-components.tsx"),
        r#"function baseMdx() {
  return {};
}

export function getMDXComponents() {
  return baseMdx();
}
"#,
    )
    .unwrap();

    // Non-App-Router file named page.tsx must NOT treat default export as an entrypoint
    std::fs::write(
        root.join("docs/lib/page.tsx"),
        r#"export default function UnusedLibPage() {
  return <div />;
}
"#,
    )
    .unwrap();

    // Config files: next.config.mjs and postcss.config.mjs
    std::fs::write(
        root.join("docs/next.config.mjs"),
        r#"function withMDX(cfg) {
  return { ...cfg, mdx: true };
}

function buildConfig() {
  return { reactStrictMode: true };
}

function deadConfigHelper() {
  return false;
}

const config = buildConfig();
export default withMDX(config);
"#,
    )
    .unwrap();

    std::fs::write(
        root.join("docs/postcss.config.mjs"),
        r#"const postcssConfig = {
  plugins: { tailwindcss: {} },
};
export default postcssConfig;
"#,
    )
    .unwrap();

    let ignores = KagamiConfig::default().build_ignore_globset().unwrap();
    let files = discover_files(root, &ignores, None).unwrap();
    let graph = CodeGraph::build(root, &files, false).unwrap();
    let dead = analyze_dead(&graph, &DeadOptions::default());
    let dead_names: HashSet<(&str, &str)> = dead
        .symbols
        .iter()
        .map(|s| (s.file.as_str(), s.symbol.as_str()))
        .collect();

    // Live Next.js App Router symbols & callees
    for live in [
        ("docs/app/page.tsx", "Page"),
        ("docs/app/page.tsx", "generateMetadata"),
        ("docs/app/page.tsx", "revalidate"),
        ("docs/app/page.tsx", "pageHelper"),
        ("docs/components/Hero.tsx", "Hero"),
        ("docs/app/layout.tsx", "RootLayout"),
        ("docs/app/layout.tsx", "metadata"),
        ("docs/app/layout.tsx", "runtime"),
        ("docs/app/api/items/route.ts", "GET"),
        ("docs/app/api/items/route.ts", "loadItems"),
        ("docs/mdx-components.tsx", "getMDXComponents"),
        ("docs/mdx-components.tsx", "baseMdx"),
        ("docs/next.config.mjs", "withMDX"),
        ("docs/next.config.mjs", "buildConfig"),
        ("docs/next.config.mjs", "config"),
        ("docs/postcss.config.mjs", "postcssConfig"),
    ] {
        assert!(
            !dead_names.contains(&live),
            "expected {:?} to be live, dead set: {:?}",
            live,
            dead_names
        );
    }

    // Truly dead symbols must still be reported
    for expected_dead in [
        ("docs/app/page.tsx", "deadPageHelper"),
        ("docs/components/Hero.tsx", "unusedComponent"),
        ("docs/lib/page.tsx", "UnusedLibPage"),
        ("docs/next.config.mjs", "deadConfigHelper"),
    ] {
        assert!(
            dead_names.contains(&expected_dead),
            "expected {:?} to be dead, dead set: {:?}",
            expected_dead,
            dead_names
        );
    }
}

#[test]
fn test_nested_subproject_tsconfig_paths_jsonc_and_in_memory() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();

    // Subproject 1: docs/ with JSONC comments + trailing commas, "@/*": ["./*"]
    std::fs::create_dir_all(root.join("docs/app")).unwrap();
    std::fs::create_dir_all(root.join("docs/components")).unwrap();
    std::fs::write(
        root.join("docs/tsconfig.json"),
        r#"{
  // Docs subproject tsconfig with JSONC comments and trailing commas
  "compilerOptions": {
    /* block comment with // slashes */
    "paths": {
      "@/*": ["./*",],
    },
  },
}
"#,
    )
    .unwrap();
    std::fs::write(
        root.join("docs/components/Callout.tsx"),
        r#"export function Callout() {
  return <aside>Note</aside>;
}
export function unusedDocsExport() {
  return 1;
}
"#,
    )
    .unwrap();
    std::fs::write(
        root.join("docs/app/page.tsx"),
        r#"import { Callout } from "@/components/Callout";
export default function DocsPage() {
  return <Callout />;
}
"#,
    )
    .unwrap();

    // Subproject 2: tools/deltapath-data-viewer/frontend/ with "@/*": ["./src/*"] and baseUrl
    std::fs::create_dir_all(root.join("tools/deltapath-data-viewer/frontend/src/components"))
        .unwrap();
    std::fs::create_dir_all(root.join("tools/deltapath-data-viewer/frontend/src/lib")).unwrap();
    std::fs::write(
        root.join("tools/deltapath-data-viewer/frontend/tsconfig.json"),
        r#"{
  "compilerOptions": {
    "baseUrl": ".",
    "paths": {
      "@/*": ["./src/*"],
    },
  }
}
"#,
    )
    .unwrap();
    std::fs::write(
        root.join("tools/deltapath-data-viewer/frontend/src/lib/format.ts"),
        r#"export function formatDelta(n: number) {
  return String(n);
}
export function deadFormatHelper() {
  return "";
}
"#,
    )
    .unwrap();
    std::fs::write(
        root.join("tools/deltapath-data-viewer/frontend/src/components/Chart.tsx"),
        r#"import { formatDelta } from "@/lib/format";
export default function Chart() {
  return <span>{formatDelta(42)}</span>;
}
"#,
    )
    .unwrap();
    std::fs::write(
        root.join("tools/deltapath-data-viewer/frontend/src/main.tsx"),
        r#"import Chart from "@/components/Chart";
function mount(fn: any) {
  return fn();
}
mount(Chart);
"#,
    )
    .unwrap();

    // Verify on-disk CodeGraph::build
    let ignores = KagamiConfig::default().build_ignore_globset().unwrap();
    let files = discover_files(root, &ignores, None).unwrap();
    let graph = CodeGraph::build(root, &files, false).unwrap();
    let dead = analyze_dead(&graph, &DeadOptions::default());
    let dead_names: HashSet<(&str, &str)> = dead
        .symbols
        .iter()
        .map(|s| (s.file.as_str(), s.symbol.as_str()))
        .collect();

    assert!(
        !dead_names.contains(&("docs/components/Callout.tsx", "Callout")),
        "docs @/* alias should resolve Callout; dead: {:?}",
        dead_names
    );
    assert!(
        !dead_names.contains(&(
            "tools/deltapath-data-viewer/frontend/src/components/Chart.tsx",
            "Chart"
        )),
        "nested frontend @/* default import should resolve Chart; dead: {:?}",
        dead_names
    );
    assert!(
        !dead_names.contains(&(
            "tools/deltapath-data-viewer/frontend/src/lib/format.ts",
            "formatDelta"
        )),
        "nested frontend @/* named import should resolve formatDelta; dead: {:?}",
        dead_names
    );
    assert!(dead_names.contains(&("docs/components/Callout.tsx", "unusedDocsExport")));
    assert!(dead_names.contains(&(
        "tools/deltapath-data-viewer/frontend/src/lib/format.ts",
        "deadFormatHelper"
    )));

    // Verify in-memory CodeGraph::build_from_sources also resolves tsconfig.json
    let sources: Vec<(&str, &[u8])> = vec![
        (
            "docs/tsconfig.json",
            br#"{ /* comment */ "compilerOptions": { "paths": { "@/*": ["./*"], } } }"#,
        ),
        (
            "docs/components/Callout.tsx",
            b"export function Callout() { return 1; }
",
        ),
        (
            "docs/app/page.tsx",
            br#"import { Callout } from "@/components/Callout";
export default function Page() { return Callout(); }
"#,
        ),
    ];
    let mem_graph = CodeGraph::build_from_sources(&sources, &SourceBuildOptions::default()).unwrap();
    let mem_dead = analyze_dead(&mem_graph, &DeadOptions::default());
    assert!(
        !mem_dead.symbols.iter().any(|s| s.symbol == "Callout"),
        "in-memory build_from_sources should resolve tsconfig paths; dead: {:?}",
        mem_dead.symbols.iter().map(|s| &s.symbol).collect::<Vec<_>>()
    );

    // Verify inherited tsconfig paths resolve relative to the declaring parent config
    let inherited_sources: Vec<(&str, &[u8])> = vec![
        (
            "tsconfig.base.json",
            br#"{ "compilerOptions": { "paths": { "@shared/*": ["./shared/*"] } } }"#,
        ),
        (
            "apps/web/tsconfig.json",
            br#"{ "extends": "../../tsconfig.base.json", "compilerOptions": {} }"#,
        ),
        (
            "shared/util.ts",
            b"export function sharedHelper() { return 1; }\n",
        ),
        (
            "apps/web/app/page.tsx",
            br#"import { sharedHelper } from "@shared/util";
export default function WebPage() { return sharedHelper(); }
"#,
        ),
    ];
    let inherited_graph =
        CodeGraph::build_from_sources(&inherited_sources, &SourceBuildOptions::default()).unwrap();
    let inherited_dead = analyze_dead(&inherited_graph, &DeadOptions::default());
    assert!(
        !inherited_dead
            .symbols
            .iter()
            .any(|s| s.symbol == "sharedHelper"),
        "inherited tsconfig paths should resolve relative to declaring parent config; dead: {:?}",
        inherited_dead
            .symbols
            .iter()
            .map(|s| &s.symbol)
            .collect::<Vec<_>>()
    );

    // Verify editing an extended tsconfig base file invalidates the cached graph snapshot
    let cache_dir = TempDir::new().unwrap();
    let croot = cache_dir.path();
    std::fs::create_dir_all(croot.join("apps/web/app")).unwrap();
    std::fs::create_dir_all(croot.join("shared")).unwrap();
    std::fs::write(
        croot.join("tsconfig.base.json"),
        r#"{ "compilerOptions": { "paths": {} } }"#,
    )
    .unwrap();
    std::fs::write(
        croot.join("apps/web/tsconfig.json"),
        r#"{ "extends": "../../tsconfig.base.json", "compilerOptions": {} }"#,
    )
    .unwrap();
    std::fs::write(
        croot.join("shared/util.ts"),
        "export function cachedSharedHelper() { return 1; }\n",
    )
    .unwrap();
    std::fs::write(
        croot.join("apps/web/app/page.tsx"),
        r#"import { cachedSharedHelper } from "@shared/util";
export default function Page() { return cachedSharedHelper(); }
"#,
    )
    .unwrap();
    let cfiles = discover_files(croot, &ignores, None).unwrap();
    let g1 = CodeGraph::build(croot, &cfiles, true).unwrap();
    let d1 = analyze_dead(&g1, &DeadOptions::default());
    assert!(
        d1.symbols.iter().any(|s| s.symbol == "cachedSharedHelper"),
        "before alias is added to base tsconfig, cachedSharedHelper should be dead"
    );
    std::fs::write(
        croot.join("tsconfig.base.json"),
        r#"{ "compilerOptions": { "paths": { "@shared/*": ["./shared/*"] } } }"#,
    )
    .unwrap();
    let g2 = CodeGraph::build(croot, &cfiles, true).unwrap();
    let d2 = analyze_dead(&g2, &DeadOptions::default());
    assert!(
        !d2.symbols.iter().any(|s| s.symbol == "cachedSharedHelper"),
        "editing extended tsconfig.base.json must invalidate cached graph"
    );
}

#[test]
fn test_wails_go_ts_ipc_bindings_gitignored_and_generated() {
    // Case A: gitignored wailsjs/ (TS imports directly from ../wailsjs/go/<pkg>/<Type>)
    let dir = TempDir::new().unwrap();
    let root = dir.path();

    std::fs::create_dir_all(root.join("internal/backend")).unwrap();
    std::fs::create_dir_all(root.join("frontend/src")).unwrap();

    std::fs::write(
        root.join("main.go"),
        r#"package main

import (
	"wails/v2"
	"wails/v2/pkg/options"
	"viewer/internal/backend"
)

func main() {
	app := NewApp()
	svc := backend.NewService()
	_ = wails.Run(&options.App{
		Title: "Viewer",
		Bind: []any{
			app,
			svc,
		},
	})
}
"#,
    )
    .unwrap();

    std::fs::write(
        root.join("app.go"),
        r#"package main

type App struct{}

func NewApp() *App {
	return &App{}
}

func (a *App) Greet(name string) string {
	return a.formatGreeting(name)
}

func (a *App) formatGreeting(name string) string {
	return "Hello " + name
}

func (a *App) UnusedExported() string {
	return "unused"
}
"#,
    )
    .unwrap();

    std::fs::write(
        root.join("internal/backend/service.go"),
        r#"package backend

type Service struct{}

func NewService() *Service {
	return &Service{}
}

func (s *Service) LoadRows() []string {
	return nil
}
"#,
    )
    .unwrap();

    std::fs::write(
        root.join("frontend/src/main.tsx"),
        r#"import { Greet } from "../wailsjs/go/main/App";
import * as BackendSvc from "../wailsjs/go/backend/Service";

async function boot() {
  await Greet("world");
  await BackendSvc.LoadRows();
}

boot();
"#,
    )
    .unwrap();

    let ignores = KagamiConfig::default().build_ignore_globset().unwrap();
    let files = discover_files(root, &ignores, None).unwrap();
    let graph = CodeGraph::build(root, &files, false).unwrap();

    // Verify WireRpc cross-language edges exist from TS -> Go bound methods
    let wails_edges: Vec<_> = graph
        .edges
        .iter()
        .filter(|e| e.kind == EdgeKind::WireRpc && e.cross_lang)
        .collect();
    assert!(
        wails_edges.iter().any(|e| {
            graph.symbols[&e.to].qualified_name == "App.Greet"
                && e.via_bridge.as_deref() == Some("Wails:main.App.Greet")
        }),
        "expected Wails WireRpc edge to App.Greet, got: {:?}",
        wails_edges
    );
    assert!(
        wails_edges.iter().any(|e| {
            graph.symbols[&e.to].qualified_name == "Service.LoadRows"
                && e.via_bridge.as_deref() == Some("Wails:backend.Service.LoadRows")
        }),
        "expected Wails WireRpc edge to Service.LoadRows, got: {:?}",
        wails_edges
    );

    // Dead code check: Greet, formatGreeting, LoadRows are live; UnusedExported is dead
    let dead = analyze_dead(&graph, &DeadOptions::default());
    let dead_qnames: HashSet<&str> = dead
        .symbols
        .iter()
        .map(|s| s.symbol.as_str())
        .collect();
    assert!(!dead_qnames.contains("App.Greet"));
    assert!(!dead_qnames.contains("App.formatGreeting"));
    assert!(!dead_qnames.contains("Service.LoadRows"));
    assert!(
        dead_qnames.contains("App.UnusedExported"),
        "unreferenced exported method should remain dead; dead: {:?}",
        dead_qnames
    );

    // Blast radius on Go App.Greet should traverse backwards across Wails WireRpc to TS boot
    let blast = analyze_blast_radius(
        &graph,
        "app.go",
        "App.Greet",
        &BlastOptions {
            direction: Direction::Callers,
            depth: 2,
            cross_lang: true,
            include_env: false,
            include_tests: false,
            include_docs: false,
        },
    )
    .unwrap();
    assert!(
        blast.impacts.iter().any(|h| h.symbol == "boot"),
        "blast-radius callers of App.Greet should include TS boot; impacts: {:?}",
        blast.impacts.iter().map(|h| &h.symbol).collect::<Vec<_>>()
    );

    // Case B: committed generated wailsjs/go/main/App.js wrapper file
    std::fs::create_dir_all(root.join("frontend/wailsjs/go/main")).unwrap();
    std::fs::write(
        root.join("frontend/wailsjs/go/main/App.js"),
        r#"export function Greet(arg1) {
  return window['go']['main']['App']['Greet'](arg1);
}
"#,
    )
    .unwrap();

    let files_b = discover_files(root, &ignores, None).unwrap();
    let graph_b = CodeGraph::build(root, &files_b, false).unwrap();
    let dead_b = analyze_dead(&graph_b, &DeadOptions::default());
    let dead_qnames_b: HashSet<&str> = dead_b
        .symbols
        .iter()
        .map(|s| s.symbol.as_str())
        .collect();
    assert!(
        !dead_qnames_b.contains("App.Greet"),
        "App.Greet should remain live via committed wailsjs/go/main/App.js wrapper"
    );
}


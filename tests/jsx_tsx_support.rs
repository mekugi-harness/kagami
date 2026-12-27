use globset::GlobSet;
use kagami::graph::CodeGraph;
use kagami::graph::blast::{BlastOptions, Direction, analyze_blast_radius};
use kagami::graph::dead::{DeadKinds, DeadOptions, DeadScope, analyze_dead};
use kagami::ir::similar::{SimilarOptions, find_similar};
use kagami::model::{Confidence, SymbolKind};
use kagami::walker::discover_files;
use std::collections::HashSet;
use std::fs;
use std::path::Path;
use tempfile::TempDir;

fn build_graph(root: &Path) -> CodeGraph {
    let files = discover_files(root, &GlobSet::empty(), None).unwrap();
    CodeGraph::build(root, &files, false).unwrap()
}

fn run_dead(root: &Path, kinds: DeadKinds) -> Vec<(String, String, SymbolKind)> {
    let graph = build_graph(root);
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
fn test_jsx_tsx_components_intrinsics_namespaces_generics_and_shadowing() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("src/ui")).unwrap();
    fs::create_dir_all(root.join("src/cards")).unwrap();

    // Directory barrel with index.jsx (cross-language .tsx -> .jsx import)
    fs::write(
        root.join("src/cards/index.jsx"),
        r#"export function Card({ title, children }) {
  return <section className="card"><h2>{title}</h2>{children}</section>;
}
export function UnusedCard() {
  return <div />;
}
"#,
    )
    .unwrap();

    // Namespace-imported UI components + dead sibling
    fs::write(
        root.join("src/ui/index.tsx"),
        r#"export function Button({ onClick, disabled }: { onClick: () => void; disabled?: boolean }) {
  return <button onClick={onClick} disabled={disabled}>Go</button>;
}
export function UnusedButton() {
  return <button>Dead</button>;
}
"#,
    )
    .unwrap();

    // Generic TSX component + type
    fs::write(
        root.join("src/List.tsx"),
        r#"export interface UserItem {
  id: string;
  name: string;
}
export interface UnusedItem {
  id: string;
}
export function DataList<T>({ items, renderRow }: { items: T[]; renderRow: (item: T) => unknown }) {
  return <ul>{items.map((item) => <li>{renderRow(item)}</li>)}</ul>;
}
"#,
    )
    .unwrap();

    // Main app exercising JSX/TSX features and negative cases
    fs::write(
        root.join("src/App.tsx"),
        r#"import * as UI from './ui';
import { Card } from './cards';
import { DataList, type UserItem } from './List.jsx';

function handleSave() {
  return true;
}
function renderUser(u: UserItem) {
  return <span>{u.name}</span>;
}
function Badge() {
  return <em>New</em>;
}

// Local symbols whose names collide with HTML intrinsic tags, XML namespaces, and JSX attributes:
// they must NOT be kept alive by <main>, <form>, <svg:path />, xml:lang, or disabled.
function main() {
  return 1;
}
function form() {
  return 2;
}
function svg() {
  return 3;
}
function path() {
  return 4;
}
function xml() {
  return 5;
}
function lang() {
  return 6;
}
const disabled = false;

// Shadowed component name inside map callback must NOT keep outer ShadowedCard alive
function ShadowedCard() {
  return <div />;
}

const extraProps = { disabled: true };
const unusedBadge = <UI.UnusedButton />;

export default function App() {
  const items: UserItem[] = [];
  const dynamicCards = [Badge];
  return (
    <>
      <main xml:lang="en">
        <form>
          <svg:path />
          <Card title="Users">
            <Badge />
            <UI.Button onClick={handleSave} disabled {...extraProps} />
            <DataList<UserItem> items={items} renderRow={renderUser} />
            {dynamicCards.map((ShadowedCard) => (
              <ShadowedCard />
            ))}
          </Card>
        </form>
      </main>
    </>
  );
}
"#,
    )
    .unwrap();

    fs::write(
        root.join("src/main.tsx"),
        r#"import App from './App';
mount(<App />);
"#,
    )
    .unwrap();

    let dead = run_dead(root, DeadKinds::All);
    let is_dead = |file: &str, sym: &str| dead.iter().any(|(f, s, _)| f == file && s == sym);

    // Live symbols reachable through JSX/TSX
    assert!(
        !is_dead("src/App.tsx", "App"),
        "App rendered in main.tsx must be alive"
    );
    assert!(
        !is_dead("src/App.tsx", "Badge"),
        "Badge rendered in App must be alive"
    );
    assert!(
        !is_dead("src/App.tsx", "handleSave"),
        "onClick={{handleSave}} must keep handleSave alive"
    );
    assert!(
        !is_dead("src/App.tsx", "renderUser"),
        "renderRow={{renderUser}} must keep renderUser alive"
    );
    assert!(
        !is_dead("src/App.tsx", "extraProps"),
        "{{...extraProps}} spread must keep extraProps alive"
    );
    assert!(
        !is_dead("src/cards/index.jsx", "Card"),
        "Card from index.jsx barrel must be alive"
    );
    assert!(
        !is_dead("src/ui/index.tsx", "Button"),
        "UI.Button namespace JSX must keep Button alive"
    );
    assert!(
        !is_dead("src/List.tsx", "DataList"),
        "DataList imported via .jsx specifier must be alive"
    );
    assert!(
        !is_dead("src/List.tsx", "UserItem"),
        "DataList<UserItem> type argument must keep UserItem alive"
    );

    // Dead symbols that must NOT be falsely kept alive by intrinsics/namespaces/attrs/shadowing
    assert!(
        is_dead("src/App.tsx", "main"),
        "<main> intrinsic tag must not keep main() alive"
    );
    assert!(
        is_dead("src/App.tsx", "form"),
        "<form> intrinsic tag must not keep form() alive"
    );
    assert!(
        is_dead("src/App.tsx", "svg"),
        "<svg:path /> namespace must not keep svg() alive"
    );
    assert!(
        is_dead("src/App.tsx", "path"),
        "<svg:path /> namespace must not keep path() alive"
    );
    assert!(
        is_dead("src/App.tsx", "xml"),
        "xml:lang attribute must not keep xml() alive"
    );
    assert!(
        is_dead("src/App.tsx", "lang"),
        "xml:lang attribute must not keep lang() alive"
    );
    assert!(
        is_dead("src/App.tsx", "disabled"),
        "boolean JSX prop disabled must not keep const disabled alive"
    );
    assert!(
        is_dead("src/App.tsx", "ShadowedCard"),
        "shadowed callback param <ShadowedCard /> must not keep outer ShadowedCard alive"
    );
    assert!(
        is_dead("src/App.tsx", "unusedBadge"),
        "unused JSX element const must be dead"
    );
    assert!(
        is_dead("src/cards/index.jsx", "UnusedCard"),
        "UnusedCard must be dead"
    );
    assert!(
        is_dead("src/ui/index.tsx", "UnusedButton"),
        "UnusedButton only referenced by unusedBadge must be dead"
    );
    assert!(
        is_dead("src/List.tsx", "UnusedItem"),
        "UnusedItem interface must be dead"
    );

    // Blast-radius from UI.Button should trace back through App to main.tsx <module>
    let graph = build_graph(root);
    let blast = analyze_blast_radius(
        &graph,
        "src/ui/index.tsx",
        "Button",
        &BlastOptions {
            depth: 3,
            direction: Direction::Callers,
            cross_lang: true,
            include_env: false,
            include_tests: false,
            include_docs: false,
        },
    )
    .unwrap();
    assert!(
        blast
            .impacts
            .iter()
            .any(|c| c.file == "src/App.tsx" && c.symbol == "App"),
        "blast-radius callers of UI.Button should include App: {:?}",
        blast.impacts
    );
}

#[test]
fn test_react_hocs_context_and_lazy_dynamic_imports() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("src")).unwrap();

    fs::write(
        root.join("src/LiveLazy.tsx"),
        r#"export default function LiveLazy() {
  return <div>Loaded</div>;
}
"#,
    )
    .unwrap();

    fs::write(
        root.join("src/DeadLazy.tsx"),
        r#"export default function DeadLazy() {
  return <div>Never Loaded</div>;
}
"#,
    )
    .unwrap();

    fs::write(
        root.join("src/components.tsx"),
        r#"import React, { createContext, forwardRef, lazy, memo } from 'react';

export interface InputProps {
  label: string;
}
export interface DeadProps {
  label: string;
}

function areEqual() {
  return true;
}
function liveHelper() {
  return "ok";
}
function deadHelper() {
  return "nope";
}

export const ThemeCtx = createContext("light");
export const DeadCtx = createContext("dark");

export const LiveMemo = React.memo((props: { text: string }) => {
  return <span>{liveHelper()}{props.text}</span>;
}, areEqual);

export const DeadMemo = memo(() => {
  return <span>{deadHelper()}</span>;
});

export const LiveInput = memo(
  forwardRef<HTMLInputElement, InputProps>((props, ref) => (
    <input ref={ref} placeholder={props.label} />
  ))
);

export const DeadInput = React.forwardRef<HTMLInputElement, DeadProps>((props, ref) => (
  <input ref={ref} placeholder={props.label} />
));

export const LiveLazyComp = React.lazy(() => import(/* webpackChunkName: "live" */ './LiveLazy'));
export const DeadLazyComp = lazy(() => import('./DeadLazy'));
"#,
    )
    .unwrap();

    fs::write(
        root.join("src/main.tsx"),
        r#"import { ThemeCtx, LiveMemo, LiveInput, LiveLazyComp } from './components';
render(
  <ThemeCtx.Provider value="dark">
    <LiveMemo text="hi" />
    <LiveInput label="Name" />
    <LiveLazyComp />
  </ThemeCtx.Provider>
);
"#,
    )
    .unwrap();

    let dead = run_dead(root, DeadKinds::All);
    let is_dead = |file: &str, sym: &str| dead.iter().any(|(f, s, _)| f == file && s == sym);

    // Alive via React HOC / Context / lazy
    assert!(
        !is_dead("src/components.tsx", "ThemeCtx"),
        "<ThemeCtx.Provider> must keep ThemeCtx alive"
    );
    assert!(!is_dead("src/components.tsx", "LiveMemo"));
    assert!(!is_dead("src/components.tsx", "liveHelper"));
    assert!(
        !is_dead("src/components.tsx", "areEqual"),
        "memo comparator must be alive"
    );
    assert!(!is_dead("src/components.tsx", "LiveInput"));
    assert!(
        !is_dead("src/components.tsx", "InputProps"),
        "forwardRef generic type arg must keep InputProps alive"
    );
    assert!(!is_dead("src/components.tsx", "LiveLazyComp"));
    assert!(
        !is_dead("src/LiveLazy.tsx", "LiveLazy"),
        "React.lazy dynamic import must keep LiveLazy alive"
    );

    // Dead React HOCs / Context / lazy must NOT be treated as module-init entrypoints
    assert!(
        is_dead("src/components.tsx", "DeadCtx"),
        "unused createContext must be dead"
    );
    assert!(
        is_dead("src/components.tsx", "DeadMemo"),
        "unused memo component must be dead"
    );
    assert!(
        is_dead("src/components.tsx", "deadHelper"),
        "helper inside unused memo must be dead"
    );
    assert!(
        is_dead("src/components.tsx", "DeadInput"),
        "unused forwardRef component must be dead"
    );
    assert!(
        is_dead("src/components.tsx", "DeadProps"),
        "type only used by unused forwardRef must be dead"
    );
    assert!(
        is_dead("src/components.tsx", "DeadLazyComp"),
        "unused lazy component must be dead"
    );
    assert!(
        is_dead("src/DeadLazy.tsx", "DeadLazy"),
        "default export only referenced by unused lazy must be dead"
    );
}

#[test]
fn test_jsx_tsx_ir_similarity_and_memo_components() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("src")).unwrap();

    fs::write(
        root.join("src/Cards.tsx"),
        r#"import React from 'react';

export function UserCard({ title, subtitle, onAction }: { title: string; subtitle: string; onAction: () => void }) {
  return (
    <section className="card">
      <header>
        <h2>{title}</h2>
        <p>{subtitle}</p>
      </header>
      <footer>
        <button onClick={onAction} disabled={false}>Submit</button>
      </footer>
    </section>
  );
}

export const ProjectCard = React.memo(({ heading, summary, onConfirm }: { heading: string; summary: string; onConfirm: () => void }) => {
  return (
    <section className="card">
      <header>
        <h2>{heading}</h2>
        <p>{summary}</p>
      </header>
      <footer>
        <button onClick={onConfirm} disabled={false}>Submit</button>
      </footer>
    </section>
  );
});

export function CompletelyDifferent({ items }: { items: string[] }) {
  return (
    <table>
      <tbody>
        {items.map((x) => (
          <tr key={x}><td>{x}</td></tr>
        ))}
      </tbody>
    </table>
  );
}
"#,
    )
    .unwrap();

    let graph = build_graph(root);
    let ir_funcs: Vec<_> = graph
        .extracts
        .iter()
        .flat_map(|e| e.ir_funcs.clone())
        .collect();
    let pairs = find_similar(
        &ir_funcs,
        &SimilarOptions {
            min_similarity: 0.90,
            min_nodes: 8,
            cross_lang: false,
            strict_literals: false,
            limit: 50,
            langs: None,
            path_filter: None,
            focus_paths: None,
            include_docs: false,
            include_tests: true,
        },
    );
    assert!(
        pairs.iter().any(|p| {
            (p.symbol_a == "UserCard" && p.symbol_b == "ProjectCard")
                || (p.symbol_a == "ProjectCard" && p.symbol_b == "UserCard")
        }),
        "UserCard and React.memo ProjectCard with renamed destructured props should match: {:?}",
        pairs
    );
    assert!(
        !pairs
            .iter()
            .any(|p| p.symbol_a == "CompletelyDifferent" || p.symbol_b == "CompletelyDifferent"),
        "CompletelyDifferent JSX tree must not match UserCard/ProjectCard: {:?}",
        pairs
    );
}

#[test]
fn test_markdown_tsx_code_fence_parses_jsx_and_links_components() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join("docs")).unwrap();

    fs::write(
        root.join("src/Widget.tsx"),
        r#"export interface WidgetProps {
  label: string;
}
export function MyWidget<T>(props: WidgetProps & { data?: T }) {
  return <div>{props.label}</div>;
}
"#,
    )
    .unwrap();

    fs::write(
        root.join("docs/guide.md"),
        r#"# Widget Guide

```tsx
import { MyWidget, type WidgetProps } from '../src/Widget';

export function Example(props: WidgetProps) {
  return <MyWidget<string> label={props.label} />;
}
```
"#,
    )
    .unwrap();

    let graph = build_graph(root);
    let blast = analyze_blast_radius(
        &graph,
        "src/Widget.tsx",
        "MyWidget",
        &BlastOptions {
            depth: 2,
            direction: Direction::Callers,
            cross_lang: true,
            include_env: false,
            include_tests: false,
            include_docs: true,
        },
    )
    .unwrap();
    assert!(
        blast.impacts.iter().any(|c| c.file == "docs/guide.md"),
        "tsx code fence in docs/guide.md must link to MyWidget: {:?}",
        blast.impacts
    );
}

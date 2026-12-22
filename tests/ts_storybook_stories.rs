use kagami::config::KagamiConfig;
use kagami::graph::dead::{DeadOptions, analyze_dead};
use kagami::graph::CodeGraph;
use kagami::walker::discover_files;
use std::collections::HashSet;
use tempfile::TempDir;

#[test]
fn test_storybook_csf_exports_are_entrypoints() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();

    std::fs::create_dir_all(root.join("app/stories")).unwrap();
    std::fs::create_dir_all(root.join("app/components")).unwrap();

    std::fs::write(
        root.join("app/components/Sidebar.ts"),
        r#"export function renderSidebar() {
  return "sidebar";
}

export function unusedSidebarHelper() {
  return "dead";
}
"#,
    )
    .unwrap();

    std::fs::write(
        root.join("app/stories/Sidebar.stories.ts"),
        r#"import { renderSidebar } from "../components/Sidebar";

function usedByStory() {
  return renderSidebar();
}

function unusedLocalStoryHelper() {
  return "dead";
}

const meta = {
  title: "App/Sidebar",
};
export default meta;

export const PinnedAndUnread = {
  render: () => usedByStory(),
};

export function Connecting() {
  return renderSidebar();
}

const SideThread = {
  args: { open: true },
};
export { SideThread };
"#,
    )
    .unwrap();

    std::fs::write(
        root.join("app/stories/Button.stories.svelte"),
        r#"<script lang="ts">
  const label = "Click";
</script>
<button>{label}</button>
"#,
    )
    .unwrap();

    let ignores = KagamiConfig::default().build_ignore_globset().unwrap();
    let files = discover_files(root, &ignores, None).unwrap();
    let graph = CodeGraph::build(root, &files, false).unwrap();
    let report = analyze_dead(&graph, &DeadOptions::default());

    let dead_names: HashSet<String> = report
        .symbols
        .iter()
        .map(|s| format!("{}:{}", s.file, s.symbol))
        .collect();

    for expected_live in [
        "app/stories/Sidebar.stories.ts:<default>",
        "app/stories/Sidebar.stories.ts:PinnedAndUnread",
        "app/stories/Sidebar.stories.ts:Connecting",
        "app/stories/Sidebar.stories.ts:SideThread",
        "app/stories/Sidebar.stories.ts:usedByStory",
        "app/components/Sidebar.ts:renderSidebar",
        "app/stories/Button.stories.svelte:Button.stories",
    ] {
        assert!(
            !dead_names.contains(expected_live),
            "expected Storybook symbol {expected_live} to be live, got dead: {dead_names:?}"
        );
    }

    assert!(
        dead_names.contains("app/stories/Sidebar.stories.ts:unusedLocalStoryHelper"),
        "expected unexported unused helper in story file to be dead, got: {dead_names:?}"
    );
    assert!(
        dead_names.contains("app/components/Sidebar.ts:unusedSidebarHelper"),
        "expected unused component helper to be dead, got: {dead_names:?}"
    );
}

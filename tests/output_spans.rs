#![cfg(feature = "cli")]

use std::fs;
use std::path::Path;
use std::process::Command;
use tempfile::TempDir;

fn write_file(root: &Path, rel: &str, content: &str) {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

#[test]
fn test_cli_md_outputs_line_ranges_for_multiline_symbols_only() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();

    write_file(
        root,
        "Cargo.toml",
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );

    // Line-numbered Rust fixture with both single-line and multiline symbols:
    //  1: const SINGLE_CONST: i32 = 42;
    //  2:
    //  3: fn single_line_helper(x: i32) -> i32 { x + SINGLE_CONST }
    //  4:
    //  5: fn multi_line_caller(n: i32) -> i32 {
    //  6:     let a = single_line_helper(n);
    //  7:     a * 2
    //  8: }
    //  9:
    // 10: fn dead_single(x: i32) -> i32 { x + 1 }
    // 11:
    // 12: fn dead_multi(x: i32) -> i32 {
    // 13:     let y = x + 1;
    // 14:     let z = y * 2;
    // 15:     z
    // 16: }
    // 17:
    // 18: fn dup_alpha(items: &[i32]) -> i32 {
    // ...
    write_file(
        root,
        "src/main.rs",
        "\
const SINGLE_CONST: i32 = 42;

fn single_line_helper(x: i32) -> i32 { x + SINGLE_CONST }

fn multi_line_caller(n: i32) -> i32 {
    let a = single_line_helper(n);
    a * 2
}

fn dead_single(x: i32) -> i32 { x + 1 }

fn dead_multi(x: i32) -> i32 {
    let y = x + 1;
    let z = y * 2;
    z
}

fn dup_alpha(items: &[i32]) -> i32 {
    let mut sum = 0;
    for &item in items {
        if item > 0 {
            sum += item * 2;
        } else {
            sum -= item;
        }
    }
    sum
}

fn dup_beta(values: &[i32]) -> i32 {
    let mut total = 0;
    for &val in values {
        if val > 0 {
            total += val * 2;
        } else {
            total -= val;
        }
    }
    total
}

fn main() {
    let _ = multi_line_caller(1);
    let _ = dup_alpha(&[1, 2, 3]);
    let _ = dup_beta(&[1, 2, 3]);
}
",
    );

    // Justfile fixture verifying trailing blank lines do not inflate recipe end_line:
    // 1: all: build
    // 2:
    // 3: build:
    // 4:     echo building
    // 5:
    // 6: _unused_recipe:
    // 7:     echo unused
    // 8:
    write_file(
        root,
        "justfile",
        "\
all: build

build:
    echo building

_unused_recipe:
    echo unused

",
    );

    let bin = env!("CARGO_BIN_EXE_kagami");

    // 1. blast-radius on single-line target should show `src/main.rs:3` (not 3-3),
    //    and impacts should show ranges for multiline symbols and single lines for one-liners.
    let blast_out = Command::new(bin)
        .args([
            "--root",
            root.to_str().unwrap(),
            "--no-cache",
            "blast-radius",
            "src/main.rs",
            "single_line_helper",
        ])
        .output()
        .unwrap();
    assert!(
        blast_out.status.success(),
        "blast-radius failed: {}",
        String::from_utf8_lossy(&blast_out.stderr)
    );
    let blast_md = String::from_utf8(blast_out.stdout).unwrap();
    assert!(
        blast_md.contains("## Blast Radius: `single_line_helper` (rust — `src/main.rs:3`)"),
        "expected single-line target location without redundant range:\n{}",
        blast_md
    );
    assert!(
        blast_md.contains("| 1 | caller | rust | `multi_line_caller` | `src/main.rs:5-8` |"),
        "expected multiline caller line range:\n{}",
        blast_md
    );
    assert!(
        blast_md.contains("| 2 | caller | rust | `main` | `src/main.rs:42-46` |"),
        "expected transitive multiline caller line range:\n{}",
        blast_md
    );
    assert!(
        blast_md.contains("| 1 | callee | rust | `SINGLE_CONST` | `src/main.rs:1` |"),
        "expected single-line callee without redundant range:\n{}",
        blast_md
    );

    // 2. blast-radius on single-line justfile recipe followed by blank line should be `justfile:1`,
    //    and multiline callee recipe followed by blank line should be `justfile:3-4` (not 3-5).
    let just_out = Command::new(bin)
        .args([
            "--root",
            root.to_str().unwrap(),
            "--no-cache",
            "blast-radius",
            "justfile",
            "all",
        ])
        .output()
        .unwrap();
    assert!(
        just_out.status.success(),
        "justfile blast-radius failed: {}",
        String::from_utf8_lossy(&just_out.stderr)
    );
    let just_md = String::from_utf8(just_out.stdout).unwrap();
    assert!(
        just_md.contains("## Blast Radius: `all` (just — `justfile:1`)"),
        "expected single-line justfile recipe without trailing blank line:\n{}",
        just_md
    );
    assert!(
        just_md.contains("| 1 | callee | just | `build` | `justfile:3-4` |"),
        "expected multiline justfile recipe without trailing blank line:\n{}",
        just_md
    );

    // 3. dead should render ranges for multiline symbols and single line for one-line symbols.
    let dead_out = Command::new(bin)
        .args(["--root", root.to_str().unwrap(), "--no-cache", "dead"])
        .output()
        .unwrap();
    assert!(
        dead_out.status.success(),
        "dead failed: {}",
        String::from_utf8_lossy(&dead_out.stderr)
    );
    let dead_md = String::from_utf8(dead_out.stdout).unwrap();
    assert!(
        dead_md.contains("| rust | `dead_single` | Function | `src/main.rs:10` |"),
        "expected single-line dead symbol location:\n{}",
        dead_md
    );
    assert!(
        dead_md.contains("| rust | `dead_multi` | Function | `src/main.rs:12-16` |"),
        "expected multiline dead symbol line range:\n{}",
        dead_md
    );
    assert!(
        dead_md.contains("| just | `_unused_recipe` | Recipe | `justfile:6-7` |"),
        "expected multiline dead justfile recipe line range:\n{}",
        dead_md
    );

    // 4. similar should render line ranges for both Symbol A and Symbol B.
    let sim_out = Command::new(bin)
        .args([
            "--root",
            root.to_str().unwrap(),
            "--no-cache",
            "similar",
            "--min-nodes",
            "5",
        ])
        .output()
        .unwrap();
    assert!(
        sim_out.status.success(),
        "similar failed: {}",
        String::from_utf8_lossy(&sim_out.stderr)
    );
    let sim_md = String::from_utf8(sim_out.stdout).unwrap();
    assert!(
        sim_md.contains("`dup_alpha` (`src/main.rs:18-28`) | `dup_beta` (`src/main.rs:30-40`)"),
        "expected multiline ranges in similar output:\n{}",
        sim_md
    );

    // 5. One-line JSON schema with trailing blank lines should render as single-line (:1),
    //    while multiline JSON schema renders as a range (:1-4).
    write_file(
        root,
        "schemas/order.schema.json",
        "{\"title\":\"Order\",\"type\":\"object\"}\n\n",
    );
    write_file(
        root,
        "schemas/user.schema.json",
        "{\n  \"title\": \"User\",\n  \"type\": \"object\"\n}\n\n",
    );
    let order_out = Command::new(bin)
        .args([
            "--root",
            root.to_str().unwrap(),
            "--no-cache",
            "blast-radius",
            "schemas/order.schema.json",
            "Order",
        ])
        .output()
        .unwrap();
    assert!(
        order_out.status.success(),
        "order schema blast-radius failed: {}",
        String::from_utf8_lossy(&order_out.stderr)
    );
    let order_md = String::from_utf8(order_out.stdout).unwrap();
    assert!(
        order_md.contains("## Blast Radius: `Order` (json-schema — `schemas/order.schema.json:1`)"),
        "expected one-line JSON schema with trailing blank lines to stay single-line:\n{}",
        order_md
    );

    let user_out = Command::new(bin)
        .args([
            "--root",
            root.to_str().unwrap(),
            "--no-cache",
            "blast-radius",
            "schemas/user.schema.json",
            "User",
        ])
        .output()
        .unwrap();
    assert!(
        user_out.status.success(),
        "user schema blast-radius failed: {}",
        String::from_utf8_lossy(&user_out.stderr)
    );
    let user_md = String::from_utf8(user_out.stdout).unwrap();
    assert!(
        user_md.contains("## Blast Radius: `User` (json-schema — `schemas/user.schema.json:1-4`)"),
        "expected multiline JSON schema range without trailing blank line:\n{}",
        user_md
    );

    // 6. Multiline Justfile export variables (valid '+' continuation, triple-quoted, and
    //    format-string interpolation with quoted delimiters) should report exact ranges
    //    without swallowing subsequent recipes.
    write_file(
        root,
        "deploy.just",
        "\
export SINGLE := \"one\"

export FLAGS := \\
    \"--release \" + \\
    \"--locked\"

export BANNER := '''
line one
key: not_a_recipe
'''

export LABEL := f\"{{ replace(\"build(test)\", \"(\", \"-\") }}\"

ship:
    echo shipping
",
    );
    for (sym, expected) in [
        ("SINGLE", "deploy.just:1"),
        ("FLAGS", "deploy.just:3-5"),
        ("BANNER", "deploy.just:7-10"),
        ("LABEL", "deploy.just:12"),
        ("ship", "deploy.just:14-15"),
    ] {
        let out = Command::new(bin)
            .args([
                "--root",
                root.to_str().unwrap(),
                "--no-cache",
                "blast-radius",
                "deploy.just",
                sym,
            ])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "deploy.just blast-radius for {} failed: {}",
            sym,
            String::from_utf8_lossy(&out.stderr)
        );
        let md = String::from_utf8(out.stdout).unwrap();
        assert!(
            md.contains(&format!(
                "## Blast Radius: `{}` (just — `{}`)",
                sym, expected
            )),
            "expected `{}` for `{}`:\n{}",
            expected,
            sym,
            md
        );
    }
}

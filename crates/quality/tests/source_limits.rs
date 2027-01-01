//! Workspace policy. Scan the working tree, including tests and new modules
//! that are not yet tracked by Git or referenced by a mod declaration.
use anyhow::{Context, Result, ensure};
use std::{fs, path::Path};
use walkdir::WalkDir;

const MAX_LINES: usize = 300;

fn check(root: &Path) -> Result<usize> {
    let mut checked = 0;
    let mut violations = Vec::new();
    let files = WalkDir::new(root)
        .sort_by_file_name()
        .into_iter()
        .filter_entry(|entry| {
            // Prune repository metadata and local build/runtime data only at the root.
            if entry.depth() != 1 || !entry.file_type().is_dir() {
                return true;
            }
            let name = entry.file_name().to_string_lossy();
            !matches!(
                name.as_ref(),
                ".git" | "target" | "dist" | "out" | "tmp" | "data" | ".orch"
            ) && !name.starts_with(".orch-")
        });
    for entry in files {
        let entry = entry?;
        let path = entry.path();
        if path.extension().is_none_or(|ext| ext != "rs") || entry.file_type().is_dir() {
            continue;
        }
        let relative = path.strip_prefix(root)?.display();
        ensure!(
            entry.file_type().is_file(),
            "expected a regular Rust source file at {relative}"
        );
        let source = fs::read_to_string(path).with_context(|| format!("reading {relative}"))?;
        let count = source.lines().count();
        checked += 1;
        if count > MAX_LINES {
            violations.push(format!("{relative} has {count} lines (limit {MAX_LINES})"));
        }
    }
    ensure!(
        violations.is_empty(),
        "Split these files into focused modules before merging:\n{}",
        violations.join("\n")
    );
    Ok(checked)
}

#[test]
fn rust_sources_fit_the_limit() -> Result<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()?;
    let checked = check(&root)?;
    ensure!(checked > 0, "no Rust sources found in {}", root.display());
    println!("Checked {checked} Rust files against the {MAX_LINES}-line limit");
    Ok(())
}

#[test]
fn counts_blank_lines_comments_and_unterminated_last_lines() -> Result<()> {
    let root = tempfile::tempdir()?;
    let dir = root.path().join("tests");
    fs::create_dir(&dir)?;
    let path = dir.join("example.rs");
    for eol in ["\n", "\r\n"] {
        let full = format!("// a comment{eol}{eol}").repeat(150);
        fs::write(&path, &full)?;
        assert_eq!(check(root.path())?, 1);
        fs::write(&path, format!("{full}fn main() {{}}"))?;
        let error = check(root.path()).unwrap_err().to_string();
        assert!(error.contains("example.rs has 301 lines (limit 300)"));
    }
    Ok(())
}

#[test]
fn reports_all_violations_and_ignores_build_outputs() -> Result<()> {
    let root = tempfile::tempdir()?;
    let dir = root.path();
    fs::create_dir(dir.join("target"))?;
    for name in ["target/generated.rs", "notes.md", "build.rs", "new.rs"] {
        fs::write(dir.join(name), "\n".repeat(301))?;
    }
    let message = check(dir).unwrap_err().to_string();
    assert!(message.contains("build.rs") && message.contains("new.rs"));
    assert!(!message.contains("generated.rs") && !message.contains("notes.md"));
    Ok(())
}

//! Probe using the same filesystem grants, command resolution and MXC isolation as real jobs.
use super::{available, execute};
use std::{
    collections::BTreeSet,
    path::Path,
    sync::{Arc, Mutex, atomic::AtomicBool},
    time::Duration,
};

/// Return only capabilities verified inside the worker sandbox plus explicit
/// administrator routing labels. A sandbox failure makes the entire node ineligible.
pub fn preflight(root: &Path, requested: &[String]) -> Result<Vec<String>, String> {
    available()?;
    let scratch = tempfile::Builder::new()
        .prefix("probe-")
        .tempdir_in(root)
        .map_err(|e| format!("create preflight directory: {e}"))?;
    std::fs::write(scratch.path().join("input.txt"), b"orch-ready\n")
        .map_err(|e| format!("prepare preflight input: {e}"))?;
    let reader = if cfg!(windows) {
        "sort.exe"
    } else {
        "/bin/cat"
    };
    if first_line(scratch.path(), reader, "input.txt")? != "orch-ready" {
        return Err("MXC workspace read probe failed".into());
    }

    let labels = discover(requested, |exe, arg| {
        match first_line(scratch.path(), exe, arg) {
            Ok(value) => Some(value),
            Err(error) => {
                if !requested.is_empty() {
                    eprintln!("Worker did not advertise {exe}: {error}");
                }
                None
            }
        }
    });
    scratch
        .close()
        .map_err(|e| format!("clean preflight workspace: {e}"))?;
    Ok(labels)
}

fn first_line(root: &Path, exe: &str, arg: &str) -> Result<String, String> {
    let first = Arc::new(Mutex::new(None));
    let sink = first.clone();
    let detail = Arc::new(Mutex::new(String::new()));
    let stderr = detail.clone();
    let exit = execute(
        root,
        &[exe.to_owned(), arg.to_owned()],
        Duration::from_secs(10),
        Arc::new(AtomicBool::new(false)),
        move |line| {
            if let Some(line) = line.strip_prefix("[stdout] ") {
                sink.lock()
                    .unwrap()
                    .get_or_insert_with(|| line.trim().to_owned());
            } else if let Some(line) = line.strip_prefix("[stderr] ") {
                let mut value = stderr.lock().unwrap();
                if value.is_empty() {
                    value.extend(line.chars().take(300));
                }
            }
        },
    )?;
    if exit != 0 {
        return Err(format!(
            "preflight command {exe} exited with {exit}: {}",
            detail.lock().unwrap()
        ));
    }
    first
        .lock()
        .unwrap()
        .take()
        .ok_or_else(|| format!("no output from {exe}"))
}

const RESERVED: &[&str] = &["rust", "rustc", "cargo", "go", "node", "nodejs"];

fn discover(
    requested: &[String],
    mut probe: impl FnMut(&str, &str) -> Option<String>,
) -> Vec<String> {
    // User labels can constrain a node to a lane but cannot assert a runtime or version.
    let mut labels = BTreeSet::new();
    let mut families = BTreeSet::new();
    for label in requested {
        let name = label
            .split('@')
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
        if RESERVED.contains(&name.as_str()) {
            families.insert(name);
        } else {
            labels.insert(label.clone());
        }
    }
    let wants =
        |names: &[&str]| requested.is_empty() || names.iter().any(|name| families.contains(*name));
    let mut add = |label: &str, version: &str| {
        labels.insert(label.to_owned());
        labels.insert(format!("{label}@{version}"));
    };
    if wants(&["rust", "rustc", "cargo"]) {
        let rust = probe("rustc", "--version").and_then(|s| version(&s, "rustc "));
        let cargo = probe("cargo", "--version").and_then(|s| version(&s, "cargo "));
        if let Some(v) = rust {
            add("rustc", &v);
            if cargo.is_some() {
                add("rust", &v);
            }
        }
        if let Some(v) = cargo {
            add("cargo", &v);
        }
    }
    if wants(&["go"])
        && let Some(v) = probe("go", "version").and_then(|s| version(&s, "go version go"))
    {
        add("go", &v);
    }
    if wants(&["node", "nodejs"])
        && let Some(v) = probe("node", "--version").and_then(|s| version(&s, "v"))
    {
        add("node", &v);
        add("nodejs", &v);
    }
    labels.into_iter().collect()
}

fn version(line: &str, prefix: &str) -> Option<String> {
    let text = line.strip_prefix(prefix)?.split_ascii_whitespace().next()?;
    if text.len() > 64
        || !text.starts_with(|c: char| c.is_ascii_digit())
        || !text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-+".contains(&b))
    {
        return None;
    }
    Some(text.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires MXC and ORCH_TOOLCHAIN_ROOTS for Rust, Go and Node"]
    fn native_toolchain_labels_match_real_launches() {
        let dir = tempfile::tempdir().unwrap();
        let expected = ["rust", "rustc", "cargo", "go", "node"].map(String::from);
        let labels = preflight(dir.path(), &expected).unwrap();
        assert!(
            expected.iter().all(|label| labels.contains(label)),
            "{labels:?}"
        );
    }

    #[test]
    fn declarations_cannot_invent_runtime_versions() {
        let labels = discover(
            &[
                "rust".into(),
                "go@1.0".into(),
                "node".into(),
                "lane-a".into(),
            ],
            |exe, arg| match (exe, arg) {
                ("rustc", "--version") => Some("rustc 1.98.0 (hash)".into()),
                ("cargo", "--version") => None,
                ("go", "version") => Some("go version go1.25.2 linux/amd64".into()),
                ("node", "--version") => Some("invalid output".into()),
                _ => panic!("unexpected probe"),
            },
        );
        assert_eq!(
            labels,
            ["go", "go@1.25.2", "lane-a", "rustc", "rustc@1.98.0"]
        );
    }

    #[test]
    fn discovery_reports_only_usable_families_and_bounded_versions() {
        let labels = discover(&[], |exe, _| match exe {
            "rustc" => Some("rustc 1.98.0-nightly".into()),
            "cargo" => Some("cargo 1.98.0".into()),
            "node" => Some("v22.5.0".into()),
            _ => None,
        });
        for item in ["rust", "rust@1.98.0-nightly", "cargo", "node@22.5.0"] {
            assert!(labels.iter().any(|s| s == item));
        }
        assert!(!labels.iter().any(|s| s == "go"));
        assert_eq!(version("v1/2/3", "v"), None);
        assert_eq!(version(&"9".repeat(65), ""), None);
    }

    #[test]
    fn custom_lanes_do_not_force_tool_installations() {
        let labels = discover(&["lane-b".into()], |_, _| panic!("unexpected tool probe"));
        assert_eq!(labels, ["lane-b"]);
    }
}

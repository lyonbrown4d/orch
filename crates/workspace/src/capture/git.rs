use super::{MAX_FILES, MAX_NAMES, Manifest, Result, at, excluded};
use std::{
    io::Read,
    path::Path,
    process::{Command, Stdio},
};

// Read Git's paths and executable bits, never index blobs. The working tree is
// authoritative for local changes, including deletions and untracked files.
pub(super) fn git_manifest(root: &Path) -> Result<Manifest> {
    let mut child = Command::new("git")
        .current_dir(root)
        .args([
            "--no-optional-locks",
            "-c",
            "core.fsmonitor=false",
            "ls-files",
            "-z",
            "--stage",
            "--cached",
            "--others",
            "--exclude-standard",
            "--",
            ".",
        ])
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(at("git ls-files"))?;
    let mut buffer = Vec::new();
    let max = (MAX_NAMES + MAX_FILES * 96) as u64;
    let result = child
        .stdout
        .take()
        .ok_or("missing git output")?
        .take(max + 1)
        .read_to_end(&mut buffer);
    if result.is_err() || buffer.len() as u64 > max {
        let _ = child.kill();
    }
    let status = child.wait().map_err(at("git ls-files"))?;
    result.map_err(at("git ls-files"))?;
    if buffer.len() as u64 > max {
        return Err("git file list exceeds limits".into());
    }
    if !status.success() {
        return Err(format!("git ls-files failed: {status}"));
    }

    let mut manifest = Manifest::default();
    for record in buffer.split(|&b| b == 0).filter(|r| !r.is_empty()) {
        let text = std::str::from_utf8(record).map_err(|_| "workspace path is not UTF-8")?;
        let (mode, path) = match text.split_once('\t') {
            None => ("", text),
            Some((stage, path)) => {
                let mut parts = stage.split(' ');
                let mode = parts.next().unwrap_or("");
                if parts.nth(1) != Some("0") {
                    return Err(format!("unmerged git entry: {path}"));
                }
                (mode, path)
            }
        };
        if path.split('/').any(excluded) {
            continue;
        }
        if !matches!(mode, "" | "100644" | "100755") || path.ends_with('/') {
            return Err(format!(
                "unsupported submodule, nested repository or link: {path}"
            ));
        }
        manifest.add(path, mode == "100755")?;
    }
    Ok(manifest)
}

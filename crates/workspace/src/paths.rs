//! File selection and path safety shared by capture and materialization.
use super::{Result, at};
use cap_std::{ambient_authority, fs::Dir};
use std::{fs, io, path::Path};

pub(super) fn private(name: &str) -> bool {
    let s = name.to_ascii_lowercase();
    matches!(
        s.as_str(),
        ".git"
            | ".hg"
            | ".svn"
            | ".ssh"
            | ".gnupg"
            | ".kube"
            | ".aws"
            | ".azure"
            | ".docker"
            | ".npmrc"
            | ".pypirc"
            | ".netrc"
            | "_netrc"
            | ".git-credentials"
            | "credentials"
            | "credentials.json"
            | "credentials.toml"
            | "secrets.json"
            | "secrets.yaml"
            | "secrets.yml"
            | "id_rsa"
            | "id_dsa"
            | "id_ecdsa"
            | "id_ed25519"
            | ".env"
    ) || s.starts_with(".env.")
        || [".pem", ".key", ".p12", ".pfx", ".jks", ".keystore"]
            .into_iter()
            .any(|suffix| s.ends_with(suffix))
}

pub(super) fn excluded(name: &str) -> bool {
    private(name)
        || matches!(
            name,
            "node_modules"
                | "target"
                | ".cache"
                | "__pycache__"
                | ".gradle"
                | ".venv"
                | ".pytest_cache"
                | ".mypy_cache"
                | ".next"
        )
}

// Apply the same conservative cross-platform rules on sender and receiver.
pub(super) fn path_ok(path: &str) -> Result<()> {
    if path.len() > 1024 || path.split('/').count() > 64 {
        return Err("workspace path exceeds limits".into());
    }
    for part in path.split('/') {
        let base = part
            .split('.')
            .next()
            .unwrap_or("")
            .trim_end()
            .to_ascii_uppercase();
        let device = matches!(
            base.as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
        ) || ["COM", "LPT"].into_iter().any(|prefix| {
            base.strip_prefix(prefix).is_some_and(|n| {
                matches!(
                    n,
                    "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                )
            })
        });
        if part.is_empty()
            || part.len() > 255
            || part.ends_with(['.', ' '])
            || part.contains(['\\', ':', '*', '?', '"', '|', '<', '>'])
            || part.chars().any(char::is_control)
            || device
            || private(part)
        {
            return Err(format!("unsupported or private workspace path {path:?}"));
        }
    }
    Ok(())
}

fn reject_link(m: &fs::Metadata, path: &Path) -> Result<()> {
    #[cfg(windows)]
    let reparse = std::os::windows::fs::MetadataExt::file_attributes(m) & 0x400 != 0;
    #[cfg(not(windows))]
    let reparse = false;
    if m.is_symlink() || reparse {
        return Err(format!(
            "workspace links are not supported: {}",
            path.display()
        ));
    }
    Ok(())
}

pub(super) fn open_root(root: &Path) -> Result<Dir> {
    let meta = fs::symlink_metadata(root).map_err(at("root"))?;
    reject_link(&meta, root)?;
    Dir::open_ambient_dir(root, ambient_authority()).map_err(at("root"))
}

// Check every path component, including directories supplied as artifact roots.
pub(super) fn inspect(root: &Path, name: &str) -> Result<Option<fs::Metadata>> {
    path_ok(name)?;
    let mut path = root.to_path_buf();
    let mut found = None;
    for part in name.split('/') {
        path.push(part);
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(at(name)(e)),
        };
        reject_link(&meta, &path)?;
        found = Some(meta);
    }
    Ok(found)
}

//! Offline package state is per attempt. Administrator-supplied dependency seeds
//! are read only by the worker. No cache root is mounted into a job sandbox.
use super::{directory, utf8};
use cap_std::{ambient_authority, fs::Dir};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};
use walkdir::WalkDir;

const MAX_ENTRIES: usize = 100_000;
const MAX_BYTES: u64 = 1024 * 1024 * 1024;
const MAX_LOCK: u64 = 24 * 1024 * 1024;

/// Windows may redirect TEMP and TMP into an uninitialized package profile
/// on entry to ProcessContainer. Cargo applies these settings *inside* the
/// sandbox when launching rustc, build scripts, tests and the linker.
#[cfg(windows)]
pub(super) fn cargo_temp(home: &Path) -> io::Result<()> {
    let cargo = home.join("cargo");
    fs::create_dir(&cargo)?;
    fs::write(
        cargo.join("config.toml"),
        r#"[env]
TEMP = { value = ".", relative = true, force = true }
TMP = { value = ".", relative = true, force = true }
"#,
    )
}

pub(super) fn environment(home: &Path) -> Result<Vec<(String, String)>, String> {
    let mut vars = Vec::new();
    // Windows AppContainers may redirect TEMP to a package-local path which
    // does not exist in a fresh profile. Give Go an existing private directory.
    vars.push(("GOTMPDIR".into(), utf8(home)?));
    for (key, path) in [
        ("CARGO_HOME", "cargo"),
        ("GOPATH", "go"),
        ("GOMODCACHE", "go/pkg/mod"),
        ("GOCACHE", "go-build"),
        ("npm_config_cache", "npm"),
        ("XDG_CACHE_HOME", "cache"),
    ] {
        vars.push((key.to_owned(), utf8(&home.join(path))?));
    }
    for (key, value) in [
        ("CARGO_NET_OFFLINE", "true"),
        ("GOENV", "off"),
        ("GOPROXY", "off"),
        ("GOTOOLCHAIN", "local"),
        ("npm_config_offline", "true"),
        ("npm_config_update_notifier", "false"),
        ("npm_config_audit", "false"),
    ] {
        vars.push((key.to_owned(), value.to_owned()));
    }
    Ok(vars)
}

struct Budget {
    entries: usize,
    bytes: u64,
}

fn check_path(path: &Path) -> io::Result<fs::Metadata> {
    let metadata = fs::symlink_metadata(path)?;
    #[cfg(windows)]
    let reparse = std::os::windows::fs::MetadataExt::file_attributes(&metadata) & 0x400 != 0;
    #[cfg(not(windows))]
    let reparse = false;
    if metadata.is_symlink() || reparse || !(metadata.is_dir() || metadata.is_file()) {
        return Err(io::Error::other(
            "offline dependencies cannot include links or special files",
        ));
    }
    Ok(metadata)
}

fn package_key(path: &Path) -> io::Result<Option<String>> {
    let metadata = match check_path(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        other => other?,
    };
    if !metadata.is_file() || metadata.len() > MAX_LOCK {
        return Err(io::Error::other("invalid dependency lock file"));
    }
    let mut hash = Sha256::new();
    let bytes = io::copy(&mut fs::File::open(path)?.take(MAX_LOCK + 1), &mut hash)?;
    if bytes != metadata.len() {
        return Err(io::Error::other("lock file changed"));
    }
    Ok(Some(format!("{:x}", hash.finalize())))
}

// All components originate in the layout below or a hexadecimal digest.
// Check every ancestor, not just the terminal directory.
fn subtree(seed: &Path, relative: &Path) -> io::Result<Option<PathBuf>> {
    let mut path = seed.to_owned();
    for part in relative {
        path.push(part);
        match check_path(&path) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => return Err(io::Error::other("expected offline cache directory")),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        }
    }
    Ok(Some(path))
}

fn copy_tree(from: &Path, to: &Path, budget: &mut Budget, cancel: &AtomicBool) -> io::Result<()> {
    let source = Dir::open_ambient_dir(from, ambient_authority())?;
    for entry in WalkDir::new(from)
        .follow_root_links(false)
        .follow_links(false)
    {
        if cancel.load(Ordering::Acquire) {
            return Err(io::Error::other("cancelled"));
        }
        budget.entries = budget
            .entries
            .checked_sub(1)
            .ok_or_else(|| io::Error::other("offline dependency file limit exceeded"))?;
        let entry = entry?;
        let relative = entry.path().strip_prefix(from).map_err(io::Error::other)?;
        let dest = to.join(relative);
        let metadata = check_path(entry.path())?;
        if metadata.is_dir() {
            fs::create_dir_all(&dest)?;
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if matches!(
            name.as_str(),
            ".npmrc"
                | ".netrc"
                | "credentials"
                | "credentials.toml"
                | ".env"
                | "id_rsa"
                | "id_ed25519"
        ) || name.starts_with(".env.")
            || name.ends_with(".pem")
            || name.ends_with(".key")
        {
            return Err(io::Error::other("private file in offline cache"));
        }
        let file = source.open(relative)?.into_std();
        #[cfg(windows)]
        let links = winapi_util::file::information(&file)?.number_of_links();
        #[cfg(unix)]
        let links = std::os::unix::fs::MetadataExt::nlink(&file.metadata()?);
        #[cfg(not(any(windows, unix)))]
        let links = 0;
        if links != 1 || !file.metadata()?.is_file() {
            return Err(io::Error::other(
                "expected regular dependency file with one link",
            ));
        }
        budget.bytes = budget
            .bytes
            .checked_sub(metadata.len())
            .ok_or_else(|| io::Error::other("offline dependencies exceed 1 GiB"))?;
        let mut out = fs::File::create_new(dest)?;
        let copied = io::copy(&mut file.take(metadata.len() + 1), &mut out)?;
        if copied != metadata.len() {
            return Err(io::Error::other("offline dependency changed"));
        }
    }
    Ok(())
}

fn populate(seed: &Path, root: &Path, home: &Path, cancel: &AtomicBool) -> io::Result<()> {
    let mut budget = Budget {
        entries: MAX_ENTRIES,
        bytes: MAX_BYTES,
    };
    for (tool, lock, target, folders) in [
        (
            "rust",
            "Cargo.lock",
            "cargo",
            &["registry/index", "registry/cache"][..],
        ),
        ("go", "go.sum", "go/pkg/mod", &["cache/download"][..]),
        ("node", "package-lock.json", "npm", &["_cacache"][..]),
    ] {
        let Some(key) = package_key(&root.join(lock))? else {
            continue;
        };
        for folder in folders {
            let relative = Path::new(tool).join(&key).join(folder);
            if let Some(source) = subtree(seed, &relative)? {
                copy_tree(
                    &source,
                    &home.join(target).join(folder),
                    &mut budget,
                    cancel,
                )?;
            }
        }
    }
    Ok(())
}

pub(super) fn prepare(
    seed: &Path,
    root: &Path,
    home: &Path,
    tools: &[String],
    cancel: &AtomicBool,
) -> Result<(), String> {
    if !seed.is_absolute() {
        return Err("ORCH_OFFLINE_CACHE must be absolute".into());
    }
    check_path(seed).map_err(|e| format!("offline seed: {e}"))?;
    let seed = directory(seed)?;
    if [root, home]
        .into_iter()
        .chain(tools.iter().map(Path::new))
        .any(|p| seed.starts_with(p) || p.starts_with(&seed))
    {
        return Err("offline seed overlaps a job or toolchain directory".into());
    }
    populate(&seed, root, home, cancel).map_err(|e| format!("offline dependencies: {e}"))
}

#[cfg(test)]
mod tests;

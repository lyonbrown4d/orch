//! Immutable seed bytes are process-local. Jobs only get fresh writable files.
use moka::sync::Cache;
use std::{
    fs::{File, Metadata},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, LazyLock},
    time::Duration,
};
mod version;
use version::Version;

const MIN_CLONE: u64 = 64 * 1024;
const MAX_CACHED_FILE: u64 = 4 * 1024 * 1024;

#[derive(Clone)]
struct Entry {
    version: Version,
    bytes: Arc<[u8]>,
}

// Charge at least 1 KiB so very small index files cannot dominate the cache.
static CACHE: LazyLock<Cache<PathBuf, Entry>> = LazyLock::new(|| {
    Cache::builder()
        .weigher(|path: &PathBuf, entry: &Entry| {
            let bytes = entry.bytes.len().saturating_add(path.as_os_str().len());
            u32::try_from(bytes.max(1024)).unwrap_or(u32::MAX)
        })
        .max_capacity(64 * 1024 * 1024)
        .time_to_idle(Duration::from_secs(120))
        .build()
});

#[derive(Default)]
pub(super) struct Stats {
    pub(super) seed_dirs_found: usize,
    pub(super) seed_dirs_missing: usize,
    cache_hits: usize,
    cache_misses: usize,
    cloned_files: usize,
    copied_files: usize,
    source_bytes_read: u64,
}

impl Stats {
    pub(super) fn record(&self, logical_bytes: u64) {
        if self.seed_dirs_found + self.seed_dirs_missing == 0 {
            return;
        }
        tracing::info!(
            seed_dirs_found = self.seed_dirs_found,
            seed_dirs_missing = self.seed_dirs_missing,
            cache_hits = self.cache_hits,
            cache_misses = self.cache_misses,
            cloned_files = self.cloned_files,
            copied_files = self.copied_files,
            source_bytes_read = self.source_bytes_read,
            logical_bytes,
            "offline dependency preparation"
        );
    }
}

fn changed() -> io::Error {
    io::Error::other("offline dependency changed")
}

pub(super) fn materialize(
    mut file: File,
    path: &Path,
    metadata: &Metadata,
    dest: &Path,
    stats: &mut Stats,
) -> io::Result<()> {
    let version = Version::read(&file)?;
    version.check_path_metadata(metadata)?;
    let cacheable = version.reusable() && (1..=MAX_CACHED_FILE).contains(&version.len);

    if cacheable {
        if let Some(entry) = CACHE.get(path).filter(|entry| entry.version == version) {
            File::create_new(dest)?.write_all(&entry.bytes)?;
            verify(&file, path, version)?;
            stats.cache_hits += 1;
            return Ok(());
        }
        stats.cache_misses += 1;
    }

    let Some(mut out) = clone_or_create(&mut file, dest, version.len)? else {
        verify(&file, path, version)?;
        stats.cloned_files += 1;
        return Ok(());
    };

    let mut reader = (&mut file).take(version.len + 1);
    if cacheable {
        let mut bytes = Vec::with_capacity(version.len as usize + 1);
        reader.read_to_end(&mut bytes)?;
        if bytes.len() as u64 != version.len {
            return Err(changed());
        }
        out.write_all(&bytes)?;
        verify(&file, path, version)?;
        CACHE.insert(
            path.to_owned(),
            Entry {
                version,
                bytes: bytes.into(),
            },
        );
    } else {
        if io::copy(&mut reader, &mut out)? != version.len {
            return Err(changed());
        }
        verify(&file, path, version)?;
    }
    stats.copied_files += 1;
    stats.source_bytes_read += version.len;
    Ok(())
}

fn verify(file: &File, path: &Path, before: Version) -> io::Result<()> {
    if Version::read(file)? != before {
        return Err(changed());
    }
    before.check_path_metadata(&super::check_path(path)?)
}

// None means the filesystem produced a separate copy-on-write file.
// Always use the capability-opened source handle, never reopen its path to copy.
fn clone_or_create(file: &mut File, dest: &Path, len: u64) -> io::Result<Option<File>> {
    use std::io::Seek;
    if len < MIN_CLONE {
        return File::create_new(dest).map(Some);
    }

    #[cfg(target_os = "macos")]
    {
        use std::fs;
        use std::os::unix::fs::PermissionsExt;
        // fclonefileat requires a new path and inherits read-only seed mode.
        if reflink_copy::reflink_file_to_path(file, dest).is_ok() {
            fs::set_permissions(dest, fs::Permissions::from_mode(0o600))?;
            if fs::metadata(dest)?.len() != len {
                return Err(changed());
            }
            return Ok(None);
        }
        file.rewind()?;
        File::create_new(dest).map(Some)
    }

    #[cfg(not(target_os = "macos"))]
    {
        let mut out = File::create_new(dest)?;
        if reflink_copy::reflink_file(file, &out).is_ok() {
            if out.metadata()?.len() != len {
                return Err(changed());
            }
            return Ok(None);
        }
        // A failed clone may have allocated extents or changed the offset.
        out.set_len(0)?;
        out.rewind()?;
        file.rewind()?;
        Ok(Some(out))
    }
}

#[cfg(test)]
mod tests;

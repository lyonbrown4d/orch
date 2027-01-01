//! Cache eligibility is decided using the opened seed, even on a hit.
//! Do not rely on mtime alone. Package managers often preserve timestamps.
use std::{
    fs::{File, Metadata},
    io,
    time::SystemTime,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Version {
    pub(super) len: u64,
    modified: SystemTime,
    identity: (u64, u64),
    changed: Option<(i64, i64)>,
}

impl Version {
    pub(super) fn read(file: &File) -> io::Result<Self> {
        let metadata = file.metadata()?;
        #[cfg(unix)]
        let (links, identity, changed) = {
            use std::os::unix::fs::MetadataExt;
            (
                metadata.nlink(),
                (metadata.dev(), metadata.ino()),
                Some((metadata.ctime(), metadata.ctime_nsec())),
            )
        };
        #[cfg(windows)]
        let (links, identity, changed) = {
            let info = winapi_util::file::information(file)?;
            (
                info.number_of_links(),
                (info.volume_serial_number(), info.file_index()),
                change_time(file),
            )
        };
        #[cfg(not(any(unix, windows)))]
        let (links, identity, changed) = (0, (0, 0), None);

        if links != 1 || !metadata.is_file() {
            return Err(io::Error::other(
                "expected regular dependency file with one link",
            ));
        }
        Ok(Self {
            len: metadata.len(),
            modified: metadata.modified()?,
            identity,
            changed,
        })
    }

    pub(super) fn reusable(self) -> bool {
        self.identity.1 != 0 && self.changed.is_some_and(|value| value != (0, 0))
    }

    pub(super) fn check_path_metadata(self, metadata: &Metadata) -> io::Result<()> {
        if !metadata.is_file()
            || self.len != metadata.len()
            || self.modified != metadata.modified()?
        {
            return Err(super::changed());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if self.identity != (metadata.dev(), metadata.ino()) {
                return Err(super::changed());
            }
        }
        Ok(())
    }
}

#[cfg(windows)]
fn change_time(file: &File) -> Option<(i64, i64)> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_BASIC_INFO, FileBasicInfo, GetFileInformationByHandleEx,
    };
    let mut info = FILE_BASIC_INFO::default();
    // SAFETY: file owns a live handle for the call. FileBasicInfo expects
    // exactly this writable, aligned FILE_BASIC_INFO buffer and byte count.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileBasicInfo,
            (&raw mut info).cast(),
            size_of::<FILE_BASIC_INFO>() as u32,
        )
    };
    (ok != 0 && info.ChangeTime != 0).then_some((info.ChangeTime, info.CreationTime))
}

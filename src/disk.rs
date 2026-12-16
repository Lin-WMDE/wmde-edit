// SPDX-License-Identifier: GPL-3.0-only

//! WMDE: writing a document to disk, and telling whether its file changed since it was read.

use std::{
    fs::{self, File, Metadata, OpenOptions},
    io::{self, Write},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    process,
    sync::atomic::{AtomicU32, Ordering},
    time::SystemTime,
};

/// What a file looked like when a tab last read or wrote it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DiskStamp {
    modified: SystemTime,
    len: u64,
}

/// The stamp of the file at `path`, or `None` when there is no file to stamp.
pub fn stamp(path: &Path) -> Option<DiskStamp> {
    let meta = fs::metadata(path).ok()?;
    Some(DiskStamp {
        modified: meta.modified().ok()?,
        len: meta.len(),
    })
}

/// Writes `bytes` to `path` and syncs them. A regular file that we own, may write and that
/// has one link is replaced through a temporary file next to it, so a failed write leaves
/// the old file whole. Anything else - a new file, a symbolic link, a file of another owner
/// or group, a hard link, a folder we may not write - is written in place, as upstream did.
pub fn write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Ok(meta) = fs::symlink_metadata(path)
        && meta.file_type().is_file()
        && meta.nlink() == 1
        && meta.mode() & 0o200 != 0
        && replace(path, bytes, &meta)?
    {
        return Ok(());
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

/// Replaces `path` with a synced temporary copy holding `bytes`. `Ok(false)` means the
/// file cannot be replaced without changing its owner or group, or the temporary file
/// could not be made: the caller writes in place. A failed write is an error, and the
/// original stays as it was.
fn replace(path: &Path, bytes: &[u8], meta: &Metadata) -> io::Result<bool> {
    let Some((temp_path, mut temp)) = create_temp(path) else {
        return Ok(false);
    };
    let result = (|| {
        let temp_meta = temp.metadata()?;
        if temp_meta.uid() != meta.uid() || temp_meta.gid() != meta.gid() {
            return Ok(false);
        }
        temp.write_all(bytes)?;
        temp.set_permissions(fs::Permissions::from_mode(meta.mode() & 0o7777))?;
        temp.sync_all()?;
        fs::rename(&temp_path, path)?;
        Ok(true)
    })();
    if !matches!(result, Ok(true))
        && let Err(err) = fs::remove_file(&temp_path)
    {
        log::warn!("failed to remove {:?}: {}", temp_path, err);
    }
    if matches!(result, Ok(true))
        && let Some(dir) = path.parent()
        && let Err(err) = File::open(dir).and_then(|dir| dir.sync_all())
    {
        // The data is on disk; only the new name may not be yet.
        log::warn!("failed to sync {:?}: {}", dir, err);
    }
    result
}

/// A new hidden file next to `path`, or `None` when its folder does not take one.
fn create_temp(path: &Path) -> Option<(PathBuf, File)> {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let dir = path.parent()?;
    let name = path.file_name()?.to_string_lossy();
    for _ in 0..16 {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let temp_path = dir.join(format!(".{name}.wmde-{}-{n}", process::id()));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)
        {
            Ok(file) => return Some((temp_path, file)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => {
                log::info!("writing {:?} in place: {}", path, err);
                return None;
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{stamp, write};
    use std::{
        fs,
        os::unix::fs::{MetadataExt, PermissionsExt},
        path::PathBuf,
    };

    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("wmde-edit-disk-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn own_file_is_replaced_whole_and_keeps_its_mode() {
        let dir = scratch("replace");
        let path = dir.join("a.txt");
        fs::write(&path, "old").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        let inode = fs::metadata(&path).unwrap().ino();
        write(&path, b"new text").unwrap();
        let meta = fs::metadata(&path).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new text");
        assert_eq!(meta.mode() & 0o7777, 0o640);
        assert_ne!(meta.ino(), inode);
        // No temporary file is left behind.
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn hard_link_is_written_in_place() {
        let dir = scratch("link");
        let path = dir.join("a.txt");
        let other = dir.join("b.txt");
        fs::write(&path, "old").unwrap();
        fs::hard_link(&path, &other).unwrap();
        let inode = fs::metadata(&path).unwrap().ino();
        write(&path, b"new").unwrap();
        assert_eq!(fs::metadata(&path).unwrap().ino(), inode);
        assert_eq!(fs::read(&other).unwrap(), b"new");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn read_only_file_is_not_replaced() {
        // Root writes a read-only file anyway; there is nothing to check.
        if fs::metadata("/proc/self").is_ok_and(|meta| meta.uid() == 0) {
            return;
        }
        let dir = scratch("readonly");
        let path = dir.join("a.txt");
        fs::write(&path, "old").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).unwrap();
        let err = write(&path, b"new").unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
        assert_eq!(fs::read(&path).unwrap(), b"old");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn symbolic_link_stays_a_link() {
        let dir = scratch("symlink");
        let path = dir.join("a.txt");
        let link = dir.join("b.txt");
        fs::write(&path, "old").unwrap();
        std::os::unix::fs::symlink(&path, &link).unwrap();
        write(&link, b"new").unwrap();
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read(&path).unwrap(), b"new");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn new_file_is_created() {
        let dir = scratch("new");
        let path = dir.join("a.txt");
        write(&path, b"text").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"text");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn stamp_follows_the_file() {
        let dir = scratch("stamp");
        let path = dir.join("a.txt");
        assert_eq!(stamp(&path), None);
        write(&path, b"one").unwrap();
        let first = stamp(&path).unwrap();
        assert_eq!(stamp(&path), Some(first));
        write(&path, b"two two").unwrap();
        assert_ne!(stamp(&path), Some(first));
        fs::remove_dir_all(&dir).unwrap();
    }
}

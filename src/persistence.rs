//! Publish complete saves without truncating the previous file.

use anyhow::Result;
use std::fs;
use std::io::{self, BufWriter, ErrorKind, Write};
use std::path::Path;
use tracing::warn;

/// Save `contents` to `path` so a failed save never truncates an existing regular file.
///
/// Regular files are replaced by renaming a synced temporary file over them, following
/// existing symlinks and preserving Unix permissions. Root also preserves ownership, taking
/// it from the parent directory for a new file. A writable file in a directory that
/// is not writable is overwritten in place instead, with a warning that the save is not atomic.
/// Devices, FIFOs, and pipes such as `/dev/null` or `/dev/stdout` are written in place.
/// Directories are rejected.
pub fn atomic_write(path: &Path, contents: &[u8]) -> Result<()> {
    write_with(path, |writer| Ok(writer.write_all(contents)?))
}

/// Check that [`atomic_write`] can save to `path`, without creating or truncating anything.
///
/// The parent directory must exist, the destination must not be a directory, and an existing
/// regular file must be writable, or the directory writable for a new file. Devices, FIFOs,
/// and pipes are not checked. Errors match the ones a failed save reports.
pub fn check_destination(path: &Path) -> Result<()> {
    if let Destination::New = inspect(path)? {
        let parent = parent_dir(path);
        match fs::metadata(parent) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => return Err(cannot_save(path, ErrorKind::NotADirectory, "directory")),
            Err(error) => return Err(cannot_save(path, error.kind(), "directory")),
        }
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let c_parent = std::ffi::CString::new(parent.as_os_str().as_bytes())?;
            // SAFETY: `c_parent` is a valid NUL-terminated path for the duration of the call.
            if unsafe { libc::access(c_parent.as_ptr(), libc::W_OK | libc::X_OK) } != 0 {
                let kind = io::Error::last_os_error().kind();
                return Err(save_error(path, kind, "directory", parent));
            }
        }
    }
    Ok(())
}

enum Destination {
    /// A device, FIFO, or pipe, written in place.
    Special,
    /// A writable regular file, replaced atomically.
    File(fs::Metadata),
    /// Nothing exists at the path yet.
    New,
}

fn inspect(path: &Path) -> Result<Destination> {
    match fs::metadata(path) {
        Ok(metadata) if metadata.is_dir() => {
            Err(cannot_save(path, ErrorKind::IsADirectory, "file"))
        }
        Ok(metadata) if !metadata.is_file() => Ok(Destination::Special),
        Ok(metadata) => {
            // Read-only temporary files cannot be cleaned up on Windows after an error.
            if metadata.permissions().readonly() {
                return Err(cannot_save(path, ErrorKind::PermissionDenied, "file"));
            }
            // Preserve fs::write's access check without creating or truncating the file.
            fs::OpenOptions::new()
                .write(true)
                .open(path)
                .map_err(|error| cannot_save(path, error.kind(), "file"))?;
            Ok(Destination::File(metadata))
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {
            if path.as_os_str().is_empty() {
                return Err(cannot_save(path, ErrorKind::NotFound, "directory"));
            }
            if path.file_name().is_none()
                || path
                    .as_os_str()
                    .to_string_lossy()
                    .ends_with(std::path::is_separator)
            {
                return Err(cannot_save(path, ErrorKind::IsADirectory, "file"));
            }
            if fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_symlink()) {
                return Err(io::Error::new(
                    ErrorKind::NotFound,
                    format!(
                        "Cannot save to {}: symlink target does not exist",
                        path.display()
                    ),
                )
                .into());
            }
            Ok(Destination::New)
        }
        Err(error) => Err(cannot_save(path, error.kind(), "directory")),
    }
}

/// A save error naming the user's path and the plain cause, never a temporary file name.
/// `subject` ("file" or "directory") is what a permission error refers to. The
/// [`io::ErrorKind`] stays available through `downcast_ref::<io::Error>()`.
fn cannot_save(path: &Path, kind: ErrorKind, subject: &str) -> anyhow::Error {
    let refused = if subject == "file" {
        path
    } else {
        parent_dir(path)
    };
    save_error(path, kind, subject, refused)
}

fn save_error(path: &Path, kind: ErrorKind, subject: &str, _refused: &Path) -> anyhow::Error {
    let reason = match kind {
        ErrorKind::NotFound => "directory does not exist".to_string(),
        ErrorKind::NotADirectory => "parent is not a directory".to_string(),
        ErrorKind::IsADirectory => "is a directory".to_string(),
        ErrorKind::PermissionDenied => {
            let reason = format!("{subject} is not writable");
            #[cfg(unix)]
            let reason = match other_owner(_refused) {
                Some(owner) => format!("{reason} (owned by {owner})"),
                None => reason,
            };
            reason
        }
        ErrorKind::ReadOnlyFilesystem => "file system is read-only".to_string(),
        kind => kind.to_string(),
    };
    io::Error::new(kind, format!("Cannot save to {}: {reason}", path.display())).into()
}

#[cfg(unix)]
fn other_owner(path: &Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let uid = fs::metadata(path).ok()?.uid();
    // SAFETY: geteuid has no preconditions.
    if uid == unsafe { libc::geteuid() } {
        None
    } else if uid == 0 {
        Some("root".into())
    } else {
        Some(format!("uid {uid}"))
    }
}

fn parent_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

/// Create missing parent directories. Existing directory symlinks are followed.
pub(crate) fn create_parent_dir(path: &Path) -> Result<()> {
    let dir = parent_dir(path);
    let mut ancestor = dir;
    loop {
        match fs::metadata(ancestor) {
            Ok(meta) if meta.is_dir() => break,
            Ok(_) => return Err(cannot_save(path, ErrorKind::NotADirectory, "directory")),
            Err(e) if e.kind() == ErrorKind::NotFound => {
                if fs::symlink_metadata(ancestor).is_ok_and(|m| m.is_symlink()) {
                    return Err(io::Error::new(
                        e.kind(),
                        format!(
                            "Cannot save to {}: {} is a symlink to a missing directory",
                            path.display(),
                            ancestor.display()
                        ),
                    )
                    .into());
                }
                let parent = parent_dir(ancestor);
                if ancestor == parent {
                    return Err(cannot_save(path, e.kind(), "directory"));
                }
                ancestor = parent;
            }
            Err(e) => return Err(cannot_save(path, e.kind(), "directory")),
        }
    }
    if ancestor == dir {
        return Ok(());
    }
    #[cfg(unix)]
    if is_root() {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        let parent = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY)
            .open(ancestor)
            .map_err(|e| save_error(path, e.kind(), "directory", ancestor))?;
        let owner = parent.metadata()?;
        // SAFETY: getegid has no preconditions.
        if owner.uid() != 0 || owner.gid() != unsafe { libc::getegid() } {
            // Create as the owner. A post-mkdir chown by path could transfer an
            // unrelated directory if another process replaced an ancestor.
            let suffix = dir.strip_prefix(ancestor).unwrap_or(dir);
            match mkdir_as_owner(&parent, suffix, &owner) {
                Ok(()) => return Ok(()),
                Err(error) => warn!(
                    "Could not create {} as its parent's owner ({error}); creating it as root",
                    dir.display()
                ),
            }
        }
    }
    fs::create_dir_all(dir).map_err(|e| save_error(path, e.kind(), "directory", ancestor))
}

#[cfg(unix)]
pub(crate) fn is_root() -> bool {
    // SAFETY: geteuid has no preconditions.
    unsafe { libc::geteuid() == 0 }
}

#[cfg(unix)]
fn mkdir_as_owner(parent: &fs::File, suffix: &Path, owner: &fs::Metadata) -> io::Result<()> {
    use std::os::{
        fd::AsRawFd,
        unix::{fs::MetadataExt, process::CommandExt},
    };
    use std::process::Command;

    // Search only system-managed directories. NixOS exposes coreutils in
    // its system profile, and the caller's PATH may contain untrusted tools.
    let mut cmd = Command::new("mkdir");
    cmd.arg("-p")
        .arg(Path::new(".").join(suffix))
        .env_clear()
        .env(
            "PATH",
            "/bin:/usr/bin:/run/current-system/sw/bin:/system/bin",
        )
        .uid(owner.uid())
        .gid(owner.gid());
    let fd = parent.as_raw_fd();
    // SAFETY: fchdir is async-signal-safe. The parent fd stays open until
    // output() returns. Starting here also works with unsearchable ancestors.
    unsafe {
        cmd.pre_exec(move || {
            if libc::fchdir(fd) == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let output = cmd.output()?;
    if output.status.success() {
        Ok(())
    } else {
        Err(io::Error::other(
            String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        ))
    }
}

#[cfg(unix)]
fn match_owner(file: &fs::File, existing: Option<&fs::Metadata>, parent: &Path) -> io::Result<()> {
    let parent_metadata;
    let wanted = match existing {
        Some(metadata) => metadata,
        None => {
            parent_metadata = fs::metadata(parent)?;
            &parent_metadata
        }
    };
    inherit_owner(file, wanted)
}

#[cfg(unix)]
fn inherit_owner(file: &fs::File, wanted: &fs::Metadata) -> io::Result<()> {
    use std::os::unix::fs::{MetadataExt, fchown};
    let created = file.metadata()?;
    if (created.uid(), created.gid()) != (wanted.uid(), wanted.gid()) {
        fchown(file, Some(wanted.uid()), Some(wanted.gid()))?;
    }
    Ok(())
}

/// Create a new file relative to the directory that supplies its ownership.
/// Existing files are never opened or modified by this operation.
#[cfg(unix)]
pub(crate) fn create_owned_at(
    dir: &fs::File,
    name: &std::ffi::OsStr,
    flags: rustix::fs::OFlags,
    mode: rustix::fs::Mode,
) -> io::Result<fs::File> {
    use rustix::fs::{OFlags, openat};
    let file = fs::File::from(openat(
        dir,
        name,
        flags | OFlags::CREATE | OFlags::EXCL,
        mode,
    )?);
    if is_root()
        && let Err(error) = dir.metadata().and_then(|m| inherit_owner(&file, &m))
    {
        warn!(
            "Could not preserve ownership of {}: {error}",
            name.to_string_lossy()
        );
    }
    Ok(file)
}

/// Truncate and write `path` in place, as fs::write did.
fn write_in_place(path: &Path, write: impl FnOnce(&mut dyn Write) -> Result<()>) -> Result<()> {
    let file = fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(path)
        .map_err(|error| cannot_save(path, error.kind(), "file"))?;
    let mut buffered = BufWriter::new(file);
    write(&mut buffered)?;
    buffered.flush()?;
    Ok(())
}

fn write_with(path: &Path, write: impl FnOnce(&mut dyn Write) -> Result<()>) -> Result<()> {
    let existing = match inspect(path)? {
        // Devices, FIFOs, and pipes (/dev/null, /dev/stdout) cannot be replaced; write
        // through them as fs::write did. O_TRUNC is ignored for FIFOs and terminals.
        Destination::Special => return write_in_place(path, write),
        Destination::File(metadata) => Some(metadata),
        Destination::New => None,
    };
    let permissions = existing.as_ref().map(fs::Metadata::permissions);
    let resolved = match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => Some(fs::canonicalize(path)?),
        Ok(_) => None,
        Err(error) if error.kind() == ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    let target = resolved.as_deref().unwrap_or(path);
    let parent = parent_dir(target);
    let mut builder = tempfile::Builder::new();
    builder.prefix(".xfr-");
    #[cfg(unix)]
    if existing.is_none() {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o666));
    }
    let mut temporary = match builder.tempfile_in(parent) {
        Ok(temporary) => temporary,
        // fs::write could overwrite a writable file in a directory that is not writable.
        // Keep that working, at the cost of atomicity.
        Err(error) if error.kind() == ErrorKind::PermissionDenied && permissions.is_some() => {
            warn!(
                "{} is not writable; saving {} in place, so the save is not atomic",
                parent.display(),
                path.display()
            );
            return write_in_place(target, write);
        }
        Err(error) => return Err(save_error(path, error.kind(), "directory", parent)),
    };
    // Keep the usual write semantics outside privileged Unix saves. In
    // particular, the kernel may clear set-ID bits when the contents change.
    #[cfg(unix)]
    let privileged = is_root();
    #[cfg(not(unix))]
    let privileged = false;
    if !privileged && let Some(mode) = &permissions {
        temporary.as_file().set_permissions(mode.clone())?;
    }
    {
        let mut buffered = BufWriter::new(temporary.as_file_mut());
        write(&mut buffered)?;
        buffered.flush()?;
    }
    #[cfg(unix)]
    if privileged {
        use std::os::unix::fs::PermissionsExt;
        if let Err(error) = match_owner(temporary.as_file(), existing.as_ref(), parent) {
            warn!(
                "Could not preserve ownership of {}: {error}",
                path.display()
            );
        }
        if let Some(permissions) = permissions {
            // A data save should never grant set-ID privileges on new contents.
            let mode = fs::Permissions::from_mode(permissions.mode() & !0o6000);
            temporary.as_file().set_permissions(mode)?;
        }
    }
    temporary.as_file().sync_all()?;
    temporary
        .persist(target)
        .map_err(|error| save_error(path, error.error.kind(), "directory", parent))?;
    // Make the rename itself durable. Best effort: the new contents are already in place, and
    // some filesystems refuse to open or fsync a directory.
    #[cfg(unix)]
    let _ = fs::File::open(parent).and_then(|dir| dir.sync_all());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_write_preserves_previous_save_and_cleans_temporary() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("saved");
        fs::write(&path, b"previous").unwrap();
        assert!(
            write_with(&path, |writer| {
                writer.write_all(b"partial")?;
                anyhow::bail!("simulated write failure");
            })
            .is_err()
        );
        assert_eq!(fs::read(&path).unwrap(), b"previous");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn replaces_previous_contents_completely() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("saved");
        fs::write(&path, b"a longer previous save").unwrap();
        write_with(&path, |writer| Ok(writer.write_all(b"new")?)).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn rejects_directory_without_touching_contents() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("saved");
        fs::create_dir(&path).unwrap();
        fs::write(path.join("keep"), b"previous").unwrap();
        assert!(write_with(&path, |_| panic!("must reject before writing")).is_err());
        assert_eq!(fs::read(path.join("keep")).unwrap(), b"previous");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn rejects_readonly_destination_before_creating_temporary() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("saved");
        fs::write(&path, b"previous").unwrap();
        let original = path.metadata().unwrap().permissions();
        let mut readonly = original.clone();
        readonly.set_readonly(true);
        fs::set_permissions(&path, readonly).unwrap();
        let result = write_with(&path, |_| panic!("must reject before writing"));
        fs::set_permissions(&path, original).unwrap();
        assert!(result.is_err());
        assert_eq!(fs::read(&path).unwrap(), b"previous");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn preserves_permissions_and_follows_symlinks() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("saved");
        let link = dir.path().join("link");
        fs::write(&path, b"previous").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o666)).unwrap();
        symlink("saved", &link).unwrap();
        write_with(&link, |writer| {
            let temporary = fs::read_dir(dir.path())
                .unwrap()
                .map(|entry| entry.unwrap())
                .find(|entry| entry.file_name().to_string_lossy().starts_with(".xfr-"))
                .unwrap();
            assert_eq!(
                temporary.metadata().unwrap().permissions().mode() & 0o7777,
                if is_root() { 0o600 } else { 0o666 }
            );
            Ok(writer.write_all(b"new")?)
        })
        .unwrap();
        assert!(link.symlink_metadata().unwrap().file_type().is_symlink());
        assert_eq!(fs::read(&path).unwrap(), b"new");
        assert_eq!(
            path.metadata().unwrap().permissions().mode() & 0o7777,
            0o666
        );

        let plain = dir.path().join("plain");
        let new = dir.path().join("new");
        fs::File::create(&plain).unwrap();
        write_with(&new, |writer| Ok(writer.write_all(b"new")?)).unwrap();
        assert_eq!(
            new.metadata().unwrap().permissions().mode(),
            plain.metadata().unwrap().permissions().mode()
        );
    }

    #[cfg(unix)]
    #[test]
    fn rejects_destination_the_owner_cannot_write() {
        use std::os::unix::fs::PermissionsExt;
        // Root bypasses the owner permission check this regression exercises.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("saved");
        fs::write(&path, b"previous").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o460)).unwrap();
        let result = write_with(&path, |_| panic!("must reject before writing"));
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(
            result
                .unwrap_err()
                .downcast_ref::<std::io::Error>()
                .unwrap()
                .kind(),
            ErrorKind::PermissionDenied
        );
        assert_eq!(fs::read(&path).unwrap(), b"previous");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn writes_through_character_devices() {
        atomic_write(Path::new("/dev/null"), b"discarded").unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn writes_through_fifos() {
        use std::io::Read;
        use std::os::unix::{
            ffi::OsStrExt,
            fs::{FileTypeExt, OpenOptionsExt},
        };
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("fifo");
        let c_path = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
        // A non-blocking reader lets the writer open without a second thread.
        let mut reader = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&fifo)
            .unwrap();
        write_with(&fifo, |writer| Ok(writer.write_all(b"result")?)).unwrap();
        let mut received = Vec::new();
        reader.read_to_end(&mut received).unwrap();
        assert_eq!(received, b"result");
        assert!(fifo.symlink_metadata().unwrap().file_type().is_fifo());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn rejects_broken_symlink_without_replacing_it() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink("missing", &link).unwrap();
        assert!(write_with(&link, |_| panic!("must reject before writing")).is_err());
        assert!(link.symlink_metadata().unwrap().file_type().is_symlink());
        assert!(!dir.path().join("missing").exists());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn overwrites_writable_file_in_readonly_directory_in_place() {
        use std::os::unix::fs::PermissionsExt;
        // Root ignores directory permissions, so the temporary file would succeed.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("saved");
        fs::write(&path, b"a longer previous save").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o555)).unwrap();
        let checked = check_destination(&path);
        let result = atomic_write(&path, b"new");
        let new_file = check_destination(&dir.path().join("new")).map_err(|e| e.to_string());
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o755)).unwrap();
        checked.unwrap();
        result.unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        let error = new_file.unwrap_err();
        assert!(error.ends_with(": directory is not writable"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "requires root"]
    fn as_root_results_keep_file_or_directory_ownership() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt, chown, symlink};
        assert!(is_root(), "run this test as root");
        let dir = tempfile::tempdir().unwrap();
        let owner = |p: &Path| {
            let meta = p.metadata().unwrap();
            (meta.uid(), meta.gid())
        };
        let result = dir.path().join("result.json");
        atomic_write(&result, b"first").unwrap();
        assert_eq!(owner(&result), owner(dir.path()));

        let link = dir.path().join("link");
        symlink("result.json", &link).unwrap();
        chown(&result, Some(65534), Some(65533)).unwrap();
        fs::set_permissions(&result, fs::Permissions::from_mode(0o640)).unwrap();
        for dest in [&result, &link] {
            atomic_write(dest, b"second").unwrap();
            assert_eq!(owner(&result), (65534, 65533));
            assert_eq!(result.metadata().unwrap().mode() & 0o7777, 0o640);
        }
        fs::set_permissions(&result, fs::Permissions::from_mode(0o6750)).unwrap();
        atomic_write(&result, b"second").unwrap();
        assert_eq!(result.metadata().unwrap().mode() & 0o7777, 0o750);
        assert_eq!(owner(&result), (65534, 65533));
        assert!(link.is_symlink());
        assert_eq!(fs::read(&result).unwrap(), b"second");
    }

    #[test]
    fn errors_name_the_destination_and_plain_cause() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("nodir").join("x.json");
        for result in [check_destination(&missing), atomic_write(&missing, b"new")] {
            let error = format!("{:#}", result.unwrap_err());
            assert_eq!(
                error,
                format!(
                    "Cannot save to {}: directory does not exist",
                    missing.display()
                )
            );
        }
        for result in [
            check_destination(dir.path()),
            atomic_write(dir.path(), b"new"),
        ] {
            let error = format!("{:#}", result.unwrap_err());
            assert!(error.ends_with(": is a directory"), "{error}");
        }
        assert!(!dir.path().join("nodir").exists());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn check_destination_creates_and_truncates_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let existing = dir.path().join("existing");
        fs::write(&existing, b"previous").unwrap();
        check_destination(&existing).unwrap();
        check_destination(&dir.path().join("new")).unwrap();
        assert_eq!(fs::read(&existing).unwrap(), b"previous");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);

        let mut readonly = existing.metadata().unwrap().permissions();
        readonly.set_readonly(true);
        fs::set_permissions(&existing, readonly).unwrap();
        let error = check_destination(&existing).unwrap_err().to_string();
        assert!(error.ends_with(": file is not writable"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn check_destination_skips_special_files() {
        // Opening a FIFO for writing with no reader would block.
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("fifo");
        let c_path =
            std::ffi::CString::new(std::os::unix::ffi::OsStrExt::as_bytes(fifo.as_os_str()))
                .unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
        check_destination(&fifo).unwrap();
        check_destination(Path::new("/dev/null")).unwrap();
    }

    #[test]
    fn check_destination_rejects_empty_and_trailing_slash_paths() {
        assert!(check_destination(Path::new("")).is_err());
        let dir = tempfile::tempdir().unwrap();
        let trailing = format!("{}/newdir/", dir.path().display());
        let err = check_destination(Path::new(&trailing))
            .unwrap_err()
            .to_string();
        assert!(err.ends_with(": is a directory"), "{err}");
    }
}

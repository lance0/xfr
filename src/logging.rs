//! Daily UTC log rotation for the non-blocking tracing writer.
use std::fs::File;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use jiff::Timestamp;

pub struct DailyLog {
    prefix: PathBuf,
    day: i64,
    file: File,
}

impl DailyLog {
    pub fn open(prefix: &Path) -> Result<Self> {
        Self::open_at(prefix, Timestamp::now())
    }

    fn open_at(prefix: &Path, now: Timestamp) -> Result<Self> {
        let file = open_dated(prefix, now)?;
        Ok(Self {
            prefix: prefix.to_owned(),
            day: now.as_second().div_euclid(86400),
            file,
        })
    }

    fn write_at(&mut self, now: Timestamp, buf: &[u8]) -> io::Result<usize> {
        let day = now.as_second().div_euclid(86400);
        if self.day != day {
            match open_dated(&self.prefix, now) {
                Ok(file) => self.file = file,
                // Keep recording to the previous file if a rollover fails, and
                // note the failure there: stderr would draw over the TUI.
                Err(error) => {
                    let _ = writeln!(self.file, "Warning: log rotation failed: {error:#}");
                }
            }
            self.day = day;
        }
        self.file.write(buf)
    }
}

impl Write for DailyLog {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.write_at(Timestamp::now(), buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

fn open_dated(prefix: &Path, now: Timestamp) -> Result<File> {
    let date = now.to_zoned_datetime(jiff::tz::TimeZone::UTC).date();
    let mut name = prefix
        .file_name()
        .unwrap_or_else(|| "xfr.log".as_ref())
        .to_os_string();
    name.push(format!(".{date}"));
    let path = prefix.parent().unwrap_or(Path::new(".")).join(name);
    crate::persistence::create_parent_dir(&path)?;
    open_append(&path).with_context(|| format!("cannot open log file {}", path.display()))
}

#[cfg(not(unix))]
fn open_append(path: &Path) -> io::Result<File> {
    File::options().append(true).create(true).open(path)
}

#[cfg(unix)]
fn open_append(path: &Path) -> io::Result<File> {
    use rustix::fs::{Mode, OFlags, open, openat, readlinkat};
    use rustix::io::Errno;
    use std::borrow::Cow;
    use std::os::unix::ffi::OsStrExt;

    if !crate::persistence::is_root() {
        return File::options().append(true).create(true).open(path);
    }
    let mut path = Cow::Borrowed(path);
    let flags = OFlags::APPEND | OFlags::WRONLY | OFlags::CLOEXEC;
    for _ in 0..40 {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let name = path
            .file_name()
            .filter(|name| {
                path.as_os_str().as_bytes().rsplit(|b| *b == b'/').next() == Some(name.as_bytes())
            })
            .ok_or(io::ErrorKind::InvalidInput)?;
        let dir = File::from(open(
            parent,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )?);
        match openat(&dir, name, flags, Mode::empty()) {
            Ok(file) => return Ok(File::from(file)),
            Err(Errno::NOENT) => {}
            Err(error) => return Err(error.into()),
        }
        match crate::persistence::create_owned_at(
            &dir,
            name,
            flags,
            Mode::from_bits_truncate(0o666),
        ) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            result => return result,
        }
        // Handle a dangling symlink in its target directory, or retry a race
        // with another writer creating the same day's log.
        match readlinkat(&dir, name, Vec::new()) {
            Ok(target) => {
                path = Cow::Owned(parent.join(std::ffi::OsStr::from_bytes(target.to_bytes())))
            }
            Err(Errno::NOENT | Errno::INVAL) => {}
            Err(error) => return Err(error.into()),
        }
    }
    Err(io::Error::from_raw_os_error(libc::ELOOP))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn record_two_days(dir: &Path) {
        let prefix = dir.join("run.log");
        let before = "2026-12-31T23:59:59Z".parse().unwrap();
        let after = "2027-01-01T00:00:00Z".parse().unwrap();
        let mut writer = DailyLog::open_at(&prefix, before).unwrap();
        assert_eq!(writer.write_at(before, b"first").unwrap(), 5);
        drop(writer);
        let mut writer = DailyLog::open_at(&prefix, before).unwrap();
        assert_eq!(writer.write_at(before, b" again").unwrap(), 6);
        assert_eq!(writer.write_at(after, b"next").unwrap(), 4);
        assert_eq!(
            fs::read(dir.join("run.log.2026-12-31")).unwrap(),
            b"first again"
        );
        assert_eq!(fs::read(dir.join("run.log.2027-01-01")).unwrap(), b"next");
    }

    #[test]
    fn appends_and_rotates_at_utc_midnight() {
        let tmp = tempfile::tempdir().unwrap();
        record_two_days(&tmp.path().join("logs"));
    }

    #[test]
    fn failed_rollover_keeps_writing_to_previous_file() {
        let tmp = tempfile::tempdir().unwrap();
        let prefix = tmp.path().join("run.log");
        // A directory at the next day's path makes the rollover open fail.
        fs::create_dir(tmp.path().join("run.log.2027-01-01")).unwrap();
        let before = "2026-12-31T23:59:59Z".parse().unwrap();
        let after = "2027-01-01T00:00:00Z".parse().unwrap();
        let mut writer = DailyLog::open_at(&prefix, before).unwrap();
        assert_eq!(writer.write_at(before, b"first").unwrap(), 5);
        assert_eq!(writer.write_at(after, b" next").unwrap(), 5);
        let previous = fs::read_to_string(tmp.path().join("run.log.2026-12-31")).unwrap();
        assert!(previous.starts_with("first"), "{previous:?}");
        assert!(previous.ends_with(" next"), "{previous:?}");
        assert!(
            previous["first".len()..previous.len() - " next".len()].contains("log rotation failed"),
            "{previous:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "requires root"]
    fn as_root_log_rotation_preserves_directory_ownership() {
        use std::os::unix::fs::{MetadataExt, chown};
        assert!(crate::persistence::is_root());
        let home = tempfile::tempdir().unwrap();
        chown(home.path(), Some(65534), Some(65533)).unwrap();
        let logs = home.path().join("logs");
        record_two_days(&logs);
        for path in [
            &logs,
            &logs.join("run.log.2026-12-31"),
            &logs.join("run.log.2027-01-01"),
        ] {
            let m = fs::metadata(path).unwrap();
            assert_eq!((m.uid(), m.gid()), (65534, 65533));
        }
    }
}

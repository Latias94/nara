use super::{PanicReport, prefix};
use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::Mutex,
};

pub(super) fn write_crash(dir: &Path, report: &PanicReport) -> io::Result<()> {
    const LIMIT: usize = 64 * 1024;
    struct Bounded(String);
    impl std::fmt::Write for Bounded {
        fn write_str(&mut self, text: &str) -> std::fmt::Result {
            let part = prefix(text, LIMIT.saturating_sub(self.0.len()));
            self.0.push_str(part);
            if part.len() == text.len() {
                Ok(())
            } else {
                Err(std::fmt::Error)
            }
        }
    }
    let mut output = Bounded(String::new());
    let _ = std::fmt::write(&mut output, format_args!("{report}"));
    #[cfg(any(unix, windows))]
    crate::vfs::reject_link_components(&dir.join("crash.log"))?;
    fs::create_dir_all(dir)?;
    let path = dir.join("crash.log");
    #[cfg(any(unix, windows))]
    return crate::vfs::write_atomic(&path, output.0.as_bytes());
    #[cfg(not(any(unix, windows)))]
    fs::write(path, output.0)
}

/// Single writer for a log family in a trusted directory. Share the sink across
/// threads. Rotation uses same-directory renames, oldest first, with up to 64 backups.
#[derive(Debug)]
pub struct RollingFileLogSink {
    directory: PathBuf,
    filename: String,
    max_file_bytes: u64,
    backups: usize,
    lock: Mutex<()>,
}

impl RollingFileLogSink {
    pub fn new(
        directory: impl AsRef<Path>,
        filename: impl Into<String>,
        max_file_bytes: u64,
        max_rotated_files: usize,
    ) -> io::Result<Self> {
        let filename = filename.into();
        if !crate::vfs::is_portable_component(&filename) || max_file_bytes == 0 {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        #[cfg(any(unix, windows))]
        crate::vfs::reject_link_components(directory.as_ref())?;
        fs::create_dir_all(directory.as_ref())?;
        Ok(Self {
            #[cfg(any(unix, windows))]
            directory: crate::fs::CanonicalPath::resolve_existing(directory.as_ref())?
                .into_path_buf(),
            #[cfg(not(any(unix, windows)))]
            directory: std::path::absolute(directory)?,
            filename,
            max_file_bytes,
            backups: max_rotated_files.min(64),
            lock: Mutex::new(()),
        })
    }

    fn path(&self, index: usize) -> PathBuf {
        if index == 0 {
            self.directory.join(&self.filename)
        } else {
            self.directory.join(format!("{}.{index}", self.filename))
        }
    }

    fn length(path: &Path) -> io::Result<Option<u64>> {
        match fs::symlink_metadata(path) {
            Ok(meta) => {
                #[cfg(any(unix, windows))]
                if crate::fs::is_link(&meta) {
                    return Err(io::ErrorKind::InvalidInput.into());
                }
                if !meta.is_file() {
                    return Err(io::ErrorKind::InvalidInput.into());
                }
                Ok(Some(meta.len()))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn rotate(&self) -> io::Result<()> {
        if self.backups == 0 {
            return fs::remove_file(self.path(0));
        }
        for i in (0..self.backups).rev() {
            let source = self.path(i);
            if Self::length(&source)?.is_some() {
                let dest = self.path(i + 1);
                Self::length(&dest)?;
                fs::rename(source, dest)?;
            }
        }
        Ok(())
    }

    /// Appends one line, replacing embedded line breaks and truncating at a UTF-8
    /// boundary if a single line would exceed the entire file budget including LF.
    pub fn write_line(&self, message: &str) -> io::Result<()> {
        let limit = usize::try_from(self.max_file_bytes - 1).unwrap_or(usize::MAX);
        let mut line = prefix(message, limit).replace(['\r', '\n'], " ");
        line.push('\n');
        // The mutex serializes writers only. Every attempt revalidates the
        // files from disk, including after an interrupted rotation.
        let _guard = self.lock.lock().unwrap_or_else(|error| {
            self.lock.clear_poison();
            error.into_inner()
        });
        let path = self.path(0);
        #[cfg(any(unix, windows))]
        crate::vfs::reject_link_components(&self.directory)?;
        let len = Self::length(&path)?;
        let rotate = len.is_some_and(|n| n > self.max_file_bytes - line.len() as u64);
        if rotate {
            self.rotate()?;
        }
        #[cfg(all(feature = "native-fs", any(unix, windows)))]
        let mut options = crate::fs::open_nofollow_options();
        #[cfg(not(all(feature = "native-fs", any(unix, windows))))]
        let mut options = fs::OpenOptions::new();
        options
            .append(true)
            .create_new(rotate || len.is_none())
            .open(path)?
            .write_all(line.as_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rotation_overwrites_oldest_and_recovers_poison() {
        let tmp = tempfile::tempdir().unwrap();
        let sink = RollingFileLogSink::new(tmp.path(), "app.log", 6, 2).unwrap();
        let _ = std::panic::catch_unwind(|| {
            let _guard = sink.lock.lock().unwrap();
            panic!("poison");
        });
        for text in ["aa", "bb", "cc", "dd", "ee", "ff", "🦀🦀"] {
            sink.write_line(text).unwrap();
        }
        for (i, expected) in ["🦀\n", "ee\nff\n", "cc\ndd\n"].into_iter().enumerate() {
            let text = fs::read_to_string(sink.path(i)).unwrap();
            assert_eq!(text, expected);
            assert!(text.len() <= 6);
        }
        assert!(!sink.path(3).exists());
        assert!(!sink.lock.is_poisoned());
    }

    #[test]
    fn validates_filenames_and_supports_zero_retention() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(RollingFileLogSink::new(tmp.path(), "../bad", 10, 1).is_err());
        assert!(RollingFileLogSink::new(tmp.path(), "bad", 0, 1).is_err());
        let sink = RollingFileLogSink::new(tmp.path(), "app.log", 4, 0).unwrap();
        sink.write_line("one").unwrap();
        sink.write_line("a\nb").unwrap();
        assert_eq!(fs::read(sink.path(0)).unwrap(), b"a b\n");
        assert!(!sink.path(1).exists());
    }
}

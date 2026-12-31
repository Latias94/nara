use std::{
    fs::{self, File},
    io,
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
};

struct Staging {
    path: PathBuf,
    published: bool,
}

impl Drop for Staging {
    fn drop(&mut self) {
        if !self.published {
            let _ = fs::remove_file(&self.path);
        }
    }
}

pub(super) fn publish(
    target: &Path,
    write: impl FnOnce(&File) -> io::Result<()>,
    sync: impl FnOnce(&File) -> io::Result<()>,
    rename: impl FnOnce(&Path, &Path) -> io::Result<()>,
) -> io::Result<()> {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    for _ in 0..64 {
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = target.with_file_name(format!(".nara-trace-{}-{id}.tmp", std::process::id()));
        if path == target {
            continue;
        }
        let mut options = File::options();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let file = match options.open(&path) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        };
        let mut stage = Staging {
            path,
            published: false,
        };
        let result = write(&file).and_then(|()| {
            #[cfg(unix)]
            match fs::metadata(target) {
                Ok(meta) => file.set_permissions(meta.permissions())?,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
            sync(&file)
        });
        drop(file);
        result?;
        rename(&stage.path, target)?;
        stage.published = true;
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "trace staging names exhausted",
    ))
}

#[cfg(test)]
mod tests {
    use super::super::{ChromeTraceRecorder, TraceValue, lock};
    use super::*;
    use io::{ErrorKind, Write};

    #[cfg(unix)]
    #[test]
    fn trace_staging_is_private_and_replacement_preserves_mode() {
        use std::os::unix::fs::PermissionsExt;
        let path = std::env::temp_dir().join(format!("nara-mode-{}", std::process::id()));
        for mode in [None, Some(0o600), Some(0o640)] {
            if let Some(mode) = mode {
                fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
            }
            publish(
                &path,
                |file| {
                    assert_eq!(file.metadata()?.permissions().mode() & 0o077, 0);
                    Ok(())
                },
                File::sync_all,
                |from, to| fs::rename(from, to),
            )
            .unwrap();
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                mode.unwrap_or(0o600)
            );
        }
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn bounded_ring_retains_only_latest_events() {
        let empty = ChromeTraceRecorder::new(0);
        empty.record_counter("x", "", 0, &[]);
        assert_eq!(empty.dropped_events(), 1);
        assert!(lock(&empty.0.events).events.is_empty());
        let recorder = ChromeTraceRecorder::new(100_000);
        for i in 0..1_000_000 {
            recorder.record_counter("x", "", i, &[]);
        }
        assert_eq!(recorder.dropped_events(), 900_000);
        assert_eq!(lock(&recorder.0.events).events.len(), 100_000);
        let json = recorder.to_chrome_trace_json().unwrap();
        assert!(json.contains(r#""ts":900000"#));
        assert!(!json.contains(r#""ts":899999"#));
    }

    struct FaultWriter<'a> {
        file: &'a File,
        remaining: usize,
        fault: ErrorKind,
        interrupted: bool,
    }
    impl Write for FaultWriter<'_> {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if !std::mem::replace(&mut self.interrupted, true) {
                return Err(ErrorKind::Interrupted.into());
            }
            if self.remaining == 0 && self.fault == ErrorKind::StorageFull {
                return Err(self.fault.into());
            }
            let n = self
                .file
                .write(&bytes[..bytes.len().min(17).min(self.remaining)])?;
            self.remaining -= n;
            Ok(n)
        }
        fn flush(&mut self) -> io::Result<()> {
            if self.fault == ErrorKind::BrokenPipe {
                return Err(self.fault.into());
            }
            self.file.flush()
        }
    }

    #[test]
    fn atomic_publication_is_all_or_nothing() {
        let dir = std::env::temp_dir().join(format!("nara-export-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("trace.json");
        fs::write(&path, b"previous").unwrap();
        let unchanged = || {
            assert_eq!(fs::read(&path).unwrap(), b"previous");
            assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        };
        let text = "xyz".repeat(5000);
        let trace = |limit| {
            let recorder = ChromeTraceRecorder::with_limits(1, limit);
            recorder.record_counter("large", "test", 1, &[("text", TraceValue::Text(&text))]);
            recorder
        };
        let json = trace(usize::MAX).to_chrome_trace_json().unwrap();
        for limit in [0, 128, json.len() - 1] {
            let recorder = trace(limit);
            assert_eq!(
                recorder.write_chrome_trace_json(&path).unwrap_err().kind(),
                ErrorKind::FileTooLarge
            );
            assert_eq!(
                recorder.to_chrome_trace_json().unwrap_err().kind(),
                ErrorKind::FileTooLarge
            );
            unchanged();
        }
        let recorder = trace(json.len());
        let snapshot = lock(&recorder.0.events).clone();
        for fault in [
            ErrorKind::StorageFull,
            ErrorKind::WriteZero,
            ErrorKind::BrokenPipe,
            ErrorKind::Other,
            ErrorKind::PermissionDenied,
        ] {
            let result = publish(
                &path,
                |file| {
                    let remaining =
                        if matches!(fault, ErrorKind::StorageFull | ErrorKind::WriteZero) {
                            101
                        } else {
                            usize::MAX
                        };
                    snapshot.write_json(
                        io::BufWriter::new(FaultWriter {
                            file,
                            remaining,
                            fault,
                            interrupted: false,
                        }),
                        json.len(),
                    )
                },
                |file| {
                    if fault == ErrorKind::Other {
                        Err(fault.into())
                    } else {
                        file.sync_all()
                    }
                },
                |from, to| {
                    if fault == ErrorKind::PermissionDenied {
                        Err(fault.into())
                    } else {
                        fs::rename(from, to)
                    }
                },
            );
            assert_eq!(result.unwrap_err().kind(), fault);
            unchanged();
        }
        recorder.write_chrome_trace_json(&path).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), json);
        fs::remove_file(path).unwrap();
        fs::remove_dir(dir).unwrap();
    }
}

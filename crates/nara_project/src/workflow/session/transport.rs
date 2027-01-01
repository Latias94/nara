use super::*;
use crate::bounded_json::BoundedJson;
use std::io::{BufReader, Read};

const REBUILD_REPLY_LIMIT: usize = 64 * 1024 * 1024;

pub(super) fn reply_limit(action: &str) -> usize {
    if action == "rebuild" {
        REBUILD_REPLY_LIMIT
    } else {
        REPLY_LIMIT
    }
}

pub(super) fn encode(value: &Value, limit: usize) -> io::Result<Vec<u8>> {
    let encoded = BoundedJson::encode(value, limit)?;
    if !encoded.fits() {
        return Err(io::ErrorKind::FileTooLarge.into());
    }
    Ok(encoded.bytes)
}

pub(super) fn summary(message: &str) -> String {
    const MAX_BYTES: usize = 512;
    if message.len() <= MAX_BYTES {
        message.to_owned()
    } else {
        format!(
            "{}…",
            &message[..message.floor_char_boundary(MAX_BYTES - "…".len())]
        )
    }
}

pub(super) fn publish_reply(path: &Path, reply: &mut Value, limit: usize) -> io::Result<()> {
    match encode(reply, limit) {
        Ok(bytes) => write_json(path, &bytes),
        Err(e) if e.kind() == io::ErrorKind::FileTooLarge => {
            // Keep only bounded transport identity and execution metadata. Runtime
            // error codes may themselves be large, including after JSON escaping.
            let mut fallback = json!({
                "nonce": reply["nonce"], "session_epoch": reply["session_epoch"],
                "error": summary(reply["error"].as_str().unwrap_or("Session reply exceeded the byte limit.")),
                "error_code": reply["error_code"].as_str().unwrap_or("nara.session.reply_too_large"),
                "ok": false,
            });
            for key in ["execution", "outcome_unknown", "tool"] {
                if let Some(value) = reply.get(key) {
                    fallback[key] = value.clone();
                }
            }
            if !BoundedJson::encode(&fallback, limit)?.fits() {
                fallback["error_code"] = "nara.session.reply_too_large".into();
            }
            *reply = fallback;
            publish_json(path, reply, limit)
        }
        Err(e) => Err(e),
    }
}

pub(super) fn publish_json(path: &Path, value: &Value, limit: usize) -> io::Result<()> {
    let bytes = encode(value, limit)?;
    write_json(path, &bytes)
}

fn write_json(path: &Path, bytes: &[u8]) -> io::Result<()> {
    for _ in 0..5 {
        match nara_core::vfs::write_atomic(path, bytes) {
            Ok(()) => return Ok(()),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::PermissionDenied
                        | io::ErrorKind::ResourceBusy
                        | io::ErrorKind::Interrupted
                ) =>
            {
                thread::sleep(Duration::from_millis(20))
            }
            Err(e) => return Err(e),
        }
    }
    nara_core::vfs::write_atomic(path, bytes)
}

pub(super) struct Inbox<'a> {
    pub dir: &'a SafeDir,
    pub path: &'a Path,
    pub spool: &'a EventSpool,
}

impl Inbox<'_> {
    // Compete atomically with withdrawal. Reading and then unlinking the shared
    // name could consume the next client's request after a timeout.
    pub fn claim(&self) -> io::Result<Option<(Value, String)>> {
        let claimed = self.path.with_extension("claimed");
        match fs::rename(self.path, &claimed) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        }
        let name = claimed
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or(io::ErrorKind::InvalidInput)?;
        let bytes = self
            .dir
            .open_file(name)
            .and_then(|mut file| nara_core::vfs::read_bounded(&mut file, CONTROL_LIMIT));
        if let Err(error) = fs::remove_file(claimed)
            && error.kind() != io::ErrorKind::NotFound
            && (bytes.is_ok()
                || bytes
                    .as_ref()
                    .is_err_and(|e| e.kind() == io::ErrorKind::FileTooLarge))
        {
            return Err(error);
        }
        // Only a valid nonce identifies a client. Report malformed requests
        // locally and keep serving without publishing an uncorrelated reply.
        let message = match bytes {
            Err(e) if e.kind() == io::ErrorKind::FileTooLarge => {
                "Session request exceeded byte limit"
            }
            Err(e) => return Err(e),
            Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
                Ok(data) => {
                    if let Some(nonce) = data["nonce"]
                        .as_str()
                        .filter(|s| !s.is_empty() && s.len() <= 128)
                    {
                        let nonce = nonce.to_owned();
                        return Ok(Some((data, nonce)));
                    }
                    "Invalid session request nonce"
                }
                Err(_) => "Malformed session request JSON",
            },
        };
        self.spool.push(
            EventChannel::Lifecycle,
            EventLevel::Warning,
            &EventStamp::default(),
            Some("nara.session.invalid_request".into()),
            message,
            None,
        );
        Ok(None)
    }
}

#[test]
#[cfg(unix)]
fn claim_preserves_open_error_when_cleanup_also_fails() {
    let root = tempfile::tempdir().unwrap();
    let path = root
        .path()
        .join(ProjectWorkspaceLayout::SESSION_REQUEST_FILE);
    fs::create_dir(&path).unwrap();
    let dir = SafeDir::open_canonical_root(root.path()).unwrap();
    let spool = EventSpool::in_memory(1);
    let inbox = Inbox {
        dir: &dir,
        path: &path,
        spool: &spool,
    };
    // SafeDir rejects a directory as invalid input. Unlinking it would report IsADirectory.
    assert_eq!(
        inbox.claim().unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
}

#[test]
fn invalid_requests_are_consumed_and_reported_without_a_reply() {
    let root = tempfile::tempdir().unwrap();
    let path = root
        .path()
        .join(ProjectWorkspaceLayout::SESSION_REQUEST_FILE);
    let dir = SafeDir::open_canonical_root(root.path()).unwrap();
    let spool = EventSpool::in_memory(8);
    let inbox = Inbox {
        dir: &dir,
        path: &path,
        spool: &spool,
    };
    for bytes in [b"{".to_vec(), b"{}".to_vec(), vec![b'x'; CONTROL_LIMIT + 1]] {
        fs::write(&path, bytes).unwrap();
        assert!(inbox.claim().unwrap().is_none());
        assert!(!path.exists());
    }
    assert_eq!(spool.query(0, 8, None, None).events.len(), 3);
    assert!(
        !root
            .path()
            .join(ProjectWorkspaceLayout::SESSION_REPLY_FILE)
            .exists()
    );
}

// The previous rebuild can have a much larger reply than the current call.
// Skip its payload without allocating a Value for it. Cache only the identity of
// the opened file; each supervisor reply is published via atomic replacement.
#[derive(Default)]
pub(super) struct ReplyReader {
    stale: Option<nara_core::fs::FileIdentity>,
}
impl ReplyReader {
    pub fn read(
        &mut self,
        dir: &SafeDir,
        limit: usize,
        nonce: &str,
        epoch: &str,
    ) -> io::Result<Option<Vec<u8>>> {
        let mut file = match dir.open_file(ProjectWorkspaceLayout::SESSION_REPLY_FILE) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        if file.metadata()?.len() > limit as u64 {
            #[derive(serde::Deserialize)]
            struct Identity {
                nonce: String,
                session_epoch: String,
            }
            let id = nara_core::fs::FileIdentity::of(&file)?;
            if self.stale == Some(id) {
                return Ok(None);
            }
            let reader = BufReader::new(file.take(REBUILD_REPLY_LIMIT as u64 + 1));
            let identity: Identity = serde_json::from_reader(reader)?;
            if identity.nonce != nonce || identity.session_epoch != epoch {
                self.stale = Some(id);
                return Ok(None);
            }
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        nara_core::vfs::read_bounded(&mut file, limit).map(Some)
    }
}

#[test]
fn stale_rebuild_reply_does_not_poison_smaller_control_request() {
    let root = tempfile::tempdir().unwrap();
    let dir = SafeDir::open_canonical_root(root.path()).unwrap();
    let path = root.path().join(ProjectWorkspaceLayout::SESSION_REPLY_FILE);
    let reply =
        json!({"nonce":"previous","session_epoch":"session","result":"x".repeat(REPLY_LIMIT)});
    assert_eq!(
        publish_json(&path, &reply, REPLY_LIMIT).unwrap_err().kind(),
        io::ErrorKind::FileTooLarge
    );
    assert!(!path.exists());
    publish_json(&path, &reply, REBUILD_REPLY_LIMIT).unwrap();
    let mut reader = ReplyReader::default();
    assert!(
        reader
            .read(&dir, REPLY_LIMIT, "current", "session")
            .unwrap()
            .is_none()
    );
    publish_json(
        &path,
        &json!({"nonce":"current","session_epoch":"session"}),
        REPLY_LIMIT,
    )
    .unwrap();
    assert!(
        reader
            .read(&dir, REPLY_LIMIT, "current", "session")
            .unwrap()
            .is_some()
    );
}

#[test]
fn oversized_replies_keep_correlation_and_execution() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("reply.json");
    for code in ["nara.patch.rejected".to_owned(), "x".repeat(REPLY_LIMIT)] {
        let mut reply = json!({"nonce":"n", "session_epoch":"e", "execution": Execution::known(true),
            "outcome_unknown":false, "error_code":code, "error":"🦀\n".repeat(REPLY_LIMIT / 4)});
        publish_reply(&path, &mut reply, REPLY_LIMIT).unwrap();
        let bytes = fs::read(&path).unwrap();
        assert!(bytes.len() <= REPLY_LIMIT);
        assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap(), reply);
        assert_eq!(reply["nonce"], "n");
        assert_eq!(reply["session_epoch"], "e");
        assert_eq!(reply["execution"]["applied"], true);
        assert_eq!(reply["outcome_unknown"], false);
        assert_eq!(
            reply["error_code"],
            if code.len() >= REPLY_LIMIT {
                "nara.session.reply_too_large"
            } else {
                &code
            }
        );
        assert!(reply["error"].as_str().unwrap().ends_with('…'));
    }
}

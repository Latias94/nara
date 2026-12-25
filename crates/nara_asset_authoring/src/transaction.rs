//! Crash-recoverable authoring transactions confined to one project root.
use nara_core::{
    fs::{
        CanonicalPath, FileAccess, SafeDir, is_link_at,
        journal::{hash_file, optional_not_found, remove_empty_directory},
    },
    vfs::{VfsPath, read_bounded},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    fs::File,
    io::{self, Seek as _, Write as _},
    path::Path,
};

/// One mutation in an authoring transaction. Paths are project-relative and use '/'.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TxOp {
    WriteFile {
        rel_path: String,
        bytes: Vec<u8>,
        overwrite: bool,
    },
    DeleteFile {
        rel_path: String,
    },
    MoveFile {
        from_rel_path: String,
        to_rel_path: String,
        overwrite: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum TxPhase {
    Prepared,
    Committing,
    Committed,
}

#[derive(Debug, thiserror::Error)]
pub enum TxError {
    #[error("authoring transaction I/O failed: {0}")]
    Io(#[from] io::Error),
    #[error("invalid transaction path '{path}': {reason}")]
    InvalidPath { path: String, reason: &'static str },
    #[error("transaction conflict: {0}")]
    Conflict(String),
    #[error("transaction pre-commit hook rejected the affected paths: {0}")]
    Hook(String),
    #[error("transaction journal is invalid: {0}")]
    InvalidJournal(String),
    #[error(
        "transaction {id} committed but cleanup failed, run recovery before continuing: {source}"
    )]
    CommittedCleanup {
        id: String,
        #[source]
        source: Box<TxError>,
    },
    #[error("transaction rollback failed after {operation}: {source}")]
    Rollback {
        operation: String,
        #[source]
        source: Box<TxError>,
    },
    #[cfg(test)]
    #[error("fault injected at {0:?}")]
    InjectedFault(String),
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TxReport {
    pub transaction_id: String,
    pub affected_paths: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TxRecoveryReport {
    pub recovered: usize,
    pub rolled_forward: usize,
    pub rolled_back: usize,
    pub cleaned_orphans: usize,
}

pub type TxPreCommitHook<'a> = dyn FnMut(&[String]) -> Result<(), TxError> + 'a;

/// The hook must hold any external editor lease until commit returns. Readers that need
/// an isolated snapshot must coordinate with the writer. Each individual publish is atomic.
pub struct AuthoringTransaction {
    path: CanonicalPath,
    root: SafeDir,
    ops: Vec<TxOp>,
    guards: Vec<(String, Option<Digest>)>,
}

type Digest = [u8; 32];
const MAX_JOURNAL: usize = 16 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
struct Journal {
    phase: TxPhase,
    entries: Vec<Entry>,
}

#[derive(Serialize, Deserialize)]
struct Entry {
    path: String,
    before: Option<Digest>,
    after: Option<Digest>,
}

impl AuthoringTransaction {
    pub fn new(project_root: &Path) -> Result<Self, TxError> {
        let path = CanonicalPath::resolve_existing(project_root)?;
        let root = SafeDir::open_root(&path)?;
        Ok(Self {
            path,
            root,
            ops: vec![],
            guards: vec![],
        })
    }
    pub fn push(&mut self, op: TxOp) {
        self.ops.push(op);
    }
    #[must_use]
    pub fn with_op(mut self, op: TxOp) -> Self {
        self.push(op);
        self
    }

    /// Bind derived edits to the observed inputs. None requires the path to remain absent.
    pub fn expect_digest(&mut self, path: &str, expected: Option<Digest>) {
        self.guards.push((path.into(), expected));
    }

    /// Open a regular input without following links in any component.
    pub fn open_input(&self, path: &str) -> Result<Option<File>, TxError> {
        validate(path)?;
        Ok(optional_not_found(open(&self.root, path))?)
    }

    fn verify_inputs(&self) -> Result<(), TxError> {
        for (path, expected) in &self.guards {
            validate(path)?;
            if digest(&self.root, path)? != *expected {
                return Err(changed(path));
            }
        }
        Ok(())
    }

    fn plan(&self) -> Result<Journal, TxError> {
        let mut entries = Vec::new();
        let mut paths = BTreeSet::new();
        let mut observe = |path: &str, overwrite: bool| -> Result<_, TxError> {
            reserve(&mut paths, path)?;
            let prior = digest(&self.root, path)?;
            if !overwrite && prior.is_some() {
                return Err(TxError::Conflict(format!("'{path}' already exists")));
            }
            Ok(Entry {
                path: path.into(),
                before: prior,
                after: None,
            })
        };
        for op in &self.ops {
            match op {
                TxOp::WriteFile {
                    rel_path,
                    bytes,
                    overwrite,
                } => {
                    let mut entry = observe(rel_path, *overwrite)?;
                    entry.after = Some(blake3::hash(bytes).into());
                    entries.push(entry);
                }
                TxOp::DeleteFile { rel_path } => {
                    let entry = observe(rel_path, true)?;
                    entry.before.ok_or_else(|| changed(rel_path))?;
                    entries.push(entry);
                }
                TxOp::MoveFile {
                    from_rel_path,
                    to_rel_path,
                    overwrite,
                } => {
                    let source = observe(from_rel_path, true)?;
                    let mut dest = observe(to_rel_path, *overwrite)?;
                    dest.after = Some(source.before.ok_or_else(|| changed(from_rel_path))?);
                    // Publish the new name before retiring the old one.
                    entries.extend([dest, source]);
                }
            }
        }
        self.verify_inputs()?;
        Ok(Journal {
            phase: TxPhase::Prepared,
            entries,
        })
    }

    pub fn preflight(&self, hook: &mut TxPreCommitHook<'_>) -> Result<Vec<String>, TxError> {
        let paths = self.plan()?.paths();
        if !paths.is_empty() {
            if let Some(mut tx) =
                optional_not_found(self.root.open_dir(".nara").and_then(|d| d.open_dir("tx")))?
            {
                check_pending(&mut tx)?;
            }
            hook(&paths)?;
        }
        Ok(paths)
    }
    pub fn commit(self) -> Result<TxReport, TxError> {
        self.commit_with_hook(&mut |_| Ok(()))
    }
    pub fn commit_with_hook(self, hook: &mut TxPreCommitHook<'_>) -> Result<TxReport, TxError> {
        let mut journal = self.plan()?;
        let affected_paths = journal.paths();
        if affected_paths.is_empty() {
            return Ok(TxReport::default());
        }
        hook(&affected_paths)?;
        let state = self.root.ensure_durable_dir(".nara")?;
        let _lock = lock(&state)?;
        let mut tx = state.ensure_durable_dir("tx")?;
        check_pending(&mut tx)?;
        self.verify_inputs()?;
        journal.verify(&self.root, false)?;
        let id = nara_core::identity::try_uuid_v7()?.to_string();
        let dir = tx.ensure_durable_dir(&format!("{id}.backups"))?;
        let mut applied = 0;
        let result = (|| {
            for (i, entry) in journal.entries.iter().enumerate() {
                if let Some(expected) = entry.before {
                    stage(
                        &dir,
                        &format!("old-{i}"),
                        open(&self.root, &entry.path)?,
                        expected,
                    )?;
                    fault(TxFaultPoint::AfterBackup(i))?;
                }
            }
            let mut i = 0;
            for op in &self.ops {
                let name = format!("new-{i}");
                match op {
                    TxOp::WriteFile { bytes, .. } => {
                        stage(&dir, &name, bytes.as_slice(), journal.entries[i].payload()?)?;
                        fault(TxFaultPoint::AfterPayload(i))?;
                    }
                    TxOp::MoveFile { .. } => {
                        stage(
                            &dir,
                            &name,
                            dir.open_file(&format!("old-{}", i + 1))?,
                            journal.entries[i].payload()?,
                        )?;
                        fault(TxFaultPoint::AfterPayload(i))?;
                        i += 1;
                    }
                    TxOp::DeleteFile { .. } => {}
                }
                i += 1;
            }
            dir.sync_entries()?;
            fault(TxFaultPoint::AfterStage)?;
            journal.save(&tx, &id)?;
            fault(TxFaultPoint::AfterJournalWrite)?;
            self.verify_inputs()?;
            journal.phase = TxPhase::Committing;
            journal.save(&tx, &id)?;
            fault(TxFaultPoint::AfterIntent)?;
            for (i, e) in journal.entries.iter().enumerate() {
                if digest(&self.root, &e.path)? != e.before {
                    return Err(changed(&e.path));
                }
                e.publish(&self.root, &dir, &id, i, false)?;
                applied = i + 1;
                sync_parent(&self.root, &e.path)?;
                fault(TxFaultPoint::DuringApplyAt(i))?;
            }
            journal.verify(&self.root, true)?;
            journal.phase = TxPhase::Committed;
            journal.save(&tx, &id)?;
            fault(TxFaultPoint::BeforeCleanup)
        })();
        if let Err(error) = result {
            #[cfg(test)]
            if matches!(error, TxError::InjectedFault(_)) {
                return Err(error);
            }
            journal
                .restore(&self.root, &dir, &id, applied)
                .map_err(|source| TxError::Rollback {
                    operation: error.to_string(),
                    source: Box::new(source),
                })?;
            cleanup(&self.path, &tx, &id, dir)?;
            return Err(error);
        }
        // Once Committed is durable, never attempt rollback after unlinking any undo data.
        cleanup(&self.path, &tx, &id, dir).map_err(|source| TxError::CommittedCleanup {
            id: id.clone(),
            source: Box::new(source),
        })?;
        Ok(TxReport {
            transaction_id: id,
            affected_paths,
        })
    }
}

fn check_pending(tx: &mut SafeDir) -> Result<(), TxError> {
    if tx
        .read_dir()?
        .iter()
        .any(|e| e.name.to_string_lossy().ends_with(".journal"))
    {
        return Err(TxError::Conflict(
            "recover pending authoring transactions first".into(),
        ));
    }
    Ok(())
}

fn changed(path: &str) -> TxError {
    TxError::Conflict(format!("'{path}' is missing or has changed"))
}
fn invalid(reason: &str) -> TxError {
    TxError::InvalidJournal(reason.into())
}
fn lock(state: &SafeDir) -> io::Result<File> {
    let file = state.lock_file("tx.lock")?;
    file.try_lock()?;
    Ok(file)
}
fn validate(path: &str) -> Result<(), TxError> {
    if VfsPath::new(path).is_err()
        || path
            .split('/')
            .next()
            .is_some_and(|s| s.eq_ignore_ascii_case(".nara"))
        || path
            .split('/')
            .any(|s| s.to_ascii_lowercase().starts_with(".nara-tx-"))
    {
        return Err(TxError::InvalidPath {
            path: path.into(),
            reason: "expected a portable relative path outside transaction storage",
        });
    }
    Ok(())
}
fn reserve(paths: &mut BTreeSet<String>, path: &str) -> Result<(), TxError> {
    validate(path)?;
    let key = path.to_lowercase();
    let prefix = format!("{key}/");
    if key
        .match_indices('/')
        .any(|(i, _)| paths.contains(&key[..i]))
        || paths
            .range(prefix.clone()..)
            .next()
            .is_some_and(|s| s.starts_with(&prefix))
        || !paths.insert(key)
    {
        return Err(TxError::Conflict(format!("overlapping target '{path}'")));
    }
    Ok(())
}

fn parent<'a>(
    root: &SafeDir,
    path: &'a str,
    create: bool,
) -> io::Result<(Option<SafeDir>, &'a str)> {
    let mut child = None;
    let mut rest = path;
    while let Some((part, tail)) = rest.split_once('/') {
        let dir = child.as_ref().unwrap_or(root);
        child = Some(if create {
            dir.ensure_durable_authored_dir(part)?
        } else {
            dir.open_dir(part)?
        });
        rest = tail;
    }
    Ok((child, rest))
}
fn open(root: &SafeDir, path: &str) -> io::Result<File> {
    let (dir, name) = parent(root, path, false)?;
    dir.as_ref().unwrap_or(root).open_file(name)
}
fn sync_parent(root: &SafeDir, path: &str) -> io::Result<()> {
    parent(root, path, false)?
        .0
        .as_ref()
        .unwrap_or(root)
        .sync_entries()
}
fn digest(root: &SafeDir, path: &str) -> io::Result<Option<Digest>> {
    optional_not_found(open(root, path))?
        .map(|mut f| hash_file(&mut f).map(Into::into))
        .transpose()
}
fn remove(dir: &SafeDir, name: &str) -> io::Result<()> {
    if let Some(f) = optional_not_found(dir.open_publish_file(name))? {
        f.remove()?;
    }
    Ok(())
}
fn copy_verified(
    mut input: impl io::Read,
    file: &mut File,
    expected: Digest,
) -> Result<(), TxError> {
    io::copy(&mut input, file)?;
    file.sync_all()?;
    file.rewind()?;
    if hash_file(file)?.as_bytes() != &expected {
        return Err(invalid("payload checksum mismatch"));
    }
    Ok(())
}
fn stage(dir: &SafeDir, name: &str, input: impl io::Read, expected: Digest) -> Result<(), TxError> {
    let mut file = dir.open_file_with(name, FileAccess::Stage)?;
    copy_verified(input, &mut file, expected)
}
impl Entry {
    fn payload(&self) -> Result<Digest, TxError> {
        self.after.ok_or_else(|| invalid("missing staged payload"))
    }
    fn publish(
        &self,
        root: &SafeDir,
        dir: &SafeDir,
        id: &str,
        i: usize,
        restore: bool,
    ) -> Result<(), TxError> {
        let (desired, prefix) = if restore {
            (self.before, "old")
        } else {
            (self.after, "new")
        };
        let (child, name) = parent(root, &self.path, desired.is_some())?;
        let dest = child.as_ref().unwrap_or(root);
        if let Some(expected) = desired {
            let input = dir.open_file(&format!("{prefix}-{i}"))?;
            let temp = format!(".nara-tx-{id}-{i}");
            let mut file = dest.open_file_with(&temp, FileAccess::PublicStage)?;
            let result = copy_verified(input, &mut file, expected).and_then(|()| {
                fault(TxFaultPoint::BeforePublish(i))?;
                Ok(dest.publish_staging(&file, &temp, name, restore || self.before.is_some())?)
            });
            #[cfg(test)]
            if matches!(result, Err(TxError::InjectedFault(_))) {
                return result;
            }
            if result.is_err() {
                dest.remove_staging(&file, &temp)?;
            }
            result
        } else {
            dest.open_publish_file(name)?.remove()?;
            Ok(())
        }
    }
}

impl Journal {
    fn paths(&self) -> Vec<String> {
        self.entries.iter().map(|e| e.path.clone()).collect()
    }
    fn save(&self, tx: &SafeDir, id: &str) -> Result<(), TxError> {
        let body = ron::to_string(self).map_err(|e| invalid(&e.to_string()))?;
        if body.len() + 32 > MAX_JOURNAL {
            return Err(invalid("transaction exceeds journal budget"));
        }
        let mut file = tx.stage_file_with_prefix(".nara-tx-", false)?;
        file.file()
            .write_all(blake3::hash(body.as_bytes()).as_bytes())?;
        file.file().write_all(body.as_bytes())?;
        file.file().sync_all()?;
        fault(TxFaultPoint::BeforeJournalPublish(self.phase))?;
        file.publish(&format!("{id}.journal"), self.phase != TxPhase::Prepared)?;
        tx.sync_entries()?;
        Ok(())
    }
    fn read(tx: &SafeDir, id: &str) -> Result<Self, TxError> {
        let bytes = read_bounded(&mut tx.open_file(&format!("{id}.journal"))?, MAX_JOURNAL)?;
        let (sum, body) = bytes
            .split_at_checked(32)
            .ok_or_else(|| invalid("truncated journal"))?;
        if sum != blake3::hash(body).as_bytes() {
            return Err(invalid("journal checksum mismatch"));
        }
        let journal: Self = ron::de::from_bytes(body).map_err(|e| invalid(&e.to_string()))?;
        let mut paths = BTreeSet::new();
        for e in &journal.entries {
            reserve(&mut paths, &e.path)?;
            if e.before.is_none() && e.after.is_none() {
                return Err(invalid("empty mutation"));
            }
        }
        Ok(journal)
    }
    fn matches(&self, root: &SafeDir, after: bool) -> io::Result<bool> {
        for e in &self.entries {
            if digest(root, &e.path)? != if after { e.after } else { e.before } {
                return Ok(false);
            }
        }
        Ok(true)
    }
    fn verify(&self, root: &SafeDir, after: bool) -> Result<(), TxError> {
        if !self.matches(root, after)? {
            return Err(TxError::Conflict("transaction snapshot changed".into()));
        }
        Ok(())
    }
    fn clean_stages(&self, root: &SafeDir, id: &str) -> io::Result<()> {
        for (i, e) in self.entries.iter().enumerate() {
            if let Some((child, _)) = optional_not_found(parent(root, &e.path, false))? {
                let dir = child.as_ref().unwrap_or(root);
                remove(dir, &format!(".nara-tx-{id}-{i}"))?;
                dir.sync_entries()?;
            }
        }
        Ok(())
    }
    fn restore(
        &self,
        root: &SafeDir,
        dir: &SafeDir,
        id: &str,
        count: usize,
    ) -> Result<(), TxError> {
        // Verify the entire undo set before touching the first file. Keep immutable
        // backups until the journal is durably unlinked so rollback can itself restart.
        let mut changed = Vec::new();
        for (i, e) in self.entries.iter().take(count).enumerate() {
            if digest(root, &e.path)? == e.before {
                continue;
            }
            if e.before.is_some() && digest(dir, &format!("old-{i}"))? != e.before {
                return Err(invalid("missing or corrupt rollback backup"));
            }
            changed.push((i, e));
        }
        for (i, e) in changed.into_iter().rev() {
            e.publish(root, dir, id, i, true)?;
            sync_parent(root, &e.path)?;
            fault(TxFaultPoint::AfterRestore(i))?;
        }
        Ok(())
    }
}

fn cleanup(path: &CanonicalPath, tx: &SafeDir, id: &str, mut dir: SafeDir) -> Result<(), TxError> {
    remove(tx, &format!("{id}.journal"))?;
    tx.sync_entries()?;
    fault(TxFaultPoint::AfterJournalRemoval)?;
    for entry in dir.read_dir()? {
        let name = entry
            .name
            .to_str()
            .ok_or_else(|| invalid("unexpected backup filename"))?;
        if entry.is_dir
            || !name
                .strip_prefix("old-")
                .or_else(|| name.strip_prefix("new-"))
                .is_some_and(|i| i.parse::<usize>().is_ok())
        {
            return Err(invalid("unexpected backup entry"));
        }
        remove(&dir, name)?;
    }
    dir.sync_entries()?;
    drop(dir);
    let name = format!("{id}.backups");
    let full = path.join_portable(".nara/tx").join(&name);
    if is_link_at(&full)? {
        return Err(invalid("linked backup directory"));
    }
    remove_empty_directory(tx, &name, &full)?;
    Ok(())
}

/// Resolve interrupted transactions under the same exclusive lock used by publishers.
pub fn recover_pending_transactions(project_root: &Path) -> Result<TxRecoveryReport, TxError> {
    let project = AuthoringTransaction::new(project_root)?;
    let root = &project.root;
    let mut report = TxRecoveryReport::default();
    let Some(state) = optional_not_found(root.open_dir(".nara"))? else {
        return Ok(report);
    };
    let Some(mut tx) = optional_not_found(state.open_dir("tx"))? else {
        return Ok(report);
    };
    let _lock = lock(&state)?;
    let mut ids = BTreeSet::new();
    for entry in tx.read_dir()? {
        let Some(name) = entry.name.to_str() else {
            continue;
        };
        if let Some(suffix) = name.strip_prefix(".nara-tx-")
            && suffix.len() == 32
            && suffix.bytes().all(|b| b.is_ascii_hexdigit())
        {
            remove(&tx, name)?;
            report.cleaned_orphans += 1;
            continue;
        }
        let Some(id) = name
            .strip_suffix(".journal")
            .or_else(|| name.strip_suffix(".backups"))
        else {
            continue;
        };
        if !uuid::Uuid::parse_str(id).is_ok_and(|v| v.get_version_num() == 7 && v.to_string() == id)
        {
            return Err(invalid("invalid transaction ID"));
        }
        ids.insert(id.to_owned());
    }
    for id in ids {
        let dir = tx.open_dir(&format!("{id}.backups"))?;
        if optional_not_found(tx.open_file(&format!("{id}.journal")))?.is_some() {
            let journal = Journal::read(&tx, &id)?;
            journal.clean_stages(root, &id)?;
            if journal.matches(root, true)? {
                report.rolled_forward += 1;
            } else {
                if journal.phase != TxPhase::Prepared {
                    journal.restore(root, &dir, &id, journal.entries.len())?;
                    journal.verify(root, false)?;
                }
                report.rolled_back += 1;
            }
            report.recovered += 1;
        } else {
            report.cleaned_orphans += 1;
        }
        cleanup(&project.path, &tx, &id, dir)?;
    }
    tx.sync_entries()?;
    Ok(report)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TxFaultPoint {
    AfterBackup(usize),
    AfterPayload(usize),
    BeforeJournalPublish(TxPhase),
    AfterJournalRemoval,
    AfterRestore(usize),
    AfterStage,
    AfterJournalWrite,
    AfterIntent,
    BeforePublish(usize),
    DuringApplyAt(usize),
    BeforeCleanup,
}
#[cfg(test)]
thread_local! {
    static FAULT: std::cell::Cell<Option<TxFaultPoint>> = const {std::cell::Cell::new(None)};
    static IO_FAILURE: std::cell::Cell<Option<TxFaultPoint>> = const {std::cell::Cell::new(None)};
}
fn fault(_point: TxFaultPoint) -> Result<(), TxError> {
    #[cfg(test)]
    if FAULT.get() == Some(_point) {
        FAULT.set(None);
        return Err(TxError::InjectedFault(format!("{_point:?}")));
    }
    #[cfg(test)]
    if IO_FAILURE.get() == Some(_point) {
        IO_FAILURE.set(None);
        return Err(io::Error::other("injected I/O failure").into());
    }
    Ok(())
}
#[cfg(test)]
#[path = "../tests/unit/transaction.rs"]
mod tests;

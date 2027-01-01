//! Crash-recoverable authoring transactions confined to one project root.
use nara_core::{
    ProjectWorkspaceLayout,
    fs::{
        CanonicalPath, FileAccess, FileIdentity, SafeDir, is_link_at,
        journal::{
            create_authored_directory, directory_identity, directory_token, hash_file,
            optional_not_found, remove_empty_directory,
        },
    },
    vfs::{VfsPath, read_bounded},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeSet, HashMap, HashSet},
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
    CopyFile {
        from_rel_path: String,
        to_rel_path: String,
        overwrite: bool,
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
    #[error(
        "transaction {id} committed but journal durability is uncertain, run recovery: {source}"
    )]
    CommittedSyncUncertain {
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

pub type TxBeforePublishHook<'a> = dyn FnMut() -> Result<(), TxError> + 'a;

/// The hook must hold any external editor lease until commit returns. Readers that need
/// an isolated snapshot must coordinate with the writer. Each individual publish is atomic.
pub struct AuthoringTransaction {
    path: CanonicalPath,
    root: SafeDir,
    ops: Vec<TxOp>,
    guards: Vec<InputGuard>,
}

struct InputGuard {
    path: String,
    digest: Option<Digest>,
    mode: Option<u32>,
}

type Digest = [u8; 32];
const MAX_JOURNAL: usize = 16 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
struct Journal {
    #[serde(default)]
    version: u8,
    phase: TxPhase,
    entries: Vec<Entry>,
    #[serde(default)]
    created_dirs: Vec<(String, [u8; 24])>,
}

#[derive(Serialize, Deserialize)]
struct Entry {
    path: String,
    before: Option<Digest>,
    after: Option<Digest>,
    #[serde(default)]
    mode: Option<u32>,
    #[serde(default)]
    publish_mode: Option<u32>,
    #[serde(skip)]
    identity: Option<FileIdentity>,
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
        self.guards.push(InputGuard {
            path: path.into(),
            digest: expected,
            mode: None,
        });
    }

    /// Open a regular input without following links in any component.
    pub fn open_input(&self, path: &str) -> Result<Option<File>, TxError> {
        validate(path)?;
        Ok(optional_not_found(open(&self.root, path))?)
    }

    fn verify_inputs(&self) -> Result<(), TxError> {
        for guard in &self.guards {
            let mut file = self.open_input(&guard.path)?;
            if file.as_mut().map(hash_file).transpose()?.map(Digest::from) != guard.digest
                || (guard.mode.is_some()
                    && file.as_ref().map(file_mode).transpose()?.flatten() != guard.mode)
            {
                return Err(changed(&guard.path));
            }
        }
        Ok(())
    }

    /// Reject collisions through alternate file names or aliased parent directories.
    pub fn check_distinct_paths(&self, paths: &[&str]) -> Result<(), TxError> {
        let mut targets = Targets::default();
        for path in paths {
            targets.reserve(&self.root, path)?;
        }
        Ok(())
    }

    fn plan(&self) -> Result<Journal, TxError> {
        let mut entries = Vec::new();
        let mut paths = Targets::default();
        let mut observe = |path: &str, overwrite: bool| -> Result<_, TxError> {
            let mut file = paths.reserve(&self.root, path)?;
            let identity = file.as_ref().map(FileIdentity::of).transpose()?;
            let mode = file.as_ref().map(file_mode).transpose()?.flatten();
            let prior = file.as_mut().map(hash_file).transpose()?.map(Into::into);
            if !overwrite && prior.is_some() {
                return Err(TxError::Conflict(format!("'{path}' already exists")));
            }
            Ok(Entry {
                path: path.into(),
                before: prior,
                identity,
                mode,
                publish_mode: None,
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
                    entry.publish_mode = entry.mode;
                    entries.push(entry);
                }
                TxOp::DeleteFile { rel_path } => {
                    let entry = observe(rel_path, true)?;
                    entry.before.ok_or_else(|| changed(rel_path))?;
                    entries.push(entry);
                }
                TxOp::CopyFile {
                    from_rel_path,
                    to_rel_path,
                    overwrite,
                }
                | TxOp::MoveFile {
                    from_rel_path,
                    to_rel_path,
                    overwrite,
                } => {
                    let source = observe(from_rel_path, true)?;
                    let mut dest = observe(to_rel_path, *overwrite)?;
                    dest.after = Some(source.before.ok_or_else(|| changed(from_rel_path))?);
                    // Publish the new name before retiring the old one.
                    dest.publish_mode = source.mode;
                    entries.push(dest);
                    if matches!(op, TxOp::MoveFile { .. }) {
                        entries.push(source);
                    }
                }
            }
        }
        self.verify_inputs()?;
        Ok(Journal {
            version: 1,
            phase: TxPhase::Prepared,
            entries,
            created_dirs: vec![],
        })
    }

    pub fn preflight(&self, hook: &mut TxPreCommitHook<'_>) -> Result<Vec<String>, TxError> {
        let paths = self.plan()?.paths();
        if !paths.is_empty() {
            if let Some(mut tx) = optional_not_found(
                self.root
                    .open_nested_dir(ProjectWorkspaceLayout::TX_COMPONENTS),
            )? {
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
        self.commit_with_hooks(hook, &mut || Ok(()))
    }
    pub fn commit_with_hooks(
        mut self,
        pre_commit: &mut TxPreCommitHook<'_>,
        before_publish: &mut TxBeforePublishHook<'_>,
    ) -> Result<TxReport, TxError> {
        let mut journal = self.plan()?;
        let affected_paths = journal.paths();
        if affected_paths.is_empty() {
            return Ok(TxReport::default());
        }
        pre_commit(&affected_paths)?;
        let mut tx = self
            .root
            .ensure_durable_nested_dir(ProjectWorkspaceLayout::TX_COMPONENTS)?;
        let _lock = lock(&tx)?;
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
                        let entry = &mut journal.entries[i];
                        let mut file = dir.open_file_with(&name, FileAccess::PublicStage)?;
                        copy_verified(bytes.as_slice(), &mut file, entry.payload()?)?;
                        if entry.publish_mode.is_none() {
                            entry.publish_mode = file_mode(&file)?;
                        }
                        fault(TxFaultPoint::AfterPayload(i))?;
                    }
                    TxOp::CopyFile { from_rel_path, .. } => {
                        let expected = journal.entries[i].payload()?;
                        self.guards.push(InputGuard {
                            path: from_rel_path.clone(),
                            digest: Some(expected),
                            mode: journal.entries[i].publish_mode,
                        });
                        self.verify_inputs()?;
                        stage(&dir, &name, open(&self.root, from_rel_path)?, expected)?;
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
            for i in 0..journal.entries.len() {
                journal.ensure_parents(&self.root, &tx, &id, i)?;
                let e = &journal.entries[i];
                let parent = e.publish(&self.root, &dir, &id, i, false, &mut || {
                    self.verify_inputs()?;
                    before_publish()?;
                    self.verify_inputs()
                })?;
                // Guards on an already published path now refer to our own generation.
                for guard in &mut self.guards {
                    if guard.path == e.path {
                        guard.digest = e.after;
                        guard.mode = e.publish_mode;
                    }
                }
                applied = i + 1;
                // Count the mutation before fsync so a failed flush rolls it back.
                parent.as_ref().unwrap_or(&self.root).sync_entries()?;
                fault(TxFaultPoint::DuringApplyAt(i))?;
            }
            journal.verify(&self.root, true)?;
            journal.phase = TxPhase::Committed;
            journal.publish_record(&tx, &id)
        })();
        if let Err(error) = result {
            if matches!(error, TxError::CommittedSyncUncertain { .. }) {
                return Err(error);
            }
            #[cfg(test)]
            if matches!(error, TxError::InjectedFault(_)) {
                return Err(error);
            }
            journal
                .undo_set(&self.root, &dir, applied)
                .and_then(|undo| journal.restore(&self.root, &dir, &id, undo))
                .and_then(|()| journal.prune_dirs(&self.root, &self.path))
                .and_then(|()| cleanup(&self.path, &tx, &id, dir))
                .map_err(|source| TxError::Rollback {
                    operation: error.to_string(),
                    source: Box::new(source),
                })?;
            return Err(error);
        }
        // The rename is the point of no return. A directory sync failure leaves
        // both the visible record and immutable undo data for recovery.
        fault(TxFaultPoint::CommittedSync)
            .and_then(|()| Ok(tx.sync_entries()?))
            .map_err(|source| TxError::CommittedSyncUncertain {
                id: id.clone(),
                source: Box::new(source),
            })?;
        fault(TxFaultPoint::BeforeCleanup)?;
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

const PENDING_RECOVERY_MSG: &str =
    "pending authoring transaction requires recovery; run 'nara asset recover'";

impl TxError {
    /// Returns whether this conflict came from an unrecovered transaction journal in `.nara/local/tx`.
    #[must_use]
    pub fn is_pending_recovery(&self) -> bool {
        matches!(self, Self::Conflict(message) if message == PENDING_RECOVERY_MSG)
    }
}

fn check_pending(tx: &mut SafeDir) -> Result<(), TxError> {
    if tx
        .read_dir()?
        .iter()
        .any(|e| e.name.to_string_lossy().ends_with(".journal"))
    {
        return Err(TxError::Conflict(PENDING_RECOVERY_MSG.into()));
    }
    Ok(())
}

fn changed(path: &str) -> TxError {
    TxError::Conflict(format!("'{path}' is missing or has changed"))
}
fn invalid(reason: &str) -> TxError {
    TxError::InvalidJournal(reason.into())
}
fn lock(tx: &SafeDir) -> io::Result<File> {
    let file = tx.lock_file(ProjectWorkspaceLayout::TX_LOCK_FILE)?;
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
#[derive(Default)]
struct Targets {
    lexical: BTreeSet<String>,
    parents: HashMap<FileIdentity, BTreeSet<String>>,
    files: HashSet<FileIdentity>,
}
impl Targets {
    fn reserve(&mut self, root: &SafeDir, path: &str) -> Result<Option<File>, TxError> {
        validate(path)?;
        reserve(&mut self.lexical, path)?;
        let mut child = None;
        let mut rest = path;
        while let Some((part, tail)) = rest.split_once('/') {
            let dir = child.as_ref().unwrap_or(root);
            let Some(next) = optional_not_found(dir.open_dir(part))? else {
                break;
            };
            child = Some(next);
            rest = tail;
        }
        let dir = child.as_ref().unwrap_or(root);
        reserve(
            self.parents.entry(directory_identity(dir)?).or_default(),
            rest,
        )?;
        if rest.contains('/') {
            return Ok(None);
        }
        let file = optional_not_found(dir.open_file(rest))?;
        if let Some(f) = &file
            && !self.files.insert(FileIdentity::of(f)?)
        {
            return Err(TxError::Conflict(format!("aliased target '{path}'")));
        }
        Ok(file)
    }
}

fn reserve(paths: &mut BTreeSet<String>, path: &str) -> Result<(), TxError> {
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

fn parent<'a>(root: &SafeDir, path: &'a str) -> io::Result<(Option<SafeDir>, &'a str)> {
    let mut child = None;
    let mut rest = path;
    while let Some((part, tail)) = rest.split_once('/') {
        let dir = child.as_ref().unwrap_or(root);
        child = Some(dir.open_dir(part)?);
        rest = tail;
    }
    Ok((child, rest))
}
fn verify_parent(root: &SafeDir, path: &str, dest: &SafeDir) -> Result<(), TxError> {
    let (resolved, _) = parent(root, path)?;
    if !dest.is_same_directory(resolved.as_ref().unwrap_or(root))? {
        return Err(changed(path));
    }
    Ok(())
}

fn open(root: &SafeDir, path: &str) -> io::Result<File> {
    let (dir, name) = parent(root, path)?;
    dir.as_ref().unwrap_or(root).open_file(name)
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
#[cfg(unix)]
fn file_mode(file: &File) -> io::Result<Option<u32>> {
    use std::os::unix::fs::PermissionsExt;
    Ok(Some(file.metadata()?.permissions().mode() & 0o7777))
}
#[cfg(not(unix))]
fn file_mode(_: &File) -> io::Result<Option<u32>> {
    Ok(None)
}

impl Entry {
    fn observed(&self, root: &SafeDir) -> io::Result<(Option<Digest>, Option<u32>)> {
        let Some(mut file) = optional_not_found(open(root, &self.path))? else {
            return Ok((None, None));
        };
        Ok((Some(hash_file(&mut file)?.into()), file_mode(&file)?))
    }
    fn expected(&self, after: bool) -> (Option<Digest>, Option<u32>) {
        if after {
            (self.after, self.publish_mode)
        } else {
            (self.before, self.mode)
        }
    }
    fn payload(&self) -> Result<Digest, TxError> {
        self.after.ok_or_else(|| invalid("missing staged payload"))
    }
    /// Hash the open file and check its name again after potentially slow input/lease checks.
    fn check_target(
        &self,
        dir: &SafeDir,
        name: &str,
        target: &mut File,
        restore: bool,
    ) -> Result<(), TxError> {
        let expected = self.expected(restore);
        let identity = FileIdentity::of(target)?;
        let entry = dir.file_entry(name)?;
        if (!restore && Some(identity) != self.identity)
            || (Some(hash_file(target)?.into()), file_mode(target)?) != expected
        {
            return Err(changed(&self.path));
        }
        let Some(named) = optional_not_found(dir.open_file(name))? else {
            return Err(changed(&self.path));
        };
        if FileIdentity::of(&named)? != identity
            || dir.file_entry(name)? != entry
            || file_mode(&named)? != expected.1
        {
            return Err(changed(&self.path));
        }
        Ok(())
    }
    fn publish(
        &self,
        root: &SafeDir,
        dir: &SafeDir,
        id: &str,
        i: usize,
        restore: bool,
        check: &mut TxBeforePublishHook<'_>,
    ) -> Result<Option<SafeDir>, TxError> {
        let (desired, prefix) = if restore {
            (self.before, "old")
        } else {
            (self.after, "new")
        };
        let current = if restore { self.after } else { self.before };
        let (child, name) = parent(root, &self.path)?;
        let dest = child.as_ref().unwrap_or(root);
        let mut check_destination = || {
            check()?;
            verify_parent(root, &self.path, dest)
        };
        if let Some(expected) = desired {
            let input = dir.open_file(&format!("{prefix}-{i}"))?;
            let temp = format!(".nara-tx-{id}-{i}");
            let mut file = dest.open_file_with(&temp, FileAccess::PublicStage)?;
            let result = copy_verified(input, &mut file, expected).and_then(|()| {
                fault(TxFaultPoint::BeforePublish(i))?;
                #[cfg(unix)]
                if let Some(mode) = if restore {
                    self.mode
                } else {
                    self.publish_mode
                } {
                    use std::os::unix::fs::PermissionsExt;
                    file.set_permissions(std::fs::Permissions::from_mode(mode))?;
                    file.sync_all()?;
                }
                check_destination()?;
                if current.is_some() {
                    let mut prior = optional_not_found(dest.open_file(name))?
                        .ok_or_else(|| changed(&self.path))?;
                    self.check_target(dest, name, &mut prior, restore)?;
                } else if optional_not_found(dest.open_file(name))?.is_some() {
                    return Err(changed(&self.path));
                }
                Ok(dest.publish_staging(&file, &temp, name, current.is_some())?)
            });
            #[cfg(test)]
            if matches!(result, Err(TxError::InjectedFault(_))) {
                return result.map(|()| child);
            }
            if result.is_err() {
                dest.remove_staging(&file, &temp)?;
            }
            result?;
        } else {
            let mut target = dest.open_publish_file(name)?;
            check_destination()?;
            self.check_target(dest, name, target.file(), restore)?;
            target.remove()?;
        }
        // Keep the exact directory that was modified alive through the caller's sync.
        Ok(child)
    }
}

impl Journal {
    fn ensure_parents(
        &mut self,
        root: &SafeDir,
        tx: &SafeDir,
        id: &str,
        index: usize,
    ) -> Result<(), TxError> {
        let path = &self.entries[index].path;
        let mut child = None;
        let mut rest = path.as_str();
        while let Some((part, tail)) = rest.split_once('/') {
            let dir = child.as_ref().unwrap_or(root);
            child = Some(match optional_not_found(dir.open_dir(part))? {
                Some(existing) => existing,
                None => {
                    let created = create_authored_directory(dir, part).map_err(|e| {
                        if e.kind() == io::ErrorKind::AlreadyExists {
                            changed(path)
                        } else {
                            e.into()
                        }
                    })?;
                    let prefix = &path[..path.len() - tail.len() - 1];
                    self.created_dirs
                        .push((prefix.into(), directory_token(&created)?));
                    self.save(tx, id)?;
                    created
                }
            });
            rest = tail;
        }
        Ok(())
    }
    fn prune_dirs(&self, root: &SafeDir, project: &CanonicalPath) -> Result<(), TxError> {
        for (path, token) in self.created_dirs.iter().rev() {
            let Some((child, name)) = optional_not_found(parent(root, path))? else {
                continue;
            };
            let dir = child.as_ref().unwrap_or(root);
            let Some(mut existing) = optional_not_found(dir.open_dir(name))? else {
                continue;
            };
            if directory_token(&existing)? == *token && existing.read_dir()?.is_empty() {
                remove_empty_directory(dir, name, &project.join_portable(path))?;
            }
        }
        Ok(())
    }

    fn paths(&self) -> Vec<String> {
        self.entries.iter().map(|e| e.path.clone()).collect()
    }
    fn save(&self, tx: &SafeDir, id: &str) -> Result<(), TxError> {
        self.publish_record(tx, id)?;
        Ok(tx.sync_entries()?)
    }
    fn publish_record(&self, tx: &SafeDir, id: &str) -> Result<(), TxError> {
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
        let result = file
            .publish(&format!("{id}.journal"), self.phase != TxPhase::Prepared)
            .map_err(TxError::from)
            .and_then(|()| fault(TxFaultPoint::VerifyJournalPublish(self.phase)));
        // publish can fail verification after the rename. Only the final rename
        // commits the transaction, even if the new record cannot be verified.
        if self.phase == TxPhase::Committed && file.is_published() {
            result.map_err(|source| TxError::CommittedSyncUncertain {
                id: id.to_owned(),
                source: Box::new(source),
            })
        } else {
            result
        }
    }
    fn read(root: &SafeDir, tx: &SafeDir, id: &str) -> Result<Self, TxError> {
        let bytes = read_bounded(&mut tx.open_file(&format!("{id}.journal"))?, MAX_JOURNAL)?;
        let (sum, body) = bytes
            .split_at_checked(32)
            .ok_or_else(|| invalid("truncated journal"))?;
        if sum != blake3::hash(body).as_bytes() {
            return Err(invalid("journal checksum mismatch"));
        }
        let mut journal: Self = ron::de::from_bytes(body).map_err(|e| invalid(&e.to_string()))?;
        if journal.version > 1 {
            return Err(invalid("unsupported transaction journal version"));
        }
        let mut paths = BTreeSet::new();
        for e in &mut journal.entries {
            validate(&e.path)?;
            if journal.version == 0 {
                // Pre-versioned Unix writers stored st_mode and omitted the
                // publish mode. Bind that unknown mode to the digest-matching
                // live file for this recovery attempt, including rechecks.
                e.mode = e.mode.map(|mode| mode & 0o7777);
                if e.after.is_some()
                    && e.publish_mode.is_none()
                    && journal.phase != TxPhase::Prepared
                {
                    let (digest, mode) = e.observed(root)?;
                    if digest == e.after {
                        e.publish_mode = mode;
                    }
                }
            }
            reserve(&mut paths, &e.path)?;
            if e.before.is_none() && e.after.is_none() {
                return Err(invalid("empty mutation"));
            }
        }
        for (path, _) in &journal.created_dirs {
            validate(path)?;
            if !journal.entries.iter().any(|e| {
                e.path
                    .strip_prefix(path)
                    .is_some_and(|tail| tail.starts_with('/'))
            }) {
                return Err(invalid("unexpected created directory"));
            }
        }
        Ok(journal)
    }
    fn matches(&self, root: &SafeDir, after: bool) -> io::Result<bool> {
        for e in &self.entries {
            if e.observed(root)? != e.expected(after) {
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
            if let Some((child, _)) = optional_not_found(parent(root, &e.path))? {
                let dir = child.as_ref().unwrap_or(root);
                remove(dir, &format!(".nara-tx-{id}-{i}"))?;
                dir.sync_entries()?;
            }
        }
        Ok(())
    }
    fn undo_set(&self, root: &SafeDir, dir: &SafeDir, count: usize) -> Result<Vec<usize>, TxError> {
        // Verify the entire undo set before touching the first file. Keep immutable
        // backups until the journal is durably unlinked so rollback can itself restart.
        let mut undo = Vec::new();
        for (i, e) in self.entries.iter().take(count).enumerate() {
            let current = e.observed(root)?;
            if current == e.expected(false) {
                continue;
            }
            if current != e.expected(true) {
                return Err(changed(&e.path));
            }
            if e.before.is_some() && digest(dir, &format!("old-{i}"))? != e.before {
                return Err(invalid("missing or corrupt rollback backup"));
            }
            undo.push(i);
        }
        Ok(undo)
    }
    fn restore(
        &self,
        root: &SafeDir,
        dir: &SafeDir,
        id: &str,
        undo: Vec<usize>,
    ) -> Result<(), TxError> {
        self.clean_stages(root, id)?;
        for i in undo.into_iter().rev() {
            let e = &self.entries[i];
            let parent = e.publish(root, dir, id, i, true, &mut || Ok(()))?;
            parent.as_ref().unwrap_or(root).sync_entries()?;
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
    let full = path
        .join_portable(ProjectWorkspaceLayout::TX_REL)
        .join(&name);
    if is_link_at(&full)? {
        return Err(invalid("linked backup directory"));
    }
    remove_empty_directory(tx, &name, &full)?;
    Ok(())
}

/// Resolve interrupted transactions under the same exclusive lock used by publishers.
pub fn recover_pending_transactions(project_root: &Path) -> Result<TxRecoveryReport, TxError> {
    recover_pending_transactions_with_hook(project_root, &mut |_| Ok(()))
}

fn is_recoverable_tx_entry(name: &str) -> bool {
    name.ends_with(".journal")
        || name.ends_with(".backups")
        || name.strip_prefix(".nara-tx-").is_some_and(|suffix| {
            suffix.len() == 32 && suffix.bytes().all(|b| b.is_ascii_hexdigit())
        })
}

/// Acquire the caller's write lease once under tx.lock, before any workspace rollback.
pub fn recover_pending_transactions_with_hook(
    project_root: &Path,
    hook: &mut TxPreCommitHook<'_>,
) -> Result<TxRecoveryReport, TxError> {
    let project = AuthoringTransaction::new(project_root)?;
    let root = &project.root;
    let mut report = TxRecoveryReport::default();
    let Some(mut precheck) =
        optional_not_found(root.open_nested_dir(ProjectWorkspaceLayout::TX_COMPONENTS))?
    else {
        return Ok(report);
    };
    if !precheck
        .read_dir()?
        .iter()
        .any(|entry| entry.name.to_str().is_some_and(is_recoverable_tx_entry))
    {
        return Ok(report);
    }
    drop(precheck);
    let Some(mut tx) =
        optional_not_found(root.open_nested_dir(ProjectWorkspaceLayout::TX_COMPONENTS))?
    else {
        return Ok(report);
    };
    let _lock = lock(&tx)?;
    let mut ids = BTreeSet::new();
    let mut stages = Vec::new();
    for entry in tx.read_dir()? {
        let Some(name) = entry.name.to_str() else {
            continue;
        };
        if let Some(suffix) = name.strip_prefix(".nara-tx-")
            && suffix.len() == 32
            && suffix.bytes().all(|b| b.is_ascii_hexdigit())
        {
            stages.push(name.to_owned());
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
    let mut pending = vec![];
    let mut paths = vec![];
    for id in ids {
        let journal = if optional_not_found(tx.open_file(&format!("{id}.journal")))?.is_some() {
            let journal = Journal::read(root, &tx, &id)?;
            let rollback = match journal.phase {
                TxPhase::Committed => {
                    journal.verify(root, true)?;
                    false
                }
                TxPhase::Prepared => false,
                TxPhase::Committing => !journal.matches(root, true)?,
            };
            if rollback {
                paths.extend(journal.paths());
            }
            Some((journal, rollback))
        } else {
            None
        };
        pending.push((id, journal));
    }
    if !paths.is_empty() {
        hook(&paths)?;
    }
    // A conflict in any journal must leave the whole recovery set intact.
    let mut verified = Vec::new();
    for (id, journal) in pending {
        let dir = tx.open_dir(&format!("{id}.backups"))?;
        let undo = match &journal {
            Some((journal, true)) => Some(journal.undo_set(root, &dir, journal.entries.len())?),
            _ => None,
        };
        verified.push((id, dir, journal, undo));
    }
    for (id, dir, journal, undo) in verified {
        if let Some((journal, _)) = journal {
            if let Some(undo) = undo {
                journal.restore(root, &dir, &id, undo)?;
                journal.verify(root, false)?;
                journal.prune_dirs(root, &project.path)?;
                report.rolled_back += 1;
            } else {
                journal.clean_stages(root, &id)?;
                if journal.phase == TxPhase::Prepared {
                    report.rolled_back += 1;
                } else {
                    report.rolled_forward += 1;
                }
            }
            report.recovered += 1;
        } else {
            report.cleaned_orphans += 1;
        }
        cleanup(&project.path, &tx, &id, dir)?;
    }
    for stage in stages {
        remove(&tx, &stage)?;
        report.cleaned_orphans += 1;
    }
    tx.sync_entries()?;
    Ok(report)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TxFaultPoint {
    AfterBackup(usize),
    AfterPayload(usize),
    BeforeJournalPublish(TxPhase),
    VerifyJournalPublish(TxPhase),
    AfterJournalRemoval,
    AfterRestore(usize),
    AfterStage,
    AfterJournalWrite,
    AfterIntent,
    BeforePublish(usize),
    DuringApplyAt(usize),
    CommittedSync,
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

#[cfg(test)]
mod fast_path_tests {
    use super::*;

    #[test]
    fn recovery_fast_path_skips_tx_lock_when_no_journals_or_backups_exist() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let tx_dir = ProjectWorkspaceLayout::new(root).tx_dir();
        std::fs::create_dir_all(&tx_dir).unwrap();
        let tx = SafeDir::open_root(root)
            .unwrap()
            .open_nested_dir(ProjectWorkspaceLayout::TX_COMPONENTS)
            .unwrap();
        let held = tx.lock_file(ProjectWorkspaceLayout::TX_LOCK_FILE).unwrap();
        held.try_lock().unwrap();
        assert_eq!(
            recover_pending_transactions(root).unwrap(),
            TxRecoveryReport::default()
        );
        // Once a journal or backup appears, recovery must still respect tx.lock.
        let tx_id = nara_core::identity::try_uuid_v7().unwrap().to_string();
        std::fs::create_dir(tx_dir.join(format!("{tx_id}.backups"))).unwrap();
        assert!(matches!(
            recover_pending_transactions(root),
            Err(TxError::Io(err)) if err.kind() == io::ErrorKind::WouldBlock
        ));
        drop(held);
        assert_eq!(
            recover_pending_transactions(root).unwrap().cleaned_orphans,
            1
        );
    }
}

//! Read-only discovery. Each directory is planned under its owner's lease,
//! so a large tree never needs an open handle for every candidate at once.
use super::*;

pub(super) struct Selection {
    pub options: CleanOptions,
    derived: bool,
    scopes: Vec<&'static str>,
}
impl Selection {
    pub fn new(options: CleanOptions) -> Self {
        let mut scopes: Vec<_> = [
            (options.all, "all"),
            (options.cache, "cache"),
            (options.cook, "cook"),
            (options.rebuild, "rebuild"),
            (options.run, "run"),
            (options.trash, "trash"),
            (options.local, "local"),
            (options.shared_cache, "shared-cache"),
            (options.gpu_cache, "gpu-cache"),
        ]
        .into_iter()
        .filter_map(|(enabled, name)| enabled.then_some(name))
        .collect();
        let derived = scopes.is_empty() || options.all;
        if scopes.is_empty() {
            scopes.push("derived");
        }
        Self {
            options,
            derived,
            scopes,
        }
    }
    pub fn scopes(&self) -> Vec<&'static str> {
        self.scopes.clone()
    }
    pub fn coordinated(&self) -> bool {
        self.derived || self.options.run || self.options.rebuild
    }
    pub fn project(&self) -> bool {
        self.coordinated()
            || self.options.local
            || self.options.trash
            || self.options.cache
            || self.options.cook
    }
    fn includes(&self, kind: Kind, name: &str) -> bool {
        let o = self.options;
        match kind {
            Kind::State => match name {
                Layout::DERIVED_DIR => self.derived || o.cache || o.cook || o.rebuild,
                Layout::LOCAL_DIR => o.local || o.trash || o.all,
                Layout::RUN_DIR => o.all || o.run,
                _ => false,
            },
            Kind::Derived if !self.derived => match name {
                Layout::IMPORT_CACHE_DIR => o.cache,
                Layout::COOK_DIR => o.cook,
                Layout::REBUILD_DIR => o.rebuild,
                _ => false,
            },
            Kind::Local if !o.local => name == Layout::TRASH_DIR,
            _ => true,
        }
    }
}

pub(super) enum Candidate {
    Child(FileIdentity),
    File(Snapshot),
    Skip(&'static str, &'static str),
}

pub(super) struct DirectoryPlan {
    pub entries: Vec<(String, Candidate)>,
    pub locks: Vec<String>,
    pub pending: bool,
}

impl DirectoryPlan {
    pub fn discover(
        dir: &mut SafeDir,
        target: &Directory,
        selection: &Selection,
    ) -> io::Result<Self> {
        let mut children = dir.read_dir()?;
        // Keep the public execution order, including partial receipts on later failures.
        let rank = |entry: &nara_core::fs::SafeDirEntry| match (target.kind, entry.name.to_str()) {
            (Kind::State, Some(Layout::DERIVED_DIR))
            | (Kind::Derived, Some(Layout::IMPORT_CACHE_DIR)) => 0,
            (Kind::State, Some(Layout::LOCAL_DIR)) | (Kind::Derived, Some(Layout::COOK_DIR)) => 1,
            (Kind::State, Some(Layout::RUN_DIR)) | (Kind::Derived, Some(Layout::SCHEMA_DIR)) => 2,
            (Kind::Derived, Some(Layout::TOOLS_DIR)) => 3,
            (Kind::Derived, Some(Layout::REBUILD_DIR)) => 4,
            _ => 5,
        };
        children.sort_unstable_by(|a, b| rank(a).cmp(&rank(b)).then_with(|| a.name.cmp(&b.name)));
        let mut plan = Self {
            entries: Vec::new(),
            locks: Vec::new(),
            pending: false,
        };
        // WAL protection depends only on names. A sibling may be unreadable,
        // and every stable lock still needs revalidation by the executor.
        for entry in &children {
            match entry.name.to_str() {
                Some(name) if target.stable_lock(name) => plan.locks.push(name.to_owned()),
                _ if target.kind == Kind::Transaction => plan.pending = true,
                Some(name)
                    if target.kind == Kind::Journal
                        && name.eq_ignore_ascii_case(Layout::SAVE_JOURNAL_PENDING_FILE) =>
                {
                    plan.pending = true
                }
                _ => {}
            }
        }
        plan.locks.sort_unstable();
        if plan.pending {
            return Ok(plan);
        }
        for entry in children {
            let Some(name) = entry.name.to_str() else {
                if target.kind != Kind::State {
                    plan.entries.push((
                        entry.name.to_string_lossy().into_owned(),
                        Candidate::Skip("invalid_name", "skipped non-UTF-8 entry"),
                    ));
                }
                continue;
            };
            let name = name.to_owned();
            if !selection.includes(target.kind, &name) || target.stable_lock(&name) {
                continue;
            }
            let candidate = match classify(dir, target, &name, entry.is_dir) {
                Ok(item) => item,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) if is_link_io_error(&e) => {
                    Candidate::Skip("symlink", "refusing linked entry")
                }
                Err(e) if is_busy_error(&e, target.scope) => {
                    Candidate::Skip("active_lock", "file is currently busy")
                }
                Err(e) => return Err(e),
            };
            plan.entries.push((name, candidate));
        }
        Ok(plan)
    }
}

fn classify(dir: &SafeDir, target: &Directory, name: &str, is_dir: bool) -> io::Result<Candidate> {
    use Candidate::*;
    if nara_core::vfs::VfsPath::new(name).is_err() {
        return Ok(Skip("unowned", "preserved non-portable entry name"));
    }
    let meta = fs::symlink_metadata(target.path.join(name))?;
    if is_link(&meta) || target.reserved_alias(name) {
        return Ok(Skip(
            "symlink",
            "refusing symbolic link, junction or reserved alias",
        ));
    }
    if is_dir && meta.is_dir() {
        return Ok(if matches!(target.kind, Kind::OsCache(_) | Kind::Locks) {
            Skip("unowned", "preserved unowned subdirectory")
        } else {
            Child(directory_identity(&dir.open_dir(name)?)?)
        });
    }
    let child_kind = target.child(name).kind;
    if target.kind == Kind::State
        || is_dir
        || !meta.is_file()
        || !matches!(child_kind, Kind::Contents | Kind::Leased)
    {
        return Ok(Skip(
            "unowned",
            "entry changed type or is not a regular file",
        ));
    }
    let mut file = dir.open_file(name)?;
    let snapshot = Snapshot::read(&file)?;
    if let Kind::OsCache(kind) = target.kind
        && matches!(
            classify_os_cache_file(kind, name, &mut file)?,
            OsCacheFileMatch::Unowned
        )
    {
        return Ok(Skip("unowned", "preserved file not owned by cache"));
    }
    Ok(File(snapshot))
}

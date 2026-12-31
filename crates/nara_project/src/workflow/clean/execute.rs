//! Consume read-only plans with directory-relative, identity-checked operations.
use super::*;

pub(super) struct Cleaner<'a> {
    summary: &'a mut CleanSummary,
    preview: bool,
}

impl<'a> Cleaner<'a> {
    pub fn new(summary: &'a mut CleanSummary, preview: bool) -> Self {
        Self { summary, preview }
    }

    pub fn run(&mut self, project: &Path, selection: Selection) -> io::Result<()> {
        if selection.project() {
            self.project(project, &selection)?;
        }
        if selection.options.shared_cache {
            self.cache(
                shared_ddc_dir(),
                "shared-cache",
                OsCacheKind::SharedNic1,
                &selection,
            )?;
        }
        if selection.options.gpu_cache {
            self.cache(
                pipeline_cache_dir(),
                "gpu-cache",
                OsCacheKind::GpuNplc,
                &selection,
            )?;
        }
        Ok(())
    }

    fn project(&mut self, project: &Path, selection: &Selection) -> io::Result<()> {
        let root = CanonicalPath::resolve_existing(project)?;
        let project = root.as_path();
        let parent = SafeDir::open_root(project)?;
        let target = Directory::root(
            project.join(Layout::STATE_DIR),
            Layout::STATE_DIR.into(),
            "project",
            Kind::State,
        );
        let Some(mut state) = self.open(&parent, Layout::STATE_DIR, &target, None)? else {
            return Ok(());
        };
        let identity = directory_identity(&state)?;
        let _cleanup = if !selection.coordinated() {
            None
        } else if self.preview {
            let existing = CleanupGuard::try_acquire_existing(project)?;
            self.summary.uncoordinated_estimate = existing.is_none();
            existing
        } else {
            Some(CleanupGuard::acquire(project)?)
        };
        let removable = self.walk(&mut state, &target, selection, None, 0)?;
        drop(state);
        if removable && !selection.coordinated() {
            self.remove_directory(&parent, Layout::STATE_DIR, &target, identity)?;
        }
        Ok(())
    }

    fn cache(
        &mut self,
        path: Option<PathBuf>,
        scope: &'static str,
        kind: OsCacheKind,
        selection: &Selection,
    ) -> io::Result<()> {
        let Some(path) = path else {
            self.summary.record_skipped(
                scope,
                String::new(),
                "unavailable",
                "cache directory is not configured on this platform",
            );
            return Ok(());
        };
        let display = path.display().to_string();
        let mut dir = match is_link_at(&path).and_then(|link| {
            if link {
                Ok(None)
            } else {
                SafeDir::open_canonical_root(&path).map(Some)
            }
        }) {
            Ok(Some(dir)) => dir,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) if !is_link_io_error(&e) => return Err(e),
            _ => {
                self.summary.record_skipped(
                    scope,
                    display,
                    "symlink",
                    "refusing linked cache root",
                );
                return Ok(());
            }
        };
        let target = Directory::root(path, display, scope, Kind::OsCache(kind));
        self.walk(&mut dir, &target, selection, None, 0)?;
        Ok(())
    }

    fn open(
        &mut self,
        parent: &SafeDir,
        name: &str,
        target: &Directory,
        expected: Option<FileIdentity>,
    ) -> io::Result<Option<SafeDir>> {
        let reason = match open_child_safe(parent, name)? {
            OpenChild::Present(dir) => {
                if let Some(expected) = expected
                    && directory_identity(&dir)? != expected
                {
                    "changed"
                } else {
                    return Ok(Some(dir));
                }
            }
            OpenChild::Missing => return Ok(None),
            OpenChild::Symlink => "symlink",
            OpenChild::NotDir => "not_a_directory",
        };
        self.summary.record_skipped(
            target.scope,
            target.display.clone(),
            reason,
            "expected the original unlinked directory",
        );
        Ok(None)
    }

    // A busy stable lock protects its entire subtree. In run/locks, each lock
    // protects a different owner, so report it individually and preserve it.
    fn lock(
        &mut self,
        probe: LockProbe,
        target: &Directory,
        name: &str,
        guards: &mut Vec<File>,
    ) -> bool {
        let reason = match probe {
            LockProbe::Acquired(file) => {
                guards.push(file);
                return true;
            }
            LockProbe::Absent => return true,
            LockProbe::Busy => "active_lock",
            LockProbe::Symlink => "symlink",
        };
        let path = if target.kind == Kind::Locks {
            format!("{}/{name}", target.display)
        } else {
            target.display.clone()
        };
        self.summary.record_skipped(
            target.scope,
            path,
            reason,
            format!("cannot safely acquire {name}"),
        );
        false
    }

    fn walk(
        &mut self,
        dir: &mut SafeDir,
        target: &Directory,
        selection: &Selection,
        state: Option<&SafeDir>,
        depth: usize,
    ) -> io::Result<bool> {
        if depth >= MAX_WALK_DEPTH {
            self.summary.record_skipped(
                target.scope,
                target.display.clone(),
                "depth_limit",
                "directory nesting exceeded safe clean depth limit",
            );
            return Ok(false);
        }
        let mut guards = Vec::new();
        if target.kind == Kind::Tools {
            let state = state.ok_or(io::ErrorKind::InvalidInput)?;
            if !self.lock(
                tools_lock(state)?,
                target,
                Layout::TOOLS_LOCK_FILE,
                &mut guards,
            ) {
                return Ok(false);
            }
        }
        let mut lease = Vec::new();
        if target.kind == Kind::Leased
            && !self.lock(probe_lock(dir, ".active")?, target, ".active", &mut lease)
        {
            return Ok(false);
        }
        // Take stable leases before discovering payloads and checking WAL state.
        // A new or replaced lock invalidates this directory's whole plan.
        let mut leased = Vec::new();
        if target.coordinated_payload() {
            for entry in dir.read_dir()? {
                if let Ok(name) = entry.name.into_string()
                    && target.stable_lock(&name)
                {
                    leased.push(name);
                }
            }
            leased.sort_unstable();
            for name in &leased {
                if !self.lock(probe_lock(dir, name)?, target, name, &mut guards) {
                    return Ok(false);
                }
            }
        }
        let plan = DirectoryPlan::discover(dir, target, selection)?;
        if target.kind == Kind::Locks {
            for name in &plan.locks {
                self.lock(probe_lock(dir, name)?, target, name, &mut guards);
                guards.clear();
            }
        } else if target.coordinated_payload()
            && (leased != plan.locks || !locks_unchanged(dir, &leased, &guards)?)
        {
            self.summary.record_skipped(
                target.scope,
                target.display.clone(),
                "changed",
                "coordination locks changed during discovery",
            );
            return Ok(false);
        }
        if plan.pending {
            self.summary.record_skipped(
                target.scope,
                target.display.clone(),
                "pending_wal",
                "preserved pending authoring journal",
            );
            return Ok(false);
        }
        let mut removable = plan.locks.is_empty();
        let mut active = None;
        for (name, item) in plan.entries {
            let child = target.child(&name);
            match item {
                Candidate::Skip(reason, detail) => {
                    self.summary
                        .record_skipped(child.scope, child.display, reason, detail);
                    removable = false;
                }
                Candidate::Child(identity) => {
                    let Some(mut sub) = self.open(dir, &name, &child, Some(identity))? else {
                        removable = false;
                        continue;
                    };
                    let mut trash_guard = Vec::new();
                    if child.kind == Kind::Trash {
                        let probe = if self.preview {
                            probe_lock(dir, "trash.lock")?
                        } else {
                            create_lock(dir, "trash.lock")?
                        };
                        if !self.lock(probe, &child, "trash.lock", &mut trash_guard) {
                            removable = false;
                            continue;
                        }
                    }
                    let state = if target.kind == Kind::State {
                        Some(&*dir)
                    } else {
                        state
                    };
                    let empty = self.walk(&mut sub, &child, selection, state, depth + 1)?;
                    drop(sub);
                    if empty {
                        self.remove_directory(dir, &name, &child, identity)?;
                    } else {
                        removable = false;
                    }
                }
                Candidate::File(snapshot) if target.kind == Kind::Leased && name == ".active" => {
                    active = Some(snapshot)
                }
                Candidate::File(snapshot) => {
                    removable &= self.file(dir, &name, &child, snapshot)?
                }
            }
        }
        // CleanupGuard excludes staging/retirement while we close and reacquire
        // the lease with removal rights (Windows forbids deleting an open lock).
        drop(lease);
        if removable && let Some(snapshot) = active {
            removable &= self.file(dir, ".active", &target.child(".active"), snapshot)?;
        }
        Ok(removable)
    }

    pub(super) fn file(
        &mut self,
        dir: &SafeDir,
        name: &str,
        target: &Directory,
        snapshot: Snapshot,
    ) -> io::Result<bool> {
        let result = (|| -> io::Result<bool> {
            // Preview must also request DELETE access on Windows to detect sharing violations.
            let mut file = dir.open_publish_file(name)?;
            file.try_lock()?;
            if !snapshot.matches(file.file())? {
                return Ok(false);
            }
            if self.preview {
                return Ok(true);
            }
            file.remove()?;
            self.summary.removed_any = true;
            Ok(true)
        })();
        let reason = match result {
            Ok(true) => {
                self.summary.record_cleaned(
                    target.scope,
                    target.group.clone(),
                    snapshot.entry.bytes,
                    1,
                );
                return Ok(true);
            }
            Ok(false) => "changed",
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(true),
            Err(e) if is_link_io_error(&e) => "symlink",
            Err(e) if is_busy_error(&e, target.scope) => "active_lock",
            Err(e) => return Err(e),
        };
        self.summary.record_skipped(
            target.scope,
            target.display.clone(),
            reason,
            "candidate changed or is in use",
        );
        Ok(false)
    }

    pub(super) fn remove_directory(
        &mut self,
        parent: &SafeDir,
        name: &str,
        target: &Directory,
        identity: FileIdentity,
    ) -> io::Result<()> {
        if self.open(parent, name, target, Some(identity))?.is_none() {
            return Ok(());
        }
        if !self.preview {
            match remove_empty_directory_unsynced(parent, name, &target.path) {
                Ok(()) => {
                    self.summary.removed_any = true;
                    parent.sync_entries()?;
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::DirectoryNotEmpty
                    ) =>
                {
                    return Ok(());
                }
                Err(e) => return Err(e),
            }
        }
        if target.display == target.group
            && !matches!(
                target.kind,
                Kind::State | Kind::Derived | Kind::Run | Kind::Local
            )
        {
            self.summary
                .record_cleaned(target.scope, target.group.clone(), 0, 0);
        }
        Ok(())
    }
}

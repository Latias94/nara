use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::{Path, PathBuf},
};

use std::io::Write as _;

use nara_core::{
    identity::try_uuid_v7,
    vfs::{DirAssetSource, VfsPath},
};

use crate::{
    AssetDatabaseError, AssetId, AssetMeta, AssetMetaError, AssetRecord, AssetSourcePath,
    ImporterRegistry, ProjectAssetDatabase, RAW_IMPORTER, SuffixClassification,
    source::{ReadMetaError, SourceDirectory, read_meta},
};

mod ignore;
pub use ignore::IgnoreRules;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum AssetScanMode {
    /// Reports missing sidecars without changing the project.
    #[default]
    ReadOnly,
    /// Creates missing sidecars in a trusted project.
    Discover,
}

/// Additional settings shared by discovery and read-only scans.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AssetScanOptions {
    /// Extra ignore rules with the same syntax as a project-root `.naraignore`.
    pub ignore_patterns: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum AssetScanError {
    #[error("could not {operation} '{}': {source}", path.display())]
    Io {
        operation: &'static str,
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("invalid asset entry '{}': {reason}", path.display())]
    InvalidEntry { path: PathBuf, reason: &'static str },
    #[error("invalid asset scan ignore pattern '{pattern}': {source}")]
    InvalidIgnorePattern {
        pattern: String,
        #[source]
        source: io::Error,
    },
    #[error(
        "asset '{path}' is missing its '.meta' sidecar. Run 'nara check --fix' or add the pattern to .naraignore"
    )]
    MissingSidecar { path: AssetSourcePath },
    #[error(
        "asset '{path}' has an ambiguous '.{suffix}' suffix: {reason}. Declare an importer in its '.meta' sidecar or register a matching suffix"
    )]
    AmbiguousImporter {
        path: AssetSourcePath,
        suffix: &'static str,
        reason: &'static str,
    },
    #[error(
        "asset '{path}' has no automatic importer for '.{suffix}'. Convert it to a supported format (such as .png, .glb, or .opus), exclude it with .naraignore or [paths].ignore, or explicitly use importer: \"nara.raw\" in its .meta to keep the original bytes"
    )]
    UnsupportedDiscovery {
        path: AssetSourcePath,
        suffix: &'static str,
    },
    #[error("asset sidecar '{path}' has no matching regular source file with the same spelling")]
    OrphanSidecar { path: AssetSourcePath },
    #[error("invalid asset sidecar '{path}': {source}")]
    InvalidSidecar {
        path: VfsPath,
        #[source]
        source: AssetMetaError,
    },
    #[error(transparent)]
    Database(#[from] AssetDatabaseError),
}

/// An inventory of admitted assets and the entries that could not be admitted.
#[derive(Debug, Default)]
pub struct AssetScanReport {
    pub database: ProjectAssetDatabase,
    pub errors: Vec<AssetScanError>,
    byte_sizes: BTreeMap<AssetSourcePath, u64>,
    #[cfg(feature = "hot-reload")]
    pub ignore_rules: IgnoreRules,
}

impl AssetScanReport {
    pub fn byte_size(&self, path: &AssetSourcePath) -> Option<u64> {
        self.byte_sizes.get(path).copied()
    }
}

impl ProjectAssetDatabase {
    /// Recursively indexes the selected project-relative source directories.
    ///
    /// Paths use their exact UTF-8 spelling relative to `project_root`. Missing directories are
    /// empty. Dot-prefixed entries are ignored during traversal and cannot be named as a root.
    /// Optional `.naraignore` files at the project root and each selected asset root exclude
    /// matching sources, their sidecars, and matching directory trees.
    ///
    /// Ignore files are UTF-8. Each trimmed line is a rule, a blank line, or a comment starting
    /// with `#`. Bare filenames and directory names such as `Thumbs.db` and `raw/` match at any
    /// depth below the rule's origin. Rules with an interior `/` are relative to that origin.
    /// `*` and `?` match within one path segment; `**/` can span zero or more directories.
    /// The last matching rule wins. A leading `!` re-includes matching paths. Names match
    /// exact case except for simple extension globs such as `*.blend`, which ignore ASCII case.
    /// Included links and special files are rejected.
    ///
    /// Returns the first error without a partial database. Discovery checks the inventory and
    /// all existing sidecars before writing. Each creation publishes a complete file without
    /// replacing an existing entry. A concurrent creator's sidecar is read and validated.
    /// Unambiguous sidecars are created even when other files require explicit metadata.
    /// Earlier successful creations remain on disk if a later write fails. The project should
    /// keep its source directory structure stable during the scan.
    pub fn scan(
        project_root: impl AsRef<Path>,
        roots: &[AssetSourcePath],
        mode: AssetScanMode,
    ) -> Result<Self, AssetScanError> {
        Self::scan_with_importers(project_root, roots, mode, &ImporterRegistry::default())
    }

    /// Scans with additional ignore patterns. See [`Self::scan`] for the rule syntax.
    pub fn scan_with_options(
        project_root: impl AsRef<Path>,
        roots: &[AssetSourcePath],
        mode: AssetScanMode,
        options: &AssetScanOptions,
    ) -> Result<Self, AssetScanError> {
        Self::scan_with_options_and_importers(
            project_root,
            roots,
            mode,
            options,
            &ImporterRegistry::default(),
        )
    }

    /// Scans a project using the most specific registered or built-in suffix for new sidecars.
    /// Registrations win ties. Existing sidecars keep their declared importer.
    pub fn scan_with_importers(
        project_root: impl AsRef<Path>,
        roots: &[AssetSourcePath],
        mode: AssetScanMode,
        importers: &ImporterRegistry,
    ) -> Result<Self, AssetScanError> {
        Self::scan_with_options_and_importers(
            project_root,
            roots,
            mode,
            &AssetScanOptions::default(),
            importers,
        )
    }

    /// Scans with additional ignore patterns and custom importer registrations.
    pub fn scan_with_options_and_importers(
        project_root: impl AsRef<Path>,
        roots: &[AssetSourcePath],
        mode: AssetScanMode,
        options: &AssetScanOptions,
        importers: &ImporterRegistry,
    ) -> Result<Self, AssetScanError> {
        Self::scan_guarded(
            project_root,
            roots,
            mode,
            options,
            importers,
            &Default::default(),
        )
    }

    /// Scans without holding the publication gate during enumeration or staging.
    pub fn scan_guarded(
        project_root: impl AsRef<Path>,
        roots: &[AssetSourcePath],
        mode: AssetScanMode,
        options: &AssetScanOptions,
        importers: &ImporterRegistry,
        gate: &nara_core::fs::PublishGate,
    ) -> Result<Self, AssetScanError> {
        let report =
            Self::scan_checked(project_root.as_ref(), roots, mode, options, importers, gate)?;
        match report.errors.into_iter().next() {
            Some(error) => Err(error),
            None => Ok(report.database),
        }
    }

    /// Creates sidecars for unambiguous sources and reports the files that need author input.
    /// Invalid existing sidecars, path/ID collisions, and I/O errors remain hard errors.
    pub fn discover_sidecars(
        project_root: impl AsRef<Path>,
        roots: &[AssetSourcePath],
        options: &AssetScanOptions,
        importers: &ImporterRegistry,
    ) -> Result<AssetScanReport, AssetScanError> {
        Self::scan_checked(
            project_root.as_ref(),
            roots,
            AssetScanMode::Discover,
            options,
            importers,
            &Default::default(),
        )
    }

    fn scan_checked(
        project_root: &Path,
        roots: &[AssetSourcePath],
        mode: AssetScanMode,
        options: &AssetScanOptions,
        importers: &ImporterRegistry,
        gate: &nara_core::fs::PublishGate,
    ) -> Result<AssetScanReport, AssetScanError> {
        let source = DirAssetSource::new(project_root)
            .map_err(|error| io_error("open project directory", project_root, error))?;
        let mut project = SourceDirectory::open_root(source.root())
            .map_err(|error| io_error("open project directory", project_root, error))?;
        let (mut inventory, _ignore_rules) = inventory(&source, &mut project, roots, options, Err)?;
        let files = inventory.files;
        let mut report = AssetScanReport {
            #[cfg(feature = "hot-reload")]
            ignore_rules: _ignore_rules,
            ..Default::default()
        };
        let mut missing = Vec::new();

        report_orphans(&files, Err)?;
        for (path, &size) in files.iter().filter(|(path, _)| !is_sidecar(path.as_str())) {
            let sidecar = sidecar_path(path)?;
            if files.contains_key(sidecar.as_str()) {
                let meta = inventory
                    .sidecars
                    .remove(sidecar.as_str())
                    .expect("enumerated sidecar")?;
                report
                    .database
                    .insert(AssetRecord::from_meta(path.clone(), meta))?;
                report.byte_sizes.insert(path.clone(), size);
            } else {
                missing.push((path, sidecar, size));
            }
        }

        for (path, sidecar, size) in missing {
            let classification = importers.classify_for_discovery(path);
            if mode == AssetScanMode::ReadOnly {
                report.errors.push(missing_sidecar(path, classification));
                continue;
            }
            if let Some(issue) = missing_policy_issue(path, classification) {
                report.errors.push(issue);
                continue;
            }
            let importer = match classification {
                Some(SuffixClassification::Importer { importer, .. }) => importer,
                _ => RAW_IMPORTER,
            };
            discover_sidecar(
                &source,
                &mut project,
                &mut report.database,
                path.clone(),
                &sidecar,
                importer,
                gate,
            )?;
            report.byte_sizes.insert(path.clone(), size);
        }
        Ok(report)
    }

    /// Uses the same admission rules as [`Self::scan`] and collects rejected entries without
    /// creating sidecars. Neither member of a path or identity collision is indexed.
    pub fn scan_read_only(
        source: &DirAssetSource,
        roots: &[AssetSourcePath],
    ) -> Result<AssetScanReport, AssetScanError> {
        Self::scan_read_only_with_options(source, roots, &AssetScanOptions::default())
    }

    /// Collects rejected entries without writing, with additional ignore patterns.
    pub fn scan_read_only_with_options(
        source: &DirAssetSource,
        roots: &[AssetSourcePath],
        options: &AssetScanOptions,
    ) -> Result<AssetScanReport, AssetScanError> {
        let mut project = SourceDirectory::open_root(source.root())
            .map_err(|error| io_error("open project directory", source.root(), error))?;
        let mut result = AssetScanReport::default();
        let mut report = |error| {
            result.errors.push(error);
            Ok(())
        };
        let (mut inventory, _ignore_rules) =
            inventory(source, &mut project, roots, options, &mut report)?;
        report_orphans(&inventory.files, &mut report)?;

        let mut ids = BTreeMap::new();
        let mut duplicates = BTreeSet::new();
        let mut candidates = Vec::new();
        for (path, &byte_size) in &inventory.files {
            if is_sidecar(path.as_str()) {
                continue;
            }
            let mut read = || {
                let sidecar = sidecar_path(path)?;
                if !inventory.files.contains_key(sidecar.as_str()) {
                    return Err(missing_sidecar(
                        path,
                        crate::classify_authoring_suffix(path),
                    ));
                }
                Ok((
                    inventory
                        .sidecars
                        .remove(sidecar.as_str())
                        .expect("enumerated sidecar")?,
                    sidecar,
                ))
            };
            let (meta, sidecar) = match read() {
                Ok(pair) => pair,
                Err(error) => {
                    report(error)?;
                    continue;
                }
            };
            match ids.entry(meta.id()) {
                std::collections::btree_map::Entry::Vacant(entry) => {
                    entry.insert(path);
                }
                std::collections::btree_map::Entry::Occupied(entry) => {
                    duplicates.insert(meta.id());
                    report(
                        AssetDatabaseError::DuplicateStableId {
                            stable_id: meta.id(),
                            existing_path: (*entry.get()).clone(),
                            new_path: path.clone(),
                        }
                        .into(),
                    )?;
                }
            }
            if !inventory.is_colliding(path.as_str()) && !inventory.is_colliding(sidecar.as_str()) {
                candidates.push((AssetRecord::from_meta(path.clone(), meta), byte_size));
            }
        }

        for (record, byte_size) in candidates {
            if !duplicates.contains(&record.stable_id()) {
                result.byte_sizes.insert(record.path().clone(), byte_size);
                result.database.insert(record)?;
            }
        }
        #[cfg(feature = "hot-reload")]
        {
            result.ignore_rules = _ignore_rules;
        }
        Ok(result)
    }
}

fn missing_sidecar(
    path: &AssetSourcePath,
    rule: Option<SuffixClassification<'_>>,
) -> AssetScanError {
    missing_policy_issue(path, rule)
        .unwrap_or_else(|| AssetScanError::MissingSidecar { path: path.clone() })
}

fn missing_policy_issue(
    path: &AssetSourcePath,
    rule: Option<SuffixClassification<'_>>,
) -> Option<AssetScanError> {
    match rule? {
        SuffixClassification::RequiresExplicitMeta { suffix, reason } => {
            Some(AssetScanError::AmbiguousImporter {
                path: path.clone(),
                suffix,
                reason,
            })
        }
        SuffixClassification::UnsupportedDiscovery { suffix } => {
            Some(AssetScanError::UnsupportedDiscovery {
                path: path.clone(),
                suffix,
            })
        }
        SuffixClassification::Importer { .. } => None,
    }
}

#[derive(Default)]
struct Inventory {
    files: BTreeMap<AssetSourcePath, u64>,
    sidecars: BTreeMap<AssetSourcePath, Result<AssetMeta, AssetScanError>>,
    collisions: BTreeSet<AssetSourcePath>,
}

impl Inventory {
    fn is_colliding(&self, mut path: &str) -> bool {
        loop {
            if self.collisions.contains(path) {
                return true;
            }
            let Some((parent, _)) = path.rsplit_once('/') else {
                return false;
            };
            path = parent;
        }
    }
}

fn report_orphans(
    files: &BTreeMap<AssetSourcePath, u64>,
    mut report: impl FnMut(AssetScanError) -> Result<(), AssetScanError>,
) -> Result<(), AssetScanError> {
    for path in files.keys().filter(|path| is_sidecar(path.as_str())) {
        if let Some(base) = path.as_str().strip_suffix(".meta")
            && !is_sidecar(base)
            && files.contains_key(base)
        {
            continue;
        }
        report(AssetScanError::OrphanSidecar { path: path.clone() })?;
    }
    Ok(())
}

// One open handle per ancestor. Siblings remain unopened until their turn.
struct ScanFrame {
    relative: AssetSourcePath,
    parent: SourceDirectory,
    entries: std::vec::IntoIter<crate::source::SourceDirectoryEntry>,
    case_folded: BTreeMap<String, AssetSourcePath>,
}

impl ScanFrame {
    fn open(
        source: &DirAssetSource,
        relative: AssetSourcePath,
        mut parent: SourceDirectory,
    ) -> Result<Self, AssetScanError> {
        let mut entries = parent.read_dir().map_err(|error| {
            io_error(
                "list directory",
                native_path(source, relative.as_str()),
                error,
            )
        })?;
        entries.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        Ok(Self {
            relative,
            parent,
            entries: entries.into_iter(),
            case_folded: BTreeMap::new(),
        })
    }
}

fn inventory(
    source: &DirAssetSource,
    project: &mut SourceDirectory,
    roots: &[AssetSourcePath],
    options: &AssetScanOptions,
    mut report: impl FnMut(AssetScanError) -> Result<(), AssetScanError>,
) -> Result<(Inventory, IgnoreRules), AssetScanError> {
    let mut ignores = IgnoreRules::new(options)?;
    ignores.read_file(project, source.root(), None)?;
    let mut pending = BTreeMap::new();
    for root in roots.iter().collect::<BTreeSet<_>>() {
        match scan_root(source, project, root, &ignores) {
            Ok(Some(directory)) => {
                ignores.read_file(&directory, &native_path(source, root.as_str()), Some(root))?;
                let identity =
                    nara_core::fs::journal::directory_identity(&directory).map_err(|e| {
                        io_error(
                            "verify root directory",
                            native_path(source, root.as_str()),
                            e,
                        )
                    })?;
                pending.insert(root.clone(), identity);
            }
            Ok(None) => {}
            Err(error) => report(error)?,
        }
    }

    let mut directories = BTreeSet::new();
    let mut inventory = Inventory::default();
    let mut stack = Vec::new();
    for (relative, identity) in pending {
        if !directories.insert(relative.clone()) {
            continue;
        }
        let native = native_path(source, relative.as_str());
        let changed = || {
            io_error(
                "verify root directory",
                &native,
                io::ErrorKind::Interrupted.into(),
            )
        };
        let parent = scan_root(source, project, &relative, &ignores)?.ok_or_else(changed)?;
        if nara_core::fs::journal::directory_identity(&parent)
            .map_err(|e| io_error("verify root directory", &native, e))?
            != identity
        {
            return Err(changed());
        }
        stack.push(ScanFrame::open(source, relative, parent)?);
        while let Some(ScanFrame {
            relative,
            parent,
            entries,
            case_folded,
        }) = stack.last_mut()
        {
            let Some(entry) = entries.next() else {
                verify_directory(source, project, relative, parent)?;
                stack.pop();
                continue;
            };
            let name = entry.name;
            if name.as_encoded_bytes().starts_with(b".") {
                continue;
            }
            let Some(name) = name.to_str() else {
                report(invalid_entry(
                    native_path(source, relative.as_str()).join(name),
                    "expected a UTF-8 filename",
                ))?;
                continue;
            };
            let directory = entry.is_dir;
            let sidecar = is_sidecar(name);
            let path = format!("{relative}/{name}");
            let source_path = if sidecar && !directory {
                &path[..path.len() - ".meta".len()]
            } else {
                path.as_str()
            };
            let ignored = ignores.matches(source_path, directory);
            if ignored && !(directory && !sidecar && ignores.has_exceptions()) {
                continue;
            }
            let linked = |error: &io::Error| {
                error
                    .get_ref()
                    .is_some_and(|e| e.is::<crate::source::LinkedSourceEntry>())
            };
            // On Unix, directory symlinks report `is_dir == false` in readdir; skip them
            // before path normalization or case-collision tracking when they are ignored
            // as a directory and not explicitly re-included by a `!` rule.
            #[cfg(unix)]
            let ignored_unix_dir_link = !directory
                && !sidecar
                && ignores.decision(source_path, false).is_none()
                && ignores.matches(path.as_str(), true);
            let mut register_entry = |path: &AssetSourcePath| -> Result<(), AssetScanError> {
                let folded = name.to_lowercase();
                if let Some(existing_path) = case_folded.get(&folded) {
                    report(
                        AssetDatabaseError::CaseInsensitivePathCollision {
                            existing_path: existing_path.clone(),
                            new_path: path.clone(),
                        }
                        .into(),
                    )?;
                    inventory
                        .collisions
                        .extend([existing_path.clone(), path.clone()]);
                } else {
                    case_folded.insert(folded, path.clone());
                }
                Ok(())
            };
            if directory {
                let child = match parent.open_dir(name) {
                    Ok(child) => child,
                    // Exceptions justify visiting real directories, never following a link.
                    Err(error) if ignored && linked(&error) => continue,
                    Err(error) => {
                        let path = match logical_path(path) {
                            Ok(path) => path,
                            Err(err) => {
                                report(err)?;
                                continue;
                            }
                        };
                        register_entry(&path)?;
                        if sidecar {
                            report(invalid_entry(
                                path.as_str(),
                                "expected a regular file with the exact suffix '.meta'",
                            ))?;
                        } else if linked(&error) || error.kind() == io::ErrorKind::InvalidInput {
                            report(invalid_entry(
                                path.as_str(),
                                "expected a regular file or directory without links",
                            ))?;
                        } else {
                            report(io_error(
                                "inspect asset entry",
                                native_path(source, path.as_str()),
                                error,
                            ))?;
                        }
                        continue;
                    }
                };
                let path = match logical_path(path) {
                    Ok(path) => path,
                    Err(error) => {
                        report(error)?;
                        continue;
                    }
                };
                register_entry(&path)?;
                if sidecar {
                    report(invalid_entry(
                        path.as_str(),
                        "expected a regular file with the exact suffix '.meta'",
                    ))?;
                    continue;
                }
                if directories.insert(path.clone()) {
                    stack.push(ScanFrame::open(source, path, child)?);
                }
                continue;
            }
            let file = match parent.open_file(name) {
                Ok(file) => file,
                #[cfg(unix)]
                Err(error) if linked(&error) && ignored_unix_dir_link => continue,
                Err(error) => {
                    let path = match logical_path(path) {
                        Ok(path) => path,
                        Err(err) => {
                            report(err)?;
                            continue;
                        }
                    };
                    register_entry(&path)?;
                    if sidecar && !name.ends_with(".meta") {
                        report(invalid_entry(
                            path.as_str(),
                            "expected a regular file with the exact suffix '.meta'",
                        ))?;
                    } else if linked(&error) || error.kind() == io::ErrorKind::InvalidInput {
                        report(invalid_entry(
                            path.as_str(),
                            "expected a regular file or directory without links",
                        ))?;
                    } else {
                        report(io_error(
                            "inspect asset entry",
                            native_path(source, path.as_str()),
                            error,
                        ))?;
                    }
                    continue;
                }
            };
            let path = match logical_path(path) {
                Ok(path) => path,
                Err(error) => {
                    report(error)?;
                    continue;
                }
            };
            register_entry(&path)?;
            if sidecar && !name.ends_with(".meta") {
                report(invalid_entry(
                    path.as_str(),
                    "expected a regular file with the exact suffix '.meta'",
                ))?;
                continue;
            }
            let failure = |error: io::Error| {
                if linked(&error) || error.kind() == io::ErrorKind::InvalidInput {
                    invalid_entry(
                        path.as_str(),
                        "expected a regular file or directory without links",
                    )
                } else {
                    io_error(
                        "inspect asset entry",
                        native_path(source, path.as_str()),
                        error,
                    )
                }
            };
            let size = file.metadata().map_err(failure)?.len();
            if sidecar {
                let sidecar = VfsPath::new(path.as_str()).map_err(failure)?;
                let meta = read_sidecar_file(file, &sidecar, &native_path(source, path.as_str()));
                inventory.sidecars.insert(path.clone(), meta);
            }
            inventory.files.insert(path, size);
        }
    }
    let current = SourceDirectory::open_root(source.root())
        .map_err(|e| io_error("reopen project directory", source.root(), e))?;
    verify_identity(project, &current, source.root())?;
    Ok((inventory, ignores))
}

fn scan_root(
    source: &DirAssetSource,
    project: &mut SourceDirectory,
    root: &AssetSourcePath,
    ignores: &IgnoreRules,
) -> Result<Option<SourceDirectory>, AssetScanError> {
    validate_portable_path(root.as_str())?;
    if root.as_str().split('/').any(|part| part.starts_with('.')) {
        return Err(invalid_entry(
            root.as_str(),
            "asset roots must not name hidden directories",
        ));
    }
    if ignores.matches(root.as_str(), true) && !ignores.has_exceptions() {
        return Ok(None);
    }
    let mut path = source.root().to_path_buf();
    let mut directory = None;
    for name in root.as_str().split('/') {
        let parent = directory.as_mut().unwrap_or(project);
        let Some(entry) = parent
            .read_dir()
            .map_err(|e| io_error("list directory", &path, e))?
            .into_iter()
            .find(|entry| entry.name == name)
        else {
            return Ok(None);
        };
        path.push(name);
        if !entry.is_dir || is_sidecar(name) {
            return Err(invalid_entry(
                path,
                "expected a source directory without links or the reserved '.meta' suffix",
            ));
        }
        directory = Some(
            parent
                .open_dir(name)
                .map_err(|e| io_error("open source directory", &path, e))?,
        );
    }
    Ok(directory)
}

fn verify_directory(
    source: &DirAssetSource,
    root: &SourceDirectory,
    path: &AssetSourcePath,
    observed: &SourceDirectory,
) -> Result<(), AssetScanError> {
    let native = native_path(source, path.as_str());
    let mut current = None;
    for part in path.as_str().split('/') {
        current = Some(
            current
                .as_ref()
                .unwrap_or(root)
                .open_dir(part)
                .map_err(|e| io_error("reopen asset directory", &native, e))?,
        );
    }
    verify_identity(observed, current.as_ref().unwrap_or(root), &native)
}

fn verify_identity(
    observed: &SourceDirectory,
    current: &SourceDirectory,
    path: &Path,
) -> Result<(), AssetScanError> {
    let error = |e| io_error("verify directory identity", path, e);
    if !observed.is_same_directory(current).map_err(error)? {
        return Err(error(io::Error::new(
            io::ErrorKind::Interrupted,
            "directory replaced during scan",
        )));
    }
    Ok(())
}

fn discover_sidecar(
    source: &DirAssetSource,
    repair_root: &mut SourceDirectory,
    database: &mut ProjectAssetDatabase,
    path: AssetSourcePath,
    sidecar: &VfsPath,
    importer: &str,
    gate: &nara_core::fs::PublishGate,
) -> Result<(), AssetScanError> {
    let asset = native_path(source, path.as_str());
    let (directory, name) = path
        .as_str()
        .rsplit_once('/')
        .unwrap_or(("", path.as_str()));
    let sidecar_name = sidecar.as_str().rsplit('/').next().unwrap_or_default();
    let verify_error = |error| io_error("inspect asset before creating its sidecar", &asset, error);
    let mut parent = None;
    for component in directory.split_terminator('/') {
        parent = Some(
            parent
                .as_ref()
                .unwrap_or(&*repair_root)
                .open_dir(component)
                .map_err(verify_error)?,
        );
    }
    let parent = parent.as_mut().unwrap_or(repair_root);
    parent.open_file(name).map_err(verify_error)?;

    let target = native_path(source, sidecar.as_str());
    let id = try_uuid_v7()
        .and_then(|id| AssetId::try_from_uuid(id).map_err(io::Error::other))
        .map_err(|error| io_error("generate asset UUID", &target, error))?;
    let meta =
        AssetMeta::generated(id, importer).map_err(|source| AssetScanError::InvalidSidecar {
            path: sidecar.clone(),
            source,
        })?;
    let proposed = AssetRecord::from_meta(path.clone(), meta.clone());
    database.validate_insert(&proposed)?;
    match publish_sidecar(parent, sidecar_name, meta.as_ron().as_bytes(), gate) {
        Ok(()) => database.insert(proposed)?,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let winner = open_concurrent_sidecar(parent, sidecar_name)
                .map_err(|error| io_error("open concurrent sidecar", &target, error))?
                .ok_or_else(|| {
                    invalid_entry(
                        &target,
                        "concurrent sidecar did not have the exact expected spelling",
                    )
                })?;
            database.insert(AssetRecord::from_meta(
                path,
                read_sidecar_file(winner, sidecar, &target)?,
            ))?;
        }
        Err(error) => return Err(io_error("create asset sidecar", target, error)),
    }
    Ok(())
}

fn publish_sidecar(
    parent: &SourceDirectory,
    name: &str,
    bytes: &[u8],
    gate: &nara_core::fs::PublishGate,
) -> io::Result<()> {
    let mut staged = parent.stage_file(false)?;
    staged.file().write_all(bytes)?;
    staged.file().sync_all()?;
    gate.publish(|| staged.publish(name, false))?;
    parent.sync_entries()
}

fn open_concurrent_sidecar(
    parent: &mut SourceDirectory,
    name: &str,
) -> io::Result<Option<fs::File>> {
    parent
        .read_dir()?
        .iter()
        .any(|entry| entry.name == name)
        .then(|| parent.open_file(name))
        .transpose()
}

fn read_sidecar_file(
    file: fs::File,
    path: &VfsPath,
    native: &Path,
) -> Result<AssetMeta, AssetScanError> {
    let io = |error| io_error("read asset sidecar", native, error);
    let error = match read_meta(file) {
        Ok(meta) => return Ok(meta),
        Err(ReadMetaError::Read(error)) if error.kind() == io::ErrorKind::FileTooLarge => {
            AssetMetaError::TooLarge
        }
        Err(ReadMetaError::Read(error)) => return Err(io(error)),
        Err(ReadMetaError::Utf8(error)) => AssetMetaError::Utf8(error.utf8_error()),
        Err(ReadMetaError::Parse(error)) => error,
    };
    Err(AssetScanError::InvalidSidecar {
        path: path.clone(),
        source: error,
    })
}

fn is_sidecar(path: &str) -> bool {
    path.rsplit_once('.')
        .is_some_and(|(_, extension)| extension.eq_ignore_ascii_case("meta"))
}

fn sidecar_path(path: &AssetSourcePath) -> Result<VfsPath, AssetScanError> {
    let sidecar = path.meta_path();
    VfsPath::new(sidecar.as_str())
        .map_err(|_| invalid_entry(sidecar, "expected a portable project-relative sidecar path"))
}

fn logical_path(path: String) -> Result<AssetSourcePath, AssetScanError> {
    validate_portable_path(&path)?;
    AssetSourcePath::new(path.as_str())
        .map_err(|_| invalid_entry(path, "expected a portable project-relative asset path"))
}

fn validate_portable_path(path: &str) -> Result<(), AssetScanError> {
    VfsPath::new(path)
        .map(|_| ())
        .map_err(|_| invalid_entry(path, "expected a portable project-relative asset path"))
}

fn native_path(source: &DirAssetSource, relative: &str) -> PathBuf {
    let mut path = source.root().to_path_buf();
    path.extend(relative.split('/'));
    path
}

fn io_error(
    operation: &'static str,
    path: impl Into<PathBuf>,
    source: io::Error,
) -> AssetScanError {
    AssetScanError::Io {
        operation,
        path: path.into(),
        source,
    }
}

fn invalid_entry(path: impl Into<PathBuf>, reason: &'static str) -> AssetScanError {
    AssetScanError::InvalidEntry {
        path: path.into(),
        reason,
    }
}

#[cfg(test)]
#[path = "../tests/unit/scan_publication.rs"]
mod tests;

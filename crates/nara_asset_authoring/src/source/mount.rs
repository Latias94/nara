use super::project_imports::ProjectImports;
#[cfg(feature = "hot-reload")]
use crate::AssetId;
use crate::AssetSourcePath;
use std::sync::{PoisonError, RwLock};
#[cfg(feature = "hot-reload")]
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::Arc,
};
#[cfg(feature = "hot-reload")]
fn relative_watch_path(root: &std::path::Path, path: &std::path::Path) -> Option<String> {
    let parts = path
        .strip_prefix(root)
        .ok()?
        .iter()
        .map(|part| part.to_str())
        .collect::<Option<Vec<_>>>()?;
    Some(parts.join("/"))
}

#[cfg(feature = "hot-reload")]
pub struct ProjectCatalogueUpdate {
    database: crate::ProjectAssetDatabase,
    conflicts: Arc<BTreeSet<crate::AssetSourcePath>>,
    pub changed: Option<BTreeSet<ProjectInput>>,
    ignore_rules: Option<crate::scan::IgnoreRules>,
}

#[cfg(feature = "hot-reload")]
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum ProjectInput {
    Source(AssetId),
    Path(AssetSourcePath),
}

#[cfg(feature = "hot-reload")]
fn inputs_at(
    database: &crate::ProjectAssetDatabase,
    paths: &BTreeSet<AssetSourcePath>,
) -> BTreeSet<ProjectInput> {
    let mut inputs: BTreeSet<_> = paths.iter().cloned().map(ProjectInput::Path).collect();
    for path in paths {
        inputs.extend(
            database
                .record_for_path_ignoring_case(path)
                .into_iter()
                .chain(database.records_with_prefix(&format!("{path}/")))
                .map(|record| ProjectInput::Source(record.stable_id())),
        );
    }
    inputs
}

#[cfg(feature = "hot-reload")]
#[derive(Default)]
struct ProjectRevisions {
    current: u64,
    full: u64,
    changed: BTreeMap<ProjectInput, u64>,
}

#[cfg(feature = "hot-reload")]
impl ProjectRevisions {
    fn advance(&mut self, changed: Option<&BTreeSet<ProjectInput>>) {
        self.current += 1;
        if let Some(changed) = changed {
            self.changed
                .extend(changed.iter().cloned().map(|input| (input, self.current)));
            if self.changed.len() <= 8192 {
                return;
            }
        }
        self.changed.clear();
        self.full = self.current;
    }
}

pub struct ProjectMount {
    pub(super) directory: nara_core::vfs::DirAssetSource,
    catalogue: RwLock<ProjectCatalogue>,
    pub(super) scope: crate::AssetPathScope,
    pub(super) imports: Option<ProjectImports>,
    #[cfg(feature = "hot-reload")]
    scan_options: crate::AssetScanOptions,
}

struct ProjectCatalogue {
    database: crate::ProjectAssetDatabase,
    #[cfg(feature = "hot-reload")]
    ignore_rules: crate::scan::IgnoreRules,
    #[cfg(feature = "hot-reload")]
    conflicts: Arc<BTreeSet<crate::AssetSourcePath>>,
    #[cfg(feature = "hot-reload")]
    revisions: ProjectRevisions,
}

impl ProjectMount {
    pub fn new(
        directory: nara_core::vfs::DirAssetSource,
        asset_root: AssetSourcePath,
        scan_options: crate::AssetScanOptions,
        imports: Option<ProjectImports>,
    ) -> Result<Self, crate::AssetScanError> {
        use crate::{AssetPathScope, ProjectAssetDatabase};
        let report = ProjectAssetDatabase::scan_read_only_with_options(
            &directory,
            std::slice::from_ref(&asset_root),
            &scan_options,
        )?;
        if let Some(error) = report.errors.into_iter().next() {
            return Err(error);
        }
        let project = Self {
            directory,
            catalogue: RwLock::new(ProjectCatalogue {
                database: report.database,
                #[cfg(feature = "hot-reload")]
                ignore_rules: report.ignore_rules,
                #[cfg(feature = "hot-reload")]
                conflicts: Default::default(),
                #[cfg(feature = "hot-reload")]
                revisions: Default::default(),
            }),
            scope: AssetPathScope::under(asset_root),
            imports,
            #[cfg(feature = "hot-reload")]
            scan_options,
        };
        Ok(project)
    }
    pub fn directory(&self) -> &nara_core::vfs::DirAssetSource {
        &self.directory
    }
    pub fn scope(&self) -> &crate::AssetPathScope {
        &self.scope
    }
    pub fn handles(&self, record: &crate::AssetRecord) -> bool {
        self.imports
            .as_ref()
            .is_some_and(|imports| imports.handles(record))
    }
    fn catalogue(&self) -> std::sync::RwLockReadGuard<'_, ProjectCatalogue> {
        self.catalogue
            .read()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Holds a consistent catalogue snapshot without locking during I/O.
    pub fn database(&self) -> crate::ProjectAssetDatabase {
        self.catalogue().database.clone()
    }
}
#[cfg(feature = "hot-reload")]
impl ProjectMount {
    pub fn project_import_watch_root(&self) -> Option<(&std::path::Path, &str)> {
        Some((self.directory.root(), self.scope.prefix()?.as_str()))
    }

    pub fn ignores_project_watch_path(&self, path: &std::path::Path, folder_event: bool) -> bool {
        let Some(relative) = relative_watch_path(self.directory.root(), path) else {
            return false;
        };
        let source = match relative.rsplit_once('.') {
            Some((source, suffix)) if suffix.eq_ignore_ascii_case("meta") => source,
            _ => &relative,
        };
        let (file_ignored, directory_ignored, has_exceptions) = {
            let catalogue = self.catalogue();
            (
                catalogue.ignore_rules.matches(source, false),
                catalogue.ignore_rules.matches(&relative, true),
                catalogue.ignore_rules.has_exceptions(),
            )
        };
        let is_real_dir = |path: &std::path::Path| {
            std::fs::symlink_metadata(path)
                .ok()
                .is_some_and(|metadata| metadata.is_dir() && !nara_core::fs::is_link(&metadata))
        };
        if folder_event || file_ignored != directory_ignored && is_real_dir(path) {
            directory_ignored && !has_exceptions
        } else {
            file_ignored
        }
    }

    pub fn project_changed_paths(
        &self,
        paths: &BTreeSet<PathBuf>,
    ) -> Option<BTreeSet<crate::AssetSourcePath>> {
        let (root, _) = self.project_import_watch_root()?;
        if paths.is_empty() {
            return None;
        }
        paths
            .iter()
            .map(|path| {
                let relative = relative_watch_path(root, path)?;
                let source = match relative.rsplit_once('.') {
                    Some((source, "meta")) => source,
                    // The full scan can detect an incorrectly cased sidecar or a collision.
                    Some((_, suffix)) if suffix.eq_ignore_ascii_case("meta") => return None,
                    _ => &relative,
                };
                crate::AssetSourcePath::new(source).ok()
            })
            .collect()
    }

    pub fn project_inputs_at(&self, paths: &BTreeSet<AssetSourcePath>) -> BTreeSet<ProjectInput> {
        inputs_at(&self.database(), paths)
    }

    pub fn read_project_catalogue(
        &self,
        paths: Option<&BTreeSet<crate::AssetSourcePath>>,
    ) -> Result<Option<ProjectCatalogueUpdate>, crate::AssetScanError> {
        let (previous, conflicts) = {
            let catalogue = self.catalogue();
            (catalogue.database.clone(), Arc::clone(&catalogue.conflicts))
        };
        if let Some(paths) = paths
            && let Some(database) = super::project::update_known_sources(
                &self.directory,
                previous.clone(),
                &conflicts,
                paths,
            )
        {
            return Ok(Some(ProjectCatalogueUpdate {
                database,
                conflicts,
                changed: Some(inputs_at(&previous, paths)),
                ignore_rules: None,
            }));
        }
        self.scope
            .prefix()
            .map(|root| {
                crate::ProjectAssetDatabase::scan_read_only_with_options(
                    &self.directory,
                    std::slice::from_ref(root),
                    &self.scan_options,
                )
                .and_then(|mut report| {
                    use crate::{AssetDatabaseError, AssetScanError};
                    // Missing pairs and malformed metadata are observable. I/O failures are not.
                    if let Some(index) = report
                        .errors
                        .iter()
                        .position(|error| matches!(error, AssetScanError::Io { .. }))
                    {
                        return Err(report.errors.swap_remove(index));
                    }
                    let conflicts = report
                        .errors
                        .into_iter()
                        .filter_map(|error| match error {
                            AssetScanError::Database(
                                AssetDatabaseError::DuplicateStableId {
                                    existing_path,
                                    new_path,
                                    ..
                                }
                                | AssetDatabaseError::CaseInsensitivePathCollision {
                                    existing_path,
                                    new_path,
                                },
                            ) => Some([existing_path, new_path]),
                            _ => None,
                        })
                        .flatten()
                        .collect();
                    let changed = paths.map(|paths| {
                        let mut changed = inputs_at(&previous, paths);
                        changed.extend(inputs_at(&report.database, paths));
                        for (old, new) in
                            [(&previous, &report.database), (&report.database, &previous)]
                        {
                            for record in old.records().filter(|record| {
                                new.record_for_stable_id(record.stable_id()) != Some(*record)
                            }) {
                                changed.insert(ProjectInput::Path(record.path().clone()));
                                changed.insert(ProjectInput::Source(record.stable_id()));
                            }
                        }
                        changed
                    });
                    Ok(ProjectCatalogueUpdate {
                        database: report.database,
                        conflicts: Arc::new(conflicts),
                        changed,
                        ignore_rules: Some(report.ignore_rules),
                    })
                })
            })
            .transpose()
    }

    pub fn publish_project_catalogue(&self, update: ProjectCatalogueUpdate) {
        let mut catalogue = self
            .catalogue
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        catalogue.database = update.database;
        catalogue.conflicts = update.conflicts;
        if let Some(ignores) = update.ignore_rules {
            catalogue.ignore_rules = ignores;
        }
        catalogue.revisions.advance(update.changed.as_ref());
    }

    pub fn advance_project_inputs(&self, changed: Option<&BTreeSet<ProjectInput>>) {
        self.catalogue
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .revisions
            .advance(changed);
    }

    pub fn project_snapshot(&self) -> Option<(crate::ProjectAssetDatabase, u64)> {
        let catalogue = self.catalogue();
        Some((catalogue.database.clone(), catalogue.revisions.current))
    }

    pub fn project_inputs_changed(
        &self,
        stamp: u64,
        observed: impl Fn(&ProjectInput) -> bool,
    ) -> bool {
        let catalogue = self.catalogue();
        let revisions = &catalogue.revisions;
        if stamp < revisions.full {
            return true;
        }
        if stamp == revisions.current {
            return false;
        }
        let changed: Vec<_> = revisions
            .changed
            .iter()
            .filter(|(_, revision)| stamp < **revision)
            .map(|(input, _)| input.clone())
            .collect();
        drop(catalogue);
        changed.iter().any(observed)
    }
}

#[cfg(all(test, feature = "hot-reload"))]
#[test]
fn input_observer_runs_outside_catalogue_lock() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("assets")).unwrap();
    let mount = ProjectMount::new(
        nara_core::vfs::DirAssetSource::new(dir.path()).unwrap(),
        AssetSourcePath::new("assets").unwrap(),
        Default::default(),
        None,
    )
    .unwrap();
    let input = ProjectInput::Path(AssetSourcePath::new("assets/test").unwrap());
    mount.advance_project_inputs(Some(&BTreeSet::from([input.clone()])));
    assert!(mount.project_inputs_changed(0, |changed| {
        assert!(mount.catalogue.try_write().is_ok());
        changed == &input
    }));
}

#[cfg(all(test, feature = "hot-reload", any(unix, windows)))]
#[test]
fn ignores_project_watch_path_does_not_follow_directory_symlinks() {
    let dir = tempfile::tempdir().unwrap();
    let assets = dir.path().join("assets");
    let real_ignored = assets.join("ignored_dir");
    let outside = dir.path().join("outside");
    std::fs::create_dir_all(&real_ignored).unwrap();
    std::fs::create_dir(&outside).unwrap();

    let mount = ProjectMount::new(
        nara_core::vfs::DirAssetSource::new(dir.path()).unwrap(),
        AssetSourcePath::new("assets").unwrap(),
        crate::AssetScanOptions {
            ignore_patterns: vec![
                "assets/ignored_dir/".to_owned(),
                "assets/linked_dir/".to_owned(),
            ],
        },
        None,
    )
    .unwrap();

    let linked = mount.directory().root().join("assets").join("linked_dir");
    let real_ignored = mount.directory().root().join("assets").join("ignored_dir");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, &linked).unwrap();
    #[cfg(windows)]
    {
        let linked_arg = nara_core::vfs::strip_verbatim_prefix(&linked);
        let outside_arg = nara_core::vfs::strip_verbatim_prefix(&outside);
        let status = std::process::Command::new("cmd.exe")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(linked_arg.as_os_str())
            .arg(outside_arg.as_os_str())
            .status()
            .unwrap();
        assert!(status.success());
    }

    assert!(mount.ignores_project_watch_path(&real_ignored, false));
    assert!(
        !mount.ignores_project_watch_path(&linked, false),
        "directory-only ignore check must not follow symlinks or junctions"
    );
}

use super::*;

const IMPORT_CAPACITY: usize = 128;

fn validate_asset_path(relative: &str) -> Result<()> {
    VfsPath::new(relative)?;
    anyhow::ensure!(
        relative.split('/').all(|part| !part.starts_with('.')),
        "Asset path contains an invalid segment"
    );
    Ok(())
}

fn safe_asset_directory(project: &EditorProject, folder: &str) -> Result<nara_core::fs::SafeDir> {
    if !folder.is_empty() {
        validate_asset_path(folder)?;
    }
    let mut directory = nara_core::fs::SafeDir::open_root(project.asset_directory())?;
    for segment in folder.split('/').filter(|part| !part.is_empty()) {
        directory = directory.ensure_durable_authored_dir(segment)?;
    }
    Ok(directory)
}

fn asset_destination(folder: &str, filename: &str) -> String {
    if folder.is_empty() {
        filename.to_owned()
    } else {
        format!("{folder}/{filename}")
    }
}

impl Workspace {
    pub(super) fn record_pending_imports(
        &self,
        state: &mut nara_editor_core::editor_ipc::AuthoringEditorState,
    ) {
        for (folder, paths) in self.imports.values() {
            for source in paths.iter() {
                if let Some(name) = source.file_name().and_then(|name| name.to_str()) {
                    let path = asset_destination(folder, name);
                    state.asset_edit(
                        &format!("{}/{path}", self.project.manifest().paths.assets),
                        nara_editor_core::editor_ipc::AuthoringConflictKind::DirtyTab,
                    );
                }
            }
        }
    }

    pub fn create_asset_folder(&mut self, folder: &str) -> Result<()> {
        validate_asset_path(folder)?;
        self.check_asset_write(folder)?;
        safe_asset_directory(&self.project, folder)?.sync_entries()?;
        self.asset_scan_revision += 1;
        self.refresh_assets();
        Ok(())
    }

    pub fn create_asset_document(&mut self, folder: &str, name: &str, prefab: bool) -> Result<()> {
        use nara_asset::{
            AssetMeta, PREFAB_IMPORTER, SCENE_IMPORTER,
            transaction::{AuthoringTransaction, TxOp},
        };
        use nara_core::identity::try_uuid_v7;

        validate_asset_path(name)?;
        anyhow::ensure!(!name.contains('/'), "Asset name must be a single filename");
        let suffix = if prefab { ".prefab.ron" } else { ".scene.ron" };
        let filename = format!("{name}{suffix}");
        let relative = asset_destination(folder, &filename);
        self.check_asset_write(&relative)?;
        let mut directory = safe_asset_directory(&self.project, folder)?;
        let sidecar = format!("{filename}.meta");
        anyhow::ensure!(
            !directory.read_dir()?.iter().any(|entry| {
                let existing = entry.name.to_string_lossy();
                existing.eq_ignore_ascii_case(&filename) || existing.eq_ignore_ascii_case(&sidecar)
            }),
            "Asset already exists: {filename}"
        );
        let id = DocumentId::try_from_uuid(try_uuid_v7()?)?;
        let source = nara_scene::authoring::SceneDocument::new(id)
            .to_ron_for_path(Path::new(&filename), &[])?;
        let importer = if prefab {
            PREFAB_IMPORTER
        } else {
            SCENE_IMPORTER
        };
        let meta =
            AssetMeta::generated(nara_core::AssetId::try_from_uuid(try_uuid_v7()?)?, importer)?;
        let path = format!("{}/{relative}", self.project.manifest().paths.assets);
        let mut tx = AuthoringTransaction::new(self.project.directory())?;
        tx.push(TxOp::WriteFile {
            rel_path: path.clone(),
            bytes: source.into_bytes(),
            overwrite: false,
        });
        tx.push(TxOp::WriteFile {
            rel_path: format!("{path}.meta"),
            bytes: meta.as_ron().as_bytes().to_vec(),
            overwrite: false,
        });
        tx.commit()?;
        let selected = self.selected_asset_id();
        self.project.refresh_assets()?;
        self.update_asset_browser(selected);
        self.refresh_assets();
        Ok(())
    }

    // Count paths until completion is consumed, including running and completed batches.
    pub(crate) fn queue_external_files(&mut self, folder: &str, paths: &[PathBuf]) {
        let mut remaining = IMPORT_CAPACITY
            - self
                .imports
                .values()
                .map(|(_, batch)| batch.len())
                .sum::<usize>();
        let mut seen = std::collections::BTreeSet::new();
        for (dest, batch) in self.imports.values() {
            if dest == folder {
                seen.extend(batch.iter());
            }
        }
        let mut accepted = Vec::new();
        let mut full = false;
        let mut conflicts = Vec::new();
        for source in paths {
            if !seen.insert(source) {
                continue;
            }
            if remaining == 0 {
                full = true;
                break;
            }
            if let Some(name) = source.file_name().and_then(|name| name.to_str())
                && let Err(error) = self.check_asset_write(&asset_destination(folder, name))
            {
                conflicts.push(error);
                continue;
            }
            remaining -= 1;
            accepted.push(source.clone());
        }
        for error in conflicts {
            self.warn(error.to_string());
        }
        if full {
            self.warn(format!(
                "Import queue full ({IMPORT_CAPACITY} files). Retry remaining files after import."
            ));
        }
        if accepted.is_empty() {
            return;
        }
        let paths: std::sync::Arc<[PathBuf]> = accepted.into();
        let batch = paths.clone();
        let project = self.project.clone();
        let dest = folder.to_owned();
        let revision = self.asset_scan_revision;
        let ctx = self.scheduler.submitter().submit(
            JobLane::IoBounded,
            Some("import".into()),
            format!("Import {} files", paths.len()),
            move |job| Background::Import(Box::new(import(project, revision, &dest, &batch, job))),
        );
        if !ctx.cancelled() {
            self.imports
                .insert(ctx.request_id, (folder.to_owned(), paths));
        }
    }

    #[cfg(test)]
    pub fn import_external_files(&mut self, folder: &str, paths: &[PathBuf]) -> Vec<VfsPath> {
        self.queue_external_files(folder, paths);
        self.drain_background_jobs_for_test()
    }

    #[cfg(test)]
    pub(crate) fn drain_background_jobs_for_test(&mut self) -> Vec<VfsPath> {
        self.scheduler.wait_for_lane(JobLane::IoBounded);
        self.apply_jobs().1
    }

    pub(crate) fn poll_jobs(&mut self) -> bool {
        self.apply_jobs().0
    }

    fn apply_jobs(&mut self) -> (bool, Vec<VfsPath>) {
        let mut imported = Vec::new();
        let completions = self.scheduler.poll_completions();
        let changed = !completions.is_empty();
        for completion in completions {
            self.imports.remove(&completion.request_id);
            match completion.result {
                Err(_) => self.warn("Editor worker panicked"),
                Ok(Background::Process | Background::Autosave(Ok(_))) => {}
                Ok(Background::Autosave(Err(error))) => self.warn(error),
                Ok(Background::ToolCache(snapshot)) => {
                    self.tool_status = snapshot;
                    self.report_tool_cache();
                }
                Ok(Background::Import(result)) => {
                    for warning in result.warnings {
                        self.warn(warning);
                    }
                    for path in &result.paths {
                        self.console.line(
                            DiagnosticSeverity::Info,
                            format!("Imported dropped asset: {path}"),
                        );
                    }
                    if !result.paths.is_empty() {
                        if result.revision == self.asset_scan_revision
                            && let Some(project) = result.project
                        {
                            self.project = project;
                            self.selected_asset = result.paths.first().cloned();
                            self.update_asset_browser(self.selected_asset_id());
                        }
                        self.refresh_assets();
                        imported.extend(result.paths);
                    }
                }
            }
        }
        (changed, imported)
    }

    pub(crate) fn show_asset_referrers(&mut self) -> Result<()> {
        let path = self.selected_asset.clone().context("Select an asset")?;
        let refs = self.documents.asset_referrers(
            &self.project,
            &nara_asset::AuthoringRefTarget::Path(path.clone()),
        )?;
        self.info(format!("{} references to {path}", refs.len()));
        for edge in refs {
            let source = edge
                .source_path
                .as_ref()
                .map_or("Untitled", VfsPath::as_str);
            let dirty = if edge.from_unsaved_overlay {
                " · unsaved"
            } else {
                ""
            };
            self.info(format!(
                "{source}{dirty} · {} · {} · {:?}",
                edge.owner, edge.field_path, edge.kind
            ));
        }
        Ok(())
    }

    pub(crate) fn restore_latest_asset(&mut self) -> Result<()> {
        let root = self.project.directory();
        let mut conflict = None;
        for item in nara_editor_core::trashed_assets(root)? {
            self.check_asset_write(&item.path)?;
            match nara_editor_core::restore_trashed_asset(root, &item.key) {
                Ok(path) => {
                    self.info(format!("Restored {path}"));
                    self.asset_files_changed(Some(path));
                    return Ok(());
                }
                Err(error @ nara_editor_core::AssetFileError::Exists(_)) => {
                    conflict.get_or_insert(error);
                }
                Err(error) => return Err(error.into()),
            }
        }
        Err(conflict.context("The project trash is empty")?.into())
    }

    pub fn asset_files_changed(&mut self, selected: Option<VfsPath>) {
        match self.project.rescan_assets() {
            Ok(()) => {
                self.selected_asset = selected;
                self.update_asset_browser(self.selected_asset_id());
            }
            Err(error) => self.warn(format!("Could not refresh Assets: {error}")),
        }
        self.refresh_assets();
        self.request_preview_assets();
    }

    pub fn refresh_assets(&mut self) {
        self.pending_reload_flags |= hot_reload::DISCOVER;
        self.retry_reload_after = None;
        if self.hot_reload.is_none() {
            self.restart_loader();
        }
    }

    pub fn request_preview_assets(&mut self) {
        self.pending_reload_flags |= hot_reload::PREVIEW;
    }

    pub(super) fn selected_asset_id(&self) -> Option<AssetId> {
        self.selected_asset
            .as_ref()
            .and_then(|path| self.project.asset_reference(path))
            .map(|asset| asset.id)
    }

    pub(super) fn update_asset_browser(&mut self, selected: Option<AssetId>) {
        self.assets = self.project.assets();
        self.selected_asset = selected.and_then(|id| self.project.asset_hint(id));
        self.asset_scan_revision = self.asset_scan_revision.wrapping_add(1);
    }
}

pub(super) struct ImportResult {
    paths: Vec<VfsPath>,
    warnings: Vec<String>,
    revision: u64,
    project: Option<EditorProject>,
}

fn import(
    mut project: EditorProject,
    revision: u64,
    folder: &str,
    paths: &[PathBuf],
    job: nara_editor_core::jobs::JobContext,
) -> ImportResult {
    let mut result = ImportResult {
        paths: Vec::new(),
        warnings: Vec::new(),
        revision,
        project: None,
    };
    let mut directory = match safe_asset_directory(&project, folder) {
        Ok(directory) => directory,
        Err(error) => {
            result
                .warnings
                .push(format!("Could not open target asset folder: {error:#}"));
            return result;
        }
    };
    let mut buffer = vec![0; 64 * 1024];
    for (index, source) in paths.iter().enumerate() {
        if job.cancelled() {
            break;
        }
        let mut copy = || -> Result<VfsPath> {
            use std::io::{Read, Write};
            const MAX_DROP_BYTES: usize = 128 * 1024 * 1024;
            let filename = source
                .file_name()
                .and_then(|name| name.to_str())
                .context("Missing UTF-8 filename")?;
            let relative = asset_destination(folder, filename);
            validate_asset_path(&relative)?;
            anyhow::ensure!(!filename.contains(['/', '\\']), "Unsafe filename");
            anyhow::ensure!(
                nara_asset::classify_authoring_filename(filename).is_some(),
                "Unsupported asset file type"
            );
            let sidecar = format!("{filename}.meta");
            anyhow::ensure!(
                !directory.read_dir()?.iter().any(|entry| {
                    let existing = entry.name.to_string_lossy();
                    existing.eq_ignore_ascii_case(filename)
                        || existing.eq_ignore_ascii_case(&sidecar)
                }),
                "Asset already exists"
            );
            let mut reader = nara_core::vfs::open_regular(source)?;
            let expected = reader.metadata()?.len();
            anyhow::ensure!(expected <= MAX_DROP_BYTES as u64, "Asset exceeds 128 MiB");
            let mut staged = directory.stage_file(true)?;
            let mut bytes = 0;
            while !job.cancelled() {
                let count = reader.read(&mut buffer)?;
                if count == 0 {
                    break;
                }
                bytes += count;
                anyhow::ensure!(bytes <= MAX_DROP_BYTES, "Asset exceeds 128 MiB");
                staged.file().write_all(&buffer[..count])?;
                job.set_progress(
                    (index as f32 + (bytes as f32 / expected.max(1) as f32).min(1.))
                        / paths.len() as f32,
                );
            }
            anyhow::ensure!(!job.cancelled(), "Cancelled");
            staged.file().sync_all()?;
            anyhow::ensure!(!job.cancelled(), "Cancelled");
            project
                .publish_gate()
                .publish(|| staged.publish(filename, false))?;
            Ok(VfsPath::new(&relative)?)
        };
        match copy() {
            Ok(path) => result.paths.push(path),
            Err(error) => result
                .warnings
                .push(format!("Skipped {}: {error:#}", source.display())),
        }
        job.set_progress((index + 1) as f32 / paths.len() as f32);
    }
    if !result.paths.is_empty() {
        if let Err(error) = directory.sync_entries() {
            result
                .warnings
                .push(format!("Could not sync asset folder: {error}"));
        }
        if job.cancelled() {
            return result;
        }
        match project.refresh_assets() {
            Ok(()) => result.project = Some(project),
            Err(error) => result
                .warnings
                .push(format!("Could not index assets: {error}")),
        }
    }
    result
}

#[cfg(test)]
#[test]
fn retiring_after_the_last_cancel_check_blocks_file_and_sidecar_publication() {
    let (_root, mut ws) = super::fixture();
    let mut old = ws.project.clone();
    let gate = old.publish_gate().clone();
    let input = old.asset_directory().join("pending.png");
    std::fs::write(&input, b"pending").unwrap();
    let output = old.asset_directory().join("retired.png");
    let dir = nara_core::fs::SafeDir::open_root(old.asset_directory()).unwrap();
    let mut staged = dir.stage_file(true).unwrap();
    ws.shutdown();
    assert!(
        gate.publish(|| staged.publish("retired.png", false))
            .is_err()
    );
    assert!(old.refresh_assets().is_err());
    assert!(!output.exists());
    assert!(!input.with_extension("png.meta").exists());
}

#[cfg(test)]
#[test]
fn import_bursts_are_bounded_and_coalesced_by_destination_and_source() {
    let (_root, mut ws) = super::fixture();
    let sources: Vec<_> = (0..IMPORT_CAPACITY * 2)
        .map(|i| PathBuf::from(format!("missing-{i}.png")))
        .collect();
    for _ in 0..100 {
        ws.queue_external_files("", &sources[..1]);
    }
    ws.queue_external_files("other", &sources[..1]);
    ws.queue_external_files("", &sources);
    assert_eq!(ws.imports.len(), 3);
    assert_eq!(
        ws.imports.values().map(|(_, p)| p.len()).sum::<usize>(),
        IMPORT_CAPACITY
    );
    ws.drain_background_jobs_for_test();
    assert!(ws.imports.is_empty());
}

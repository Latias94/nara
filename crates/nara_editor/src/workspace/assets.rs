use super::*;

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
        directory = directory.ensure_authored_dir(segment)?;
    }
    Ok(directory)
}

impl Workspace {
    pub fn create_asset_folder(&mut self, folder: &str) -> Result<()> {
        validate_asset_path(folder)?;
        safe_asset_directory(&self.project, folder)?.sync_entries()?;
        self.asset_scan_revision += 1;
        self.refresh_assets();
        Ok(())
    }

    pub fn create_asset_document(&mut self, folder: &str, name: &str, prefab: bool) -> Result<()> {
        use std::io::Write as _;

        validate_asset_path(name)?;
        anyhow::ensure!(!name.contains('/'), "Asset name must be a single filename");
        let suffix = if prefab { ".prefab.ron" } else { ".scene.ron" };
        let filename = format!("{name}{suffix}");
        let mut directory = safe_asset_directory(&self.project, folder)?;
        let sidecar = format!("{filename}.meta");
        anyhow::ensure!(
            !directory.read_dir()?.iter().any(|entry| {
                let existing = entry.name.to_string_lossy();
                existing.eq_ignore_ascii_case(&filename) || existing.eq_ignore_ascii_case(&sidecar)
            }),
            "Asset already exists: {filename}"
        );
        let id = DocumentId::try_from_uuid(uuid::Uuid::new_v4())?;
        let source = nara_scene::authoring::SceneDocument::new(id)
            .to_ron_for_path(Path::new(&filename), &[])?;
        let mut staged = directory.stage_file(true)?;
        staged.file().write_all(source.as_bytes())?;
        staged.file().sync_all()?;
        staged.publish(&filename, false)?;
        directory.sync_entries()?;
        let selected = self.selected_asset_id();
        self.project.refresh_assets()?;
        self.update_asset_browser(selected);
        self.refresh_assets();
        Ok(())
    }

    /// Safely imports externally dropped OS files into `folder` under the project's `assets/` root.
    pub fn import_external_files(&mut self, folder: &str, paths: &[PathBuf]) -> Vec<VfsPath> {
        use std::io::Write as _;

        const MAX_DROP_BYTES: usize = 128 * 1024 * 1024;

        let mut directory = match safe_asset_directory(&self.project, folder) {
            Ok(dir) => dir,
            Err(error) => {
                self.warn(format!("Could not open target asset folder: {error:#}"));
                return Vec::new();
            }
        };
        let mut imported = Vec::new();
        for source in paths {
            let Some(name_os) = source.file_name() else {
                self.warn("Skipped dropped file with no filename");
                continue;
            };
            let Some(filename) = name_os.to_str() else {
                self.warn("Skipped dropped file with non-UTF-8 filename");
                continue;
            };
            let relative = if folder.is_empty() {
                filename.to_owned()
            } else {
                format!("{folder}/{filename}")
            };
            if filename.contains('/')
                || filename.contains('\\')
                || validate_asset_path(&relative).is_err()
            {
                self.warn(format!("Rejected unsafe dropped filename: {filename}"));
                continue;
            }
            if nara_asset::classify_authoring_filename(filename).is_none() {
                self.warn(format!("Skipped unsupported asset file type: {filename}"));
                continue;
            }
            let existing = match directory.read_dir() {
                Ok(entries) => entries,
                Err(error) => {
                    self.warn(format!("Could not inspect asset folder: {error:#}"));
                    break;
                }
            };
            let sidecar = format!("{filename}.meta");
            if existing.iter().any(|entry| {
                let existing_name = entry.name.to_string_lossy();
                existing_name.eq_ignore_ascii_case(filename)
                    || existing_name.eq_ignore_ascii_case(&sidecar)
            }) {
                self.warn(format!(
                    "Skipped conflicting asset already in folder: {filename}"
                ));
                continue;
            }
            let mut reader = match nara_core::vfs::open_regular(source) {
                Ok(file) => file,
                Err(error) => {
                    self.warn(format!(
                        "Skipped unreadable dropped file {filename}: {error}"
                    ));
                    continue;
                }
            };
            let bytes = match nara_core::vfs::read_bounded(&mut reader, MAX_DROP_BYTES) {
                Ok(bytes) => bytes,
                Err(error) => {
                    self.warn(format!("Failed to read dropped file {filename}: {error}"));
                    continue;
                }
            };
            let write_result = (|| -> Result<()> {
                let mut staged = directory.stage_file(true)?;
                staged.file().write_all(&bytes)?;
                staged.file().sync_all()?;
                staged.publish(filename, false)?;
                Ok(())
            })();
            match write_result {
                Ok(()) => {
                    if let Ok(vfs_path) = VfsPath::new(&relative) {
                        imported.push(vfs_path);
                    }
                    self.console.line(
                        DiagnosticSeverity::Info,
                        format!("Imported dropped asset: {relative}"),
                    );
                }
                Err(error) => {
                    self.warn(format!("Failed to import {filename}: {error:#}"));
                }
            }
        }
        if !imported.is_empty() {
            let _ = directory.sync_entries();
            let _ = self.project.refresh_assets();
            self.selected_asset = imported.first().cloned();
            let selected = self.selected_asset_id();
            self.update_asset_browser(selected);
            self.asset_scan_revision += 1;
            self.refresh_assets();
        }
        imported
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

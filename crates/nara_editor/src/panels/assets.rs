use std::collections::{BTreeMap, HashMap};

use fret_core::UiValue;
use fret_data::DataStore;
use nara_core::vfs::VfsPath;
use nara_editor_core::AssetKind;

use super::{get_str, list, obj, set_bool, set_i64, set_str, set_value};
use crate::{viewport::ViewportMode, workspace::Workspace};

mod thumbnails;

const PAGE_SIZE: usize = 200;

pub const ASSET_DRAG_KIND: i64 = 0x4E41_5241;

#[derive(Default)]
pub struct AssetsPanel {
    #[cfg(test)]
    pub(crate) rebuilds: usize,
    thumbnails: thumbnails::Thumbnails,
    pending: Option<(VfsPath, nara_core::AssetId)>,
    key_to_path: HashMap<u64, VfsPath>,
    folder_key_to_path: HashMap<u64, String>,
    current_folder: String,
    last_folder: String,
    sort: &'static str,
    descending: bool,
    resort: bool,
    offset: usize,
    more: bool,
    page_changed: bool,
    pub(crate) reveal: bool,
    folders: BTreeMap<String, usize>,
    folders_override: Option<bool>,
    last_scan_revision: u64,
    last_thumbnail_revision: u64,
    last_query: String,
    last_type_filter: String,
    last_mode: Option<ViewportMode>,
    last_selected: Option<VfsPath>,
}

impl AssetsPanel {
    fn sync_sorted(&self, store: &mut DataStore) {
        let column = if self.sort.is_empty() {
            "label"
        } else {
            self.sort
        };
        set_str(store, "nara.assets.sort", column);
        set_bool(store, "nara.assets.descending", self.descending);
        let Some(tiles) = store
            .find_path("nara.assets.tiles")
            .and_then(|p| store.get(p))
            .and_then(UiValue::as_list)
        else {
            return;
        };
        let mut sorted = tiles.to_vec();
        let column = if column == "label" { "name" } else { column };
        sorted.sort_by_cached_key(|row| {
            row.as_object()
                .and_then(|obj| obj.get(column))
                .and_then(UiValue::as_str)
                .unwrap_or_default()
                .to_lowercase()
        });
        if self.descending {
            sorted.reverse();
        }
        set_value(store, "nara.assets.sorted", list(sorted));
    }
    pub fn sort_by(&mut self, column: &str) {
        let Some(column) = ["label", "kind", "dimensions", "path"]
            .into_iter()
            .find(|key| *key == column)
        else {
            return;
        };
        self.descending = self.sort == column && !self.descending;
        self.sort = column;
        self.resort = true;
    }
    pub(crate) fn turn_page(&mut self, forward: bool) -> bool {
        if self.page_changed {
            return false;
        }
        match forward {
            true if self.more => self.offset += PAGE_SIZE,
            false if self.offset != 0 => self.offset -= PAGE_SIZE,
            _ => return false,
        }
        self.page_changed = true;
        true
    }

    pub fn seed(store: &mut DataStore) {
        set_str(store, "nara.assets.impact", "");
        set_value(store, "nara.assets.commands", list([]));
        set_str(store, "nara.assets.sort", "label");
        set_bool(store, "nara.assets.descending", false);
        set_str(store, "nara.assets.operation", "");
        set_str(store, "nara.assets.filename", "");
        set_str(store, "nara.assets.query", "");
        set_str(store, "nara.assets.type_filter", "all");
        set_value(
            store,
            "nara.assets.breadcrumbs",
            list([obj([("id", UiValue::U64(0)), ("label", "Assets".into())])]),
        );
        set_str(store, "nara.assets.delivery_summary", "");
        set_bool(store, "nara.assets.back", false);
        set_bool(store, "nara.assets.more", false);
        set_i64(store, "nara.assets.drag_kind", ASSET_DRAG_KIND);
        set_value(store, "nara.assets.tiles", list([]));
        set_value(store, "nara.assets.sorted", list([]));
        set_value(store, "nara.assets.folders", list([]));
        set_bool(store, "nara.assets.folders_open", false);
        set_str(store, "nara.assets.selected_label", "");
        set_bool(store, "nara.assets.can_open_selected", false);
        set_bool(store, "nara.assets.can_place_selected", false);
        set_value(store, "nara.assets.selected_key", UiValue::U64(0));
    }

    pub fn path_for_key(&self, key: u64) -> Option<&VfsPath> {
        self.key_to_path.get(&key)
    }

    pub fn current_folder(&self) -> &str {
        &self.current_folder
    }

    /// Whether the Assets folder sidebar should be open (explicit user override, else auto when
    /// at least one subfolder exists alongside the root Assets entry).
    pub fn folders_open(&self) -> bool {
        self.folders_override.unwrap_or(!self.folders.is_empty())
    }

    pub fn toggle_folders(&mut self, store: &mut DataStore) {
        let next = !self.folders_open();
        self.folders_override = Some(next);
        set_bool(store, "nara.assets.folders_open", next);
    }

    pub fn set_folder_by_index(&mut self, index: u64) {
        if index == 0 {
            self.current_folder.clear();
        } else {
            let parts: Vec<&str> = self
                .current_folder
                .split('/')
                .filter(|s| !s.is_empty())
                .take(index as usize)
                .collect();
            self.current_folder = parts.join("/");
        }
    }

    pub fn set_folder_by_key(&mut self, key: u64) {
        if key == 0 {
            self.current_folder.clear();
        } else if let Some(folder) = self.folder_key_to_path.get(&key) {
            self.current_folder.clone_from(folder);
        }
    }

    pub fn create_asset(&self, workspace: &mut Workspace, kind: &str) -> bool {
        let (base, prefab) = match kind {
            "scene" => ("NewScene", false),
            "prefab" => ("NewPrefab", true),
            "folder" => {
                let mut name = "NewFolder".to_owned();
                let mut suffix = 2;
                while workspace
                    .project
                    .asset_directory()
                    .join(self.current_folder.as_str())
                    .join(&name)
                    .exists()
                {
                    name = format!("NewFolder{suffix}");
                    suffix += 1;
                }
                return match workspace
                    .create_asset_folder(&join_folder(&self.current_folder, &name))
                {
                    Ok(()) => true,
                    Err(error) => {
                        workspace.warn(format!("Could not create folder: {error:#}"));
                        false
                    }
                };
            }
            _ => return false,
        };
        let mut name = base.to_owned();
        let suffix = if prefab { ".prefab.ron" } else { ".scene.ron" };
        let mut number = 2;
        while workspace
            .project
            .asset_directory()
            .join(self.current_folder.as_str())
            .join(format!("{name}{suffix}"))
            .exists()
        {
            name = format!("{base}{number}");
            number += 1;
        }
        match workspace.create_asset_document(&self.current_folder, &name, prefab) {
            Ok(()) => true,
            Err(error) => {
                workspace.warn(format!("Could not create asset: {error:#}"));
                false
            }
        }
    }

    pub fn manage(&mut self, store: &mut DataStore, ws: &mut Workspace, action: &str) {
        if let Err(error) = self.edit_file(store, ws, action) {
            ws.warn(format!("Asset action failed: {error:#}"));
        }
    }

    fn edit_file(
        &mut self,
        store: &mut DataStore,
        ws: &mut Workspace,
        action: &str,
    ) -> anyhow::Result<()> {
        use nara_editor_core::{delete_project_asset, rename_project_asset};

        let Some(path) = ws.selected_asset.clone() else {
            return Ok(());
        };
        let asset = ws
            .project
            .asset_reference(&path)
            .ok_or_else(|| anyhow::anyhow!("Refresh Assets and select a file"))?;
        let relative = path.as_str();
        let (folder, name) = relative.rsplit_once('/').unwrap_or(("", relative));
        if action == "duplicate" {
            self.pending = None;
            set_str(store, "nara.assets.operation", "");
            ws.check_asset_write(relative)?;
            let dst = duplicate_destination(ws.project.asset_directory(), folder, name)?;
            ws.check_asset_write(dst.as_str())?;
            ws.project.duplicate_project_asset(relative, dst.as_str())?;
            ws.info(format!("Duplicated {relative} to {dst}"));
            ws.asset_files_changed(Some(dst));
            return Ok(());
        }
        let target = (path.clone(), asset.id);
        if action == "preview" || action == "rename" {
            let new = if action == "preview" {
                VfsPath::new(join_folder(
                    folder,
                    get_str(store, "nara.assets.filename").unwrap_or(""),
                ))?
            } else {
                path.clone()
            };
            let report = ws
                .documents
                .preview_asset_move(&ws.project, asset.id, &new)?;
            let unsaved = report
                .exact_refs
                .iter()
                .chain(&report.hint_refs)
                .chain(&report.heuristic_refs)
                .filter(|e| e.from_unsaved_overlay)
                .count();
            let conflict = if report.target_path_conflict.is_some() {
                " · Destination occupied"
            } else {
                ""
            };
            let impact = format!(
                "{} exact · {} hints · {} text · {unsaved} unsaved · {} opaque{conflict}",
                report.exact_refs.len(),
                report.hint_refs.len(),
                report.heuristic_refs.len(),
                report.unknown_opaque_docs.len()
            );
            set_str(store, "nara.assets.impact", impact);
            if action == "preview" {
                return Ok(());
            }
        }
        if matches!(action, "rename" | "delete") {
            self.pending = Some(target);
            set_str(store, "nara.assets.operation", action);
            set_str(store, "nara.assets.filename", name);
            return Ok(());
        }
        let operation = get_str(store, "nara.assets.operation")
            .unwrap_or("")
            .to_owned();
        set_str(store, "nara.assets.operation", "");
        if self.pending.take() != Some(target) || action != "confirm" {
            return Ok(());
        }
        anyhow::ensure!(
            !ws.tabs.iter().any(|tab| tab.opened_asset == Some(asset.id)),
            "Close the open document before changing {relative}"
        );
        let root = ws.project.directory();
        let current = nara_editor_core::AssetImportDraft::load(root, relative)?;
        anyhow::ensure!(
            current.meta().id() == asset.id,
            "The asset changed on disk. Refresh Assets and try again."
        );
        match operation.as_str() {
            "rename" => {
                let filename = get_str(store, "nara.assets.filename").unwrap_or("");
                let new = VfsPath::new(join_folder(folder, filename))?;
                ws.check_asset_write(relative)?;
                ws.check_asset_write(new.as_str())?;
                rename_project_asset(root, relative, new.as_str())?;
                ws.info(format!("Renamed {relative} to {new}"));
                ws.asset_files_changed(Some(new));
            }
            "delete" => {
                let refs = ws.documents.asset_referrers(
                    &ws.project,
                    &nara_asset::AuthoringRefTarget::AssetId(asset.id),
                )?;
                if let Some(edge) = refs.iter().find(|e| {
                    e.from_unsaved_overlay
                        || e.kind == nara_asset::AuthoringRefKind::ExactStructured
                }) {
                    anyhow::bail!(
                        "Delete blocked by {} · {}",
                        edge.source_path
                            .as_ref()
                            .map_or("Untitled", VfsPath::as_str),
                        edge.field_path
                    );
                }
                ws.check_asset_write(relative)?;
                delete_project_asset(root, relative, false)?;
                ws.info(format!(
                    "Moved {relative} and its import settings to project trash"
                ));
                ws.asset_files_changed(None);
            }
            _ => {}
        }
        Ok(())
    }

    pub fn sync(&mut self, store: &mut DataStore, workspace: &Workspace, force: bool) {
        self.sync_mode(store, workspace, force, ViewportMode::TwoD);
    }
    pub fn sync_mode(
        &mut self,
        store: &mut DataStore,
        workspace: &Workspace,
        force: bool,
        mode: ViewportMode,
    ) {
        if std::mem::take(&mut self.reveal) {
            self.current_folder.clear();
            set_str(
                store,
                "nara.assets.query",
                workspace
                    .selected_asset
                    .as_ref()
                    .map_or("", VfsPath::as_str),
            );
            set_str(store, "nara.assets.type_filter", "all");
        }
        let query = get_str(store, "nara.assets.query")
            .unwrap_or("")
            .trim()
            .to_lowercase();
        let type_filter = get_str(store, "nara.assets.type_filter")
            .unwrap_or("all")
            .to_owned();
        let scan_rev = workspace.asset_scan_revision;
        if self.last_selected != workspace.selected_asset || self.last_scan_revision != scan_rev {
            self.pending = None;
            set_str(store, "nara.assets.operation", "");
        }
        let atlases_changed = self.thumbnails.sync_atlases(workspace);
        let reset_page = self.last_mode.is_none()
            || self.last_scan_revision != scan_rev
            || self.last_query != query
            || self.last_type_filter != type_filter
            || self.last_folder != self.current_folder;
        if reset_page {
            self.offset = 0;
        }
        let new_view = std::mem::take(&mut self.page_changed)
            || reset_page
            || self.last_thumbnail_revision != workspace.thumbnail_revision
            || atlases_changed;
        if !force
            && !self.resort
            && !new_view
            && self.last_mode == Some(mode)
            && self.last_selected == workspace.selected_asset
        {
            return;
        }
        if self.last_mode.is_none() || self.last_scan_revision != scan_rev {
            self.folders = discover_folders(workspace);
            if !self.current_folder.is_empty() && !self.folders.contains_key(&self.current_folder) {
                self.current_folder.clear();
            }
        }
        #[cfg(test)]
        {
            self.rebuilds += 1;
        }
        self.last_mode = Some(mode);
        self.last_scan_revision = scan_rev;
        self.last_thumbnail_revision = workspace.thumbnail_revision;
        self.last_query.clone_from(&query);
        self.last_type_filter.clone_from(&type_filter);
        self.last_folder.clone_from(&self.current_folder);
        self.last_selected = workspace.selected_asset.clone();

        let mut breadcrumbs = vec![obj([("id", UiValue::U64(0)), ("label", "Assets".into())])];
        for (idx, part) in self
            .current_folder
            .split('/')
            .filter(|s| !s.is_empty())
            .enumerate()
        {
            breadcrumbs.push(obj([
                ("id", UiValue::U64((idx + 1) as u64)),
                ("label", part.into()),
            ]));
        }
        set_value(store, "nara.assets.breadcrumbs", list(breadcrumbs));

        self.folder_key_to_path.clear();
        let mut folder_rows = vec![obj([
            ("id", UiValue::U64(0)),
            ("label", "Assets".into()),
            ("depth", UiValue::I64(0)),
            (
                "count",
                UiValue::I64(workspace.assets.entries().len() as i64),
            ),
            ("active", UiValue::Bool(self.current_folder.is_empty())),
        ])];
        for (index, (folder, count)) in self.folders.iter().enumerate() {
            let key = index as u64 + 1;
            self.folder_key_to_path.insert(key, folder.clone());
            let label = folder.rsplit('/').next().unwrap_or(folder);
            folder_rows.push(obj([
                ("id", UiValue::U64(key)),
                ("label", label.to_string().into()),
                ("depth", UiValue::I64(folder.split('/').count() as i64)),
                ("count", UiValue::I64(*count as i64)),
                ("active", UiValue::Bool(self.current_folder == *folder)),
            ]));
        }
        set_value(store, "nara.assets.folders", list(folder_rows));
        set_bool(store, "nara.assets.folders_open", self.folders_open());

        self.key_to_path.clear();
        if new_view {
            self.thumbnails.cancel();
        }
        if let Some(wake) = workspace.wake_callback() {
            self.set_thumbnail_wake(wake);
        }
        let folder_prefix = format!("{}/", self.current_folder);
        // The unfiltered grid already has an exact total. Slice it before classifying
        // assets so paging through the project visits each entry only once.
        let entries = workspace.assets.entries();
        let unfiltered = self.current_folder.is_empty() && query.is_empty() && type_filter == "all";
        let (start, end) = if unfiltered {
            (
                self.offset.min(entries.len()),
                (self.offset + PAGE_SIZE).min(entries.len()),
            )
        } else {
            (0, entries.len())
        };
        let mut matched = start;
        let mut tiles = Vec::with_capacity(PAGE_SIZE.min(workspace.assets.entries().len()));
        let mut selected_key = 0u64;
        let mut selected_label = String::new();
        let mut can_open_selected = false;
        let mut can_place_selected = false;

        for (index, entry) in entries.iter().enumerate().take(end).skip(start) {
            let path_str = entry.path.as_str();
            if !self.current_folder.is_empty() && !path_str.starts_with(&folder_prefix) {
                continue;
            }
            if !query.is_empty() && !path_str.to_lowercase().contains(&query) {
                continue;
            }
            let key = (index as u64) + 1;
            let selected = workspace.selected_asset.as_ref() == Some(&entry.path);
            let kind = AssetKind::of(&entry.path);
            let kind_label = match kind {
                AssetKind::Scene => "Scene",
                AssetKind::Prefab => "Prefab",
                AssetKind::Image => "Image",
                AssetKind::File => file_label(path_str),
            };
            if !asset_type_matches(&type_filter, kind_label) {
                continue;
            }
            // Keep the original asset index as the drag key, even on filtered pages.
            // Only visible entries participate in thumbnail work and Fret projection.
            matched += 1;
            if matched <= self.offset || tiles.len() == PAGE_SIZE {
                continue;
            }
            self.key_to_path.insert(key, entry.path.clone());
            let can_open =
                matches!(kind, AssetKind::Scene | AssetKind::Prefab) || is_animation(&entry.path);
            let can_place =
                match mode {
                    ViewportMode::TwoD => {
                        kind == AssetKind::Image
                            && nara_editor_viewport_wgpu::assets::supports_image(path_str)
                    }
                    ViewportMode::ThreeD => workspace
                        .project
                        .asset_reference(&entry.path)
                        .is_some_and(|asset| {
                            matches!(
                                workspace.project.asset_importer(asset.id),
                                Some(nara_asset::MODEL_IMPORTER | nara_asset::PREFAB_IMPORTER)
                            )
                        }),
                };
            let file_label = path_str.rsplit('/').next().unwrap_or(path_str);
            if selected {
                selected_key = key;
                selected_label =
                    if mode == ViewportMode::TwoD && kind == AssetKind::Image && !can_place {
                        format!("{path_str} · Unsupported image preview format.")
                    } else {
                        path_str.to_owned()
                    };
                can_open_selected = can_open;
                can_place_selected = can_place;
            }
            let dimensions = self.thumbnails.preview(
                workspace,
                entry.id,
                path_str,
                tiles.len(),
                force || new_view,
            );
            tiles.push(obj([
                ("dimensions", dimensions.into()),
                ("id", UiValue::U64(key)),
                ("label", file_label.into()),
                ("name", file_label.into()),
                ("kind", kind_label.into()),
                (
                    "icon",
                    if kind_label.to_ascii_lowercase().contains("shader") {
                        "Shader"
                    } else {
                        kind_label
                    }
                    .into(),
                ),
                ("path", path_str.into()),
                ("selected", UiValue::Bool(selected)),
                ("can_open", UiValue::Bool(can_open)),
                ("can_place", UiValue::Bool(can_place)),
            ]));
        }

        if unfiltered {
            matched = entries.len();
        }
        self.more = matched > self.offset + tiles.len();
        set_bool(store, "nara.assets.more", self.more);
        set_bool(store, "nara.assets.back", self.offset != 0);
        let summary = if self.more || self.offset != 0 {
            format!(
                "{}–{} of {matched} assets",
                self.offset + 1,
                self.offset + tiles.len()
            )
        } else if matched == 1 {
            "1 asset".to_owned()
        } else {
            format!("{matched} assets")
        };
        set_str(store, "nara.assets.delivery_summary", summary);
        self.thumbnails.submit();
        self.resort = false;
        set_value(store, "nara.assets.tiles", list(tiles));
        self.sync_sorted(store);
        set_str(store, "nara.assets.selected_label", selected_label);
        set_bool(store, "nara.assets.can_open_selected", can_open_selected);
        set_bool(store, "nara.assets.can_place_selected", can_place_selected);
        set_value(
            store,
            "nara.assets.selected_key",
            UiValue::U64(selected_key),
        );
    }
}

fn join_folder(folder: &str, name: &str) -> String {
    if folder.is_empty() {
        name.to_owned()
    } else {
        format!("{folder}/{name}")
    }
}

fn asset_type_matches(filter: &str, kind: &str) -> bool {
    match filter {
        "scenes" => kind == "Scene",
        "prefabs" => kind == "Prefab",
        "models" => kind == "Model",
        "audio" => kind == "Audio",
        "ui" => matches!(kind, "UI" | "UI shader"),
        "other" => !matches!(
            kind,
            "Scene" | "Prefab" | "Model" | "Audio" | "UI" | "UI shader"
        ),
        _ => true,
    }
}

fn discover_folders(workspace: &Workspace) -> BTreeMap<String, usize> {
    let mut folders = BTreeMap::new();
    if let Ok(root) = nara_core::fs::SafeDir::open_root(workspace.project.asset_directory()) {
        let mut pending = vec![(String::new(), root)];
        while let Some((parent, mut directory)) = pending.pop() {
            let Ok(entries) = directory.read_dir() else {
                continue;
            };
            for entry in entries {
                let Some(name) = entry.name.to_str() else {
                    continue;
                };
                if !entry.is_dir || name.starts_with('.') {
                    continue;
                }
                let Ok(child) = directory.open_dir(name) else {
                    continue;
                };
                let path = join_folder(&parent, name);
                folders.entry(path.clone()).or_default();
                pending.push((path, child));
            }
        }
    }
    for entry in workspace.assets.entries() {
        let parts: Vec<_> = entry.path.as_str().split('/').collect();
        for index in 1..parts.len() {
            *folders.entry(parts[..index].join("/")).or_default() += 1;
        }
    }
    folders
}

fn duplicate_destination(
    root: &std::path::Path,
    folder: &str,
    name: &str,
) -> anyhow::Result<VfsPath> {
    let mut dir = nara_core::fs::SafeDir::open_root(root)?;
    for component in folder.split('/').filter(|part| !part.is_empty()) {
        dir = dir.open_dir(component)?;
    }
    let occupied: std::collections::HashSet<_> = dir
        .read_dir()?
        .into_iter()
        .map(|entry| entry.name.to_string_lossy().to_ascii_lowercase())
        .collect();
    let split = nara_asset::classify_authoring_filename(name).map_or_else(
        || name.rfind('.').unwrap_or(name.len()),
        |rule| name.len() - rule.suffix().len() - 1,
    );
    let (stem, suffix) = name.split_at(split);
    let mut candidate = format!("{stem}-copy{suffix}");
    let mut number = 2;
    loop {
        let key = candidate.to_ascii_lowercase();
        if !occupied.contains(&key) && !occupied.contains(&format!("{key}.meta")) {
            return Ok(VfsPath::new(join_folder(folder, &candidate))?);
        }
        candidate = format!("{stem}-copy-{number}{suffix}");
        number += 1;
    }
}

pub(crate) fn is_animation(path: &VfsPath) -> bool {
    matches!(file_label(path.as_str()), "Anim" | "Flipbook")
}
fn file_label(path: &str) -> &'static str {
    use nara_asset::*;
    let Some(SuffixClassification::Importer { importer, .. }) = classify_authoring_filename(path)
    else {
        return "File";
    };
    match importer {
        MODEL_IMPORTER => "Model",
        PROPERTY_ANIMATION_IMPORTER => "Anim",
        SPRITE_ANIMATION_IMPORTER => "Flipbook",
        AUDIO_IMPORTER | AUDIO_MIX_IMPORTER => "Audio",
        MATERIAL_2D_IMPORTER | MATERIAL_3D_IMPORTER => "Material",
        SHADER_2D_IMPORTER => "2D shader",
        SHADER_3D_IMPORTER => "3D shader",
        POST_PROCESS_SHADER_IMPORTER => "Post shader",
        COMPUTE_SHADER_IMPORTER => "Compute shader",
        FRET_SHADER_IMPORTER => "UI shader",
        SHADER_LIB_IMPORTER => "Shader library",
        FRET_DOCUMENT_IMPORTER => "UI",
        _ => "File",
    }
}

#[cfg(test)]
#[test]
fn importer_labels_and_placement_follow_canonical_classification() {
    use nara_editor_viewport_wgpu::assets::supports_image;
    assert_eq!(file_label("step.compute.wesl"), "Compute shader");
    assert_eq!(file_label("step.compute.wgsl"), "Compute shader");
    for filename in ["mesh.obj", "mesh.ply", "mesh.stl"] {
        assert_eq!(file_label(filename), "Model");
    }
    assert_eq!(file_label("song.opus"), "Audio");
    assert_eq!(file_label("fx.3d.wesl"), "3D shader");
    assert_eq!(file_label("fx.ui.wgsl"), "UI shader");
    assert_eq!(file_label("library.wgsl"), "Shader library");
    assert!(supports_image("sprite.PNG"));
    assert!(supports_image("sprite.ktx2"));
    assert!(supports_image("photo.jpg"));
    assert!(supports_image("photo.JPEG"));
    assert!(supports_image("sprite.webp"));
    assert!(!supports_image("concept.psd"));
    assert!(!supports_image("legacy.bmp"));
    assert!(!supports_image("sky.hdr"));
    assert!(!supports_image("sky.exr"));
}

#[test]
fn type_filters_remain_composable_with_the_asset_query() {
    assert!(asset_type_matches("all", "Scene"));
    assert!(asset_type_matches("scenes", "Scene"));
    assert!(!asset_type_matches("scenes", "Prefab"));
    assert!(asset_type_matches("models", "Model"));
    assert!(asset_type_matches("ui", "UI shader"));
    assert!(!asset_type_matches("ui", "3D shader"));
    assert!(!asset_type_matches("other", "UI shader"));
    assert!(asset_type_matches("other", "Material"));
    assert_eq!(join_folder("environment", "props"), "environment/props");
}

#[cfg(test)]
#[test]
fn list_sort_preserves_grid_order_and_drag_identity() {
    let mut store = DataStore::new();
    AssetsPanel::seed(&mut store);
    let rows = list(
        [("Zebra", 1u64), ("Apple", 2)]
            .map(|(label, key)| obj([("name", label.into()), ("id", UiValue::U64(key))])),
    );
    set_value(&mut store, "nara.assets.tiles", rows.clone());
    let mut panel = AssetsPanel::default();
    for key in [2u64, 1] {
        panel.sort_by("label");
        panel.sync_sorted(&mut store);
        let sorted = store
            .get(store.find_path("nara.assets.sorted").unwrap())
            .unwrap()
            .as_list()
            .unwrap();
        assert_eq!(sorted[0].as_object().unwrap()["id"].as_u64(), Some(key));
        assert_eq!(
            store.get(store.find_path("nara.assets.tiles").unwrap()),
            Some(&rows)
        );
    }
}

#[test]
fn duplicate_names_keep_compound_suffix_and_skip_orphan_sidecars() {
    let tmp = tempfile::tempdir().unwrap();
    for suffix in [
        "png",
        "3d.wesl",
        "mat2d.ron",
        "SCENE.RON",
        "prefab.ron",
        "bin",
    ] {
        let name = format!("hero.{suffix}");
        let first = format!("hero-copy.{suffix}");
        assert_eq!(
            duplicate_destination(tmp.path(), "", &name)
                .unwrap()
                .as_str(),
            first
        );
        std::fs::write(tmp.path().join(format!("{first}.meta")), []).unwrap();
        assert_eq!(
            duplicate_destination(tmp.path(), "", &name)
                .unwrap()
                .as_str(),
            format!("hero-copy-2.{suffix}")
        );
    }
}

#[cfg(test)]
#[test]
fn folder_toggle_persists_across_folder_count_transitions_and_resets_on_project_switch() {
    let (project, mut ws) = crate::workspace::fixture();
    let mut panel = AssetsPanel::default();
    let mut store = DataStore::new();
    AssetsPanel::seed(&mut store);

    // 1. Flat project (1 root folder) defaults closed.
    panel.sync(&mut store, &ws, true);
    assert_eq!(
        crate::panels::get_bool(&store, "nara.assets.folders_open"),
        Some(false)
    );

    // 2. User explicitly toggles open.
    panel.toggle_folders(&mut store);
    assert_eq!(
        crate::panels::get_bool(&store, "nara.assets.folders_open"),
        Some(true)
    );

    // 3. Adding a second folder must KEEP it open (no XOR inversion).
    let sub = project.path().join("assets/props");
    std::fs::create_dir_all(&sub).unwrap();
    ws.asset_files_changed(None);
    panel.sync(&mut store, &ws, true);
    assert_eq!(
        crate::panels::get_bool(&store, "nara.assets.folders_open"),
        Some(true)
    );

    // 4. Deleting back to 1 folder must KEEP user's open choice.
    std::fs::remove_dir(&sub).unwrap();
    ws.asset_files_changed(None);
    panel.sync(&mut store, &ws, true);
    assert_eq!(
        crate::panels::get_bool(&store, "nara.assets.folders_open"),
        Some(true)
    );

    // 5. Project switch clears override back to auto.
    panel.reset_project();
    panel.sync(&mut store, &ws, true);
    assert_eq!(
        crate::panels::get_bool(&store, "nara.assets.folders_open"),
        Some(false)
    );

    // 6. Reverse direction: multi-folder defaults open -> user closes -> stays closed 2->1->2 -> reset reopens.
    std::fs::create_dir_all(&sub).unwrap();
    ws.asset_files_changed(None);
    panel.sync(&mut store, &ws, true);
    assert_eq!(
        crate::panels::get_bool(&store, "nara.assets.folders_open"),
        Some(true)
    );
    panel.toggle_folders(&mut store);
    assert_eq!(
        crate::panels::get_bool(&store, "nara.assets.folders_open"),
        Some(false)
    );
    std::fs::remove_dir(&sub).unwrap();
    ws.asset_files_changed(None);
    panel.sync(&mut store, &ws, true);
    assert_eq!(
        crate::panels::get_bool(&store, "nara.assets.folders_open"),
        Some(false)
    );
    std::fs::create_dir_all(&sub).unwrap();
    ws.asset_files_changed(None);
    panel.sync(&mut store, &ws, true);
    assert_eq!(
        crate::panels::get_bool(&store, "nara.assets.folders_open"),
        Some(false)
    );
    panel.reset_project();
    panel.sync(&mut store, &ws, true);
    assert_eq!(
        crate::panels::get_bool(&store, "nara.assets.folders_open"),
        Some(true)
    );
}

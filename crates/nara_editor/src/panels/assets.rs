use std::collections::HashMap;

use fret_core::UiValue;
use fret_data::DataStore;
use nara_core::vfs::VfsPath;
use nara_editor_core::AssetKind;

use super::{get_str, list, obj, set_bool, set_i64, set_str, set_value};
use crate::{viewport::ViewportMode, workspace::Workspace};

pub const ASSET_DRAG_KIND: i64 = 0x4E41_5241;

#[derive(Default)]
pub struct AssetsPanel {
    key_to_path: HashMap<u64, VfsPath>,
    current_folder: String,
    last_scan_revision: u64,
    last_query: String,
    last_mode: Option<ViewportMode>,
    last_selected: Option<VfsPath>,
}

impl AssetsPanel {
    pub fn seed(store: &mut DataStore) {
        set_str(store, "nara.assets.query", "");
        set_value(
            store,
            "nara.assets.breadcrumbs",
            list([obj([("id", UiValue::U64(0)), ("label", "Assets".into())])]),
        );
        set_str(store, "nara.assets.delivery_summary", "");
        set_i64(store, "nara.assets.drag_kind", ASSET_DRAG_KIND);
        set_value(store, "nara.assets.tiles", list([]));
        set_str(store, "nara.assets.selected_label", "");
        set_bool(store, "nara.assets.can_open_selected", false);
        set_bool(store, "nara.assets.can_place_selected", false);
        set_value(store, "nara.assets.selected_key", UiValue::U64(0));
    }

    pub fn path_for_key(&self, key: u64) -> Option<&VfsPath> {
        self.key_to_path.get(&key)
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
        let query = get_str(store, "nara.assets.query")
            .unwrap_or("")
            .trim()
            .to_lowercase();
        let scan_rev = workspace.asset_scan_revision;
        if !force
            && self.last_mode == Some(mode)
            && self.last_scan_revision == scan_rev
            && self.last_query == query
            && self.last_selected == workspace.selected_asset
        {
            return;
        }
        self.last_mode = Some(mode);
        self.last_scan_revision = scan_rev;
        self.last_query = query.clone();
        self.last_selected = workspace.selected_asset.clone();

        set_str(
            store,
            "nara.assets.delivery_summary",
            format!("{} assets", workspace.assets.entries().len()),
        );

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

        self.key_to_path.clear();
        let mut tiles = Vec::new();
        let mut selected_key = 0u64;
        let mut selected_label = String::new();
        let mut can_open_selected = false;
        let mut can_place_selected = false;

        for (index, entry) in workspace.assets.entries().iter().enumerate() {
            let path_str = entry.path.as_str();
            if !self.current_folder.is_empty()
                && !path_str.starts_with(&format!("{}/", self.current_folder))
            {
                continue;
            }
            if !query.is_empty() && !path_str.to_lowercase().contains(&query) {
                continue;
            }
            let key = (index as u64) + 1;
            self.key_to_path.insert(key, entry.path.clone());
            let selected = workspace.selected_asset.as_ref() == Some(&entry.path);
            let kind = AssetKind::of(&entry.path);
            let kind_label = match kind {
                AssetKind::Scene => "Scene",
                AssetKind::Prefab => "Prefab",
                AssetKind::Image => "Image",
                AssetKind::File => file_label(path_str),
            };
            let can_open = matches!(kind, AssetKind::Scene | AssetKind::Prefab);
            let can_place = match mode {
                ViewportMode::TwoD => {
                    kind == AssetKind::Image && crate::viewport::assets::supports_image(path_str)
                }
                ViewportMode::ThreeD => {
                    workspace
                        .project
                        .asset_reference(&entry.path)
                        .is_some_and(|asset| {
                            matches!(
                                workspace.project.asset_importer(asset.id),
                                Some(nara_asset::MODEL_IMPORTER | nara_asset::PREFAB_IMPORTER)
                            )
                        })
                }
            };
            let file_label = path_str.rsplit('/').next().unwrap_or(path_str);
            if selected {
                selected_key = key;
                selected_label =
                    if mode == ViewportMode::TwoD && kind == AssetKind::Image && !can_place {
                        format!("{path_str} · KTX2 preview unavailable. Place PNG images only.")
                    } else {
                        path_str.to_owned()
                    };
                can_open_selected = can_open;
                can_place_selected = can_place;
            }
            tiles.push(obj([
                ("id", UiValue::U64(key)),
                ("label", tile_caption(file_label).into()),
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

        set_value(store, "nara.assets.tiles", list(tiles));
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

fn tile_caption(name: &str) -> String {
    let mut width = 0;
    for (index, glyph) in name.char_indices() {
        width += match glyph {
            'i' | 'l' | '.' | ' ' | '-' => 4,
            'a'..='z' | '0'..='9' => 8,
            _ => 14,
        };
        if width > 92 {
            return format!("{}…", &name[..index]);
        }
    }
    name.to_owned()
}

fn file_label(path: &str) -> &'static str {
    use nara_asset::*;
    let Some(SuffixClassification::Importer { importer, .. }) = classify_authoring_filename(path)
    else {
        return "File";
    };
    match importer {
        MODEL_IMPORTER => "Model",
        AUDIO_IMPORTER | AUDIO_MIX_IMPORTER => "Audio",
        MATERIAL_IMPORTER | MATERIAL_3D_IMPORTER => "Material",
        SHADER_IMPORTER | WESL_SHADER_IMPORTER => "2D shader",
        SHADER_3D_IMPORTER => "3D shader",
        POST_PROCESS_SHADER_IMPORTER => "Post shader",
        FRET_SHADER_IMPORTER => "UI shader",
        SHADER_LIB_IMPORTER => "Shader library",
        FRET_DOCUMENT_IMPORTER => "UI",
        _ => "File",
    }
}

#[cfg(test)]
#[test]
fn importer_labels_and_placement_follow_canonical_classification() {
    use crate::viewport::assets::supports_image;
    for filename in ["mesh.obj", "mesh.ply", "mesh.stl"] {
        assert_eq!(file_label(filename), "Model");
    }
    assert_eq!(file_label("song.opus"), "Audio");
    assert_eq!(file_label("fx.3d.wesl"), "3D shader");
    assert_eq!(file_label("fx.ui.wgsl"), "UI shader");
    assert_eq!(file_label("library.wgsl"), "Shader library");
    assert!(supports_image("sprite.PNG"));
    assert!(!supports_image("sprite.ktx2"));
}

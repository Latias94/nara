use std::collections::HashMap;

use fret_core::UiValue;
use fret_data::DataStore;
use nara_core::vfs::VfsPath;
use nara_editor_core::AssetKind;

use super::{get_str, list, obj, set_bool, set_i64, set_str, set_value};
use crate::workspace::Workspace;

pub const ASSET_DRAG_KIND: i64 = 0x4E41_5241;

#[derive(Default)]
pub struct AssetsPanel {
    key_to_path: HashMap<u64, VfsPath>,
    current_folder: String,
    last_scan_revision: u64,
    last_query: String,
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
        let query = get_str(store, "nara.assets.query")
            .unwrap_or("")
            .trim()
            .to_lowercase();
        let scan_rev = workspace.asset_scan_revision;
        if !force
            && self.last_scan_revision == scan_rev
            && self.last_query == query
            && self.last_selected == workspace.selected_asset
        {
            return;
        }
        self.last_scan_revision = scan_rev;
        self.last_query = query.clone();
        self.last_selected = workspace.selected_asset.clone();

        set_str(
            store,
            "nara.assets.delivery_summary",
            workspace.delivery_summary(),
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
                AssetKind::File => {
                    let lower = path_str.to_ascii_lowercase();
                    if lower.ends_with(".glb") || lower.ends_with(".gltf") {
                        "Model"
                    } else if lower.ends_with(".wesl") || lower.ends_with(".wgsl") {
                        "Shader"
                    } else if lower.ends_with(".ogg") || lower.ends_with(".wav") {
                        "Audio"
                    } else if lower.ends_with(".fret") || lower.ends_with(".fretb") {
                        "UI"
                    } else if lower.ends_with(".mat2d.ron") || lower.ends_with(".mat3d.ron") {
                        "Material"
                    } else {
                        "File"
                    }
                }
            };
            let can_open = matches!(kind, AssetKind::Scene | AssetKind::Prefab);
            let can_place = matches!(kind, AssetKind::Image);
            let file_label = path_str.rsplit('/').next().unwrap_or(path_str);
            if selected {
                selected_key = key;
                selected_label = path_str.to_owned();
                can_open_selected = can_open;
                can_place_selected = can_place;
            }
            tiles.push(obj([
                ("id", UiValue::U64(key)),
                ("label", file_label.into()),
                ("kind", kind_label.into()),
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

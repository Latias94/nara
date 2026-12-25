use fret_data::DataStore;
use nara_core::vfs::VfsPath;
use nara_editor_core::{AssetImportDraft, ImageCompression, ImageFilter};

use super::{InspectorPanel, Workspace, set_bool, set_str};

#[derive(Default)]
pub(super) struct ImportInspector {
    draft: Option<AssetImportDraft>,
    pub(super) selection: Option<VfsPath>,
    revision: u64,
    error: String,
}

impl ImportInspector {
    pub(super) fn seed(store: &mut DataStore) {
        for field in ["visible", "dirty", "image", "can_apply"] {
            set_bool(store, &format!("nara.import.{field}"), false);
        }
        for field in [
            "path", "identity", "settings", "filter", "color", "mips", "format", "error",
        ] {
            set_str(store, &format!("nara.import.{field}"), "");
        }
    }

    pub(super) fn dirty(&self) -> bool {
        self.draft.as_ref().is_some_and(AssetImportDraft::is_dirty)
    }

    pub(super) fn sync(&mut self, store: &mut DataStore, ws: &Workspace, empty: bool) {
        if (self.selection != ws.selected_asset || self.revision != ws.asset_scan_revision)
            && !self.dirty()
        {
            self.selection.clone_from(&ws.selected_asset);
            self.revision = ws.asset_scan_revision;
            self.error.clear();
            self.draft = None;
            if let Some(path) = &self.selection {
                if ws.project.manifest().paths.assets != "assets" {
                    self.error = "Import editing requires the assets folder".into();
                } else {
                    match AssetImportDraft::load(ws.project.directory(), path.as_str()) {
                        Ok(draft) => self.draft = Some(draft),
                        Err(error) => self.error = error.to_string(),
                    }
                }
            }
        }
        let visible = empty && self.selection.is_some();
        set_bool(store, "nara.import.visible", visible);
        if !visible {
            return;
        }
        set_bool(store, "nara.import.dirty", self.dirty());
        set_bool(
            store,
            "nara.import.can_apply",
            self.draft.as_ref().is_some_and(AssetImportDraft::can_apply),
        );
        set_str(store, "nara.import.error", &self.error);
        let Some(draft) = &self.draft else {
            set_bool(store, "nara.import.image", false);
            for field in ["path", "identity", "settings"] {
                set_str(store, &format!("nara.import.{field}"), "");
            }
            return;
        };
        set_str(store, "nara.import.path", draft.path());
        let meta = draft.meta();
        set_str(
            store,
            "nara.import.identity",
            format!("{} · {}", meta.importer(), meta.id()),
        );
        set_bool(store, "nara.import.image", draft.image().is_some());
        if let Some(image) = draft.image() {
            set_str(store, "nara.import.filter", format!("{:?}", image.filter));
            let color = if image.srgb { "sRGB" } else { "Linear" };
            let mips = if image.mipmaps { "On" } else { "Off" };
            set_str(store, "nara.import.color", color);
            set_str(store, "nara.import.mips", mips);
            set_str(
                store,
                "nara.import.format",
                format!("{:?}", image.compression),
            );
        } else {
            set_str(store, "nara.import.settings", meta.settings_ron());
        }
    }
}

impl InspectorPanel {
    pub fn import_pending(&self) -> bool {
        self.import.dirty()
    }

    pub fn edit_import(&mut self, action: &str, ws: &mut Workspace) {
        let state = &mut self.import;
        state.error.clear();
        let Some(draft) = &mut state.draft else {
            state.revision = 0;
            return;
        };
        if action == "apply"
            && let Err(error) = ws.check_asset_write(draft.path())
        {
            state.error = error.to_string();
            ws.warn(&state.error);
            return;
        }
        match action {
            "apply" => match draft.apply() {
                Ok(()) => {
                    ws.info(format!("Applied import settings for {}", draft.path()));
                    ws.asset_files_changed(state.selection.clone());
                }
                Err(error) => {
                    state.error = error.to_string();
                    ws.warn(&state.error);
                }
            },
            "revert" => *state = ImportInspector::default(),
            _ => {
                let Some(image) = draft.image_mut() else {
                    return;
                };
                match action {
                    "filter" => {
                        image.filter = match image.filter {
                            ImageFilter::Nearest => ImageFilter::Linear,
                            ImageFilter::Linear => ImageFilter::Nearest,
                        };
                    }
                    "color" if image.normal_map => {
                        state.error = "Normal maps require linear color".into();
                    }
                    "color" => image.srgb = !image.srgb,
                    "mips" => image.mipmaps = !image.mipmaps,
                    "format" => {
                        use ImageCompression::*;
                        image.compression = match image.compression {
                            Rgba8 => Auto,
                            Auto => Bc4,
                            Bc4 => Bc5,
                            Bc5 => Bc7,
                            Bc7 => Rgba8,
                        };
                    }
                    _ => {}
                }
            }
        }
    }
}

use fret_data::DataStore;
use nara_core::{vfs::VfsPath, vfs::join_native_path};
use nara_editor_core::{FlipbookCommand, FlipbookEditorSession};

use super::{InspectorPanel, Workspace, list, obj, set_bool, set_str, set_value};

#[derive(Default)]
pub(super) struct FlipbookInspector {
    pub(super) editor: Option<FlipbookEditorSession>,
    pub(super) selection: Option<VfsPath>,
    revision: u64,
    pub(super) refresh: bool,
    pub(super) error: String,
}

impl FlipbookInspector {
    pub(super) fn seed(store: &mut DataStore) {
        set_bool(store, "nara.flipbook.visible", false);
        set_bool(store, "nara.flipbook.dirty", false);
        set_bool(store, "nara.flipbook.can_undo", false);
        set_bool(store, "nara.flipbook.can_redo", false);
        for field in ["clip", "mode", "duration", "error"] {
            set_str(store, &format!("nara.flipbook.{field}"), "");
        }
        set_value(store, "nara.flipbook.rows", list([]));
    }

    pub(super) fn dirty(&self) -> bool {
        self.editor
            .as_ref()
            .is_some_and(FlipbookEditorSession::is_dirty)
    }

    pub(super) fn load(&mut self, ws: &Workspace) {
        if (self.selection != ws.selected_asset || self.revision != ws.asset_scan_revision)
            && !self.dirty()
        {
            self.selection = ws.selected_asset.clone();
            self.revision = ws.asset_scan_revision;
            self.refresh = true;
            self.error.clear();
            self.editor = self.selection.as_ref().and_then(|path| {
                if !matches!(
                    nara_asset::classify_authoring_filename(path.as_str()),
                    Some(nara_asset::SuffixClassification::Importer {
                        importer: nara_asset::SPRITE_ANIMATION_IMPORTER,
                        ..
                    })
                ) {
                    return None;
                }
                let source = join_native_path(ws.project.asset_directory(), path.as_str());
                match FlipbookEditorSession::open(source) {
                    Ok(editor) => Some(editor),
                    Err(error) => {
                        self.error = error.to_string();
                        None
                    }
                }
            });
        }
    }
    pub(super) fn sync(&mut self, store: &mut DataStore, ws: &Workspace, show: bool) {
        if !show {
            set_bool(store, "nara.flipbook.visible", false);
            return;
        }
        self.load(ws);
        let visible = self.editor.is_some();
        set_bool(store, "nara.flipbook.visible", visible);
        if !visible || !std::mem::take(&mut self.refresh) {
            return;
        }
        let editor = self.editor.as_ref().expect("visible flipbook editor");
        set_bool(store, "nara.flipbook.dirty", editor.is_dirty());
        set_bool(store, "nara.flipbook.can_undo", editor.can_undo());
        set_bool(store, "nara.flipbook.can_redo", editor.can_redo());
        let clip_name = editor.selected_clip_name().unwrap_or_default();
        set_str(store, "nara.flipbook.clip", clip_name);
        if let Some(clip) = editor.selected_clip() {
            set_str(store, "nara.flipbook.mode", format!("{:?}", clip.mode()));
            set_str(
                store,
                "nara.flipbook.duration",
                format!("{} ms", clip.duration().as_millis()),
            );
            let rows = editor
                .frame_timings(clip_name)
                .unwrap_or_default()
                .into_iter()
                .map(|timing| {
                    let frame = &clip.frames()[timing.frame];
                    obj([
                        ("id", timing.frame.to_string().into()),
                        (
                            "time",
                            format!("{}–{} ms", timing.start_ms, timing.end_ms).into(),
                        ),
                        ("event", frame.event().unwrap_or_default().into()),
                    ])
                });
            set_value(store, "nara.flipbook.rows", list(rows));
        }
        set_str(store, "nara.flipbook.error", &self.error);
    }

    pub(super) fn edit(&mut self, action: &str, ws: &mut Workspace) {
        if action == "clip" {
            self.error.clear();
            if let Err(error) = self.cycle_clip() {
                self.error = error.to_string();
                ws.warn(&self.error);
            }
            return;
        }
        let Some(editor) = &mut self.editor else {
            return;
        };
        self.refresh = true;
        match action {
            "mode" => {
                if let Some(clip) = editor.selected_clip_name().map(str::to_owned)
                    && let Some(value) = editor.selected_clip()
                {
                    let mode = match value.mode() {
                        nara_sprite_anim::PlaybackMode::Loop => {
                            nara_sprite_anim::PlaybackMode::Once
                        }
                        nara_sprite_anim::PlaybackMode::Once => {
                            nara_sprite_anim::PlaybackMode::PingPong
                        }
                        nara_sprite_anim::PlaybackMode::PingPong => {
                            nara_sprite_anim::PlaybackMode::Loop
                        }
                    };
                    let _ = editor.apply(FlipbookCommand::SetPlaybackMode { clip, mode });
                }
            }
            "undo" => {
                editor.undo();
            }
            "redo" => {
                editor.redo();
            }
            "save" | "revert" => {
                self.error.clear();
                let result = if action == "save" {
                    if let Err(error) =
                        InspectorPanel::check_asset_save(ws, self.selection.as_ref())
                    {
                        self.error = error.to_string();
                        ws.warn(&self.error);
                        return;
                    }
                    editor.save()
                } else {
                    editor.try_revert()
                };
                if let Err(error) = result {
                    self.error = error.to_string();
                    ws.warn(&self.error);
                }
            }
            _ => {}
        }
    }
}

impl InspectorPanel {
    pub fn edit_flipbook(&mut self, action: &str, ws: &mut Workspace) {
        self.flipbook.edit(action, ws);
    }
}

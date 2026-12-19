use fret_data::DataStore;
use nara_asset::{PROPERTY_ANIMATION_IMPORTER, SuffixClassification, classify_authoring_filename};
use nara_core::vfs::{VfsPath, join_native_path};
use nara_editor_core::{
    AnimationTimelineCommand as Cmd, AnimationTimelineError, AnimationTimelineSession,
    animation_timeline::{Easing, KeyframeValue, PropertyPlaybackMode, key_from_channels},
};

use super::{InspectorPanel, UiValue, Workspace, list, obj, set_bool, set_str, set_value};
use crate::panels::get_str;

#[derive(Default)]
pub(super) struct AnimationInspector {
    pub(super) editor: Option<AnimationTimelineSession>,
    pub(super) selection: Option<VfsPath>,
    revision: u64,
    pub(super) error: String,
    pub(super) refresh: bool,
}

impl AnimationInspector {
    pub(super) fn seed(store: &mut DataStore) {
        set_bool(store, "nara.anim.visible", false);
        set_bool(store, "nara.anim.ready", false);
        set_bool(store, "nara.anim.dirty", false);
        set_bool(store, "nara.anim.can_undo", false);
        set_bool(store, "nara.anim.can_redo", false);
        set_bool(store, "nara.anim.editable", false);
        set_bool(store, "nara.anim.can_cycle", false);
        set_str(store, "nara.anim.path", "");
        set_str(store, "nara.anim.mode", "");
        set_str(store, "nara.anim.duration", "");
        set_str(store, "nara.anim.playhead", "");
        set_str(store, "nara.anim.counts", "");
        set_str(store, "nara.anim.error", "");
        set_str(store, "nara.anim.time_input", "");
        set_str(store, "nara.anim.value_input", "");
        set_value(store, "nara.anim.tracks", list([]));
        set_value(store, "nara.anim.keys", list([]));
        set_value(store, "nara.anim.markers", list([]));
    }

    pub(super) fn dirty(&self) -> bool {
        self.editor
            .as_ref()
            .is_some_and(AnimationTimelineSession::is_dirty)
    }

    pub(super) fn load(&mut self, ws: &Workspace) {
        if (self.selection != ws.selected_asset || self.revision != ws.asset_scan_revision)
            && !self.dirty()
        {
            self.selection.clone_from(&ws.selected_asset);
            self.revision = ws.asset_scan_revision;
            self.error.clear();
            self.editor = None;
            self.refresh = true;
            if let Some(path) = &self.selection
                && matches!(
                    classify_authoring_filename(path.as_str()),
                    Some(SuffixClassification::Importer {
                        importer: PROPERTY_ANIMATION_IMPORTER,
                        ..
                    })
                )
            {
                let disk = join_native_path(ws.project.asset_directory(), path.as_str());
                match AnimationTimelineSession::open(disk) {
                    Ok(editor) => self.editor = Some(editor),
                    Err(error) => self.error = error.to_string(),
                }
            }
        }
    }
    pub(super) fn sync(&mut self, store: &mut DataStore, ws: &Workspace, show: bool) {
        if !show {
            set_bool(store, "nara.anim.visible", false);
            return;
        }
        self.load(ws);
        let path = self.selection.as_ref().map_or("", VfsPath::as_str);
        if get_str(store, "nara.anim.path") != Some(path) {
            set_str(store, "nara.anim.path", path);
            set_str(store, "nara.anim.time_input", "");
            set_str(store, "nara.anim.value_input", "");
        }
        set_bool(
            store,
            "nara.anim.visible",
            self.editor.is_some() || !self.error.is_empty(),
        );
        if !self.refresh {
            return;
        }
        self.refresh = false;
        set_str(store, "nara.anim.error", &self.error);
        set_bool(store, "nara.anim.ready", self.editor.is_some());
        let Some(editor) = &self.editor else {
            return;
        };
        set_bool(store, "nara.anim.dirty", editor.is_dirty());
        set_bool(store, "nara.anim.can_undo", editor.can_undo());
        set_bool(store, "nara.anim.can_redo", editor.can_redo());
        set_str(store, "nara.anim.mode", format!("{:?}", editor.mode()));
        set_str(
            store,
            "nara.anim.duration",
            format!("{} ms", editor.duration_ms()),
        );
        set_str(
            store,
            "nara.anim.playhead",
            format!("{} ms", editor.playhead_ms()),
        );
        let tracks = editor.track_summaries();
        let selected = editor.selected_track_index();
        let active = selected.and_then(|i| tracks.get(i));
        let keys = editor.selected_track_keys();
        let markers = editor.marker_summaries();
        set_bool(
            store,
            "nara.anim.editable",
            active.is_some_and(|t| t.editable_channels > 0),
        );
        set_bool(
            store,
            "nara.anim.can_cycle",
            active.is_some_and(|t| t.editable_easing),
        );
        set_str(
            store,
            "nara.anim.counts",
            format!(
                "{} tracks · {} keys · {} markers",
                tracks.len(),
                tracks.iter().map(|t| t.key_count).sum::<usize>(),
                markers.len()
            ),
        );
        let rows = tracks.iter().enumerate().map(|(i, track)| {
            obj([
                ("id", i.to_string().into()),
                ("label", track.label.as_str().into()),
                ("count", track.key_count.to_string().into()),
                ("selected", UiValue::Bool(selected == Some(i))),
            ])
        });
        set_value(store, "nara.anim.tracks", list(rows));
        let rows = keys.iter().enumerate().map(|(i, key)| {
            let badge = if key.explicit_tangents {
                "Hermite".into()
            } else if key.easing == Easing::CubicIn {
                "Bézier · In".into()
            } else {
                format!("{:?}", key.easing)
            };
            let value = match &key.value {
                KeyframeValue::F32(value) => value.to_string().into(),
                KeyframeValue::String(value) => value.as_str().into(),
                value => format!("{value:?}").into(),
            };
            obj([
                ("id", i.to_string().into()),
                ("time", format!("{} ms", key.time_ms).into()),
                ("value", value),
                ("badge", badge.into()),
                ("active", UiValue::Bool(key.time_ms == editor.playhead_ms())),
            ])
        });
        set_value(store, "nara.anim.keys", list(rows));
        let rows = markers.into_iter().enumerate().map(|(i, marker)| {
            obj([
                ("id", i.to_string().into()),
                ("time", format!("{} ms", marker.time_ms).into()),
                ("name", marker.name.into()),
            ])
        });
        set_value(store, "nara.anim.markers", list(rows));
    }
}

impl InspectorPanel {
    pub fn animation_pending(&self) -> bool {
        self.animation.dirty() || self.flipbook.dirty()
    }

    pub fn edit_animation(
        &mut self,
        action: &str,
        payload: Option<&str>,
        store: &mut DataStore,
        ws: &mut Workspace,
    ) -> bool {
        self.transport.playing = false;
        let state = &mut self.animation;
        let Some(editor) = &mut state.editor else {
            return false;
        };
        state.refresh = true;
        state.error.clear();
        if let Err(error) = edit(editor, action, payload, store) {
            state.error = error.to_string();
            ws.warn(&state.error);
        }
        true
    }
}

pub(super) fn parse_value(template: &KeyframeValue, input: &str) -> anyhow::Result<KeyframeValue> {
    let input = input.trim();
    let input = input
        .strip_prefix('(')
        .and_then(|s| s.strip_suffix(')'))
        .unwrap_or(input);
    let values = input
        .split(',')
        .map(|v| v.trim().parse::<f32>())
        .collect::<Result<Vec<_>, _>>()?;
    anyhow::ensure!(values.iter().all(|v| v.is_finite()), "Enter finite values");
    Ok(key_from_channels(template, &values)?)
}

fn edit(
    editor: &mut AnimationTimelineSession,
    action: &str,
    payload: Option<&str>,
    store: &mut DataStore,
) -> anyhow::Result<()> {
    let index = || payload.unwrap_or_default().parse::<usize>();
    let selected = editor.selected_track_index().unwrap_or_default();
    let time = get_str(store, "nara.anim.time_input")
        .unwrap_or_default()
        .trim();
    let value = get_str(store, "nara.anim.value_input")
        .unwrap_or_default()
        .trim();
    let command = match action {
        "mode" => Cmd::SetPlaybackMode(match editor.mode() {
            PropertyPlaybackMode::Once => PropertyPlaybackMode::Loop,
            PropertyPlaybackMode::Loop => PropertyPlaybackMode::PingPong,
            PropertyPlaybackMode::PingPong => PropertyPlaybackMode::Once,
        }),
        "track" => Cmd::SelectTrack(index()?),
        "seek" => {
            let i = index()?;
            let keys = editor.selected_track_keys();
            let key = keys.get(i).ok_or(AnimationTimelineError::MissingKey(i))?;
            Cmd::SetPlayheadMs(key.time_ms)
        }
        "key" => {
            let keys = editor.selected_track_keys();
            let mut time_ms = editor.playhead_ms();
            if time.is_empty() {
                // A blank time always inserts, even on the initial key at zero.
                while keys
                    .binary_search_by_key(&time_ms, |key| key.time_ms)
                    .is_ok()
                {
                    time_ms += 100;
                }
            } else {
                time_ms = time.parse()?;
            }
            let existing = keys.iter().position(|key| key.time_ms == time_ms);
            let parsed = if value.is_empty() {
                None
            } else {
                Some(parse_value(
                    &keys
                        .first()
                        .ok_or(AnimationTimelineError::MissingKey(0))?
                        .value,
                    value,
                )?)
            };
            if existing.is_none() {
                editor.apply(Cmd::InsertSampledKey {
                    track_index: selected,
                    time_ms,
                })?;
            }
            if let Some(value) = parsed {
                let key_index =
                    existing.unwrap_or_else(|| keys.partition_point(|key| key.time_ms < time_ms));
                editor.apply(Cmd::SetKeyValue {
                    track_index: selected,
                    key_index,
                    value,
                })?;
            }
            set_str(store, "nara.anim.time_input", "");
            set_str(store, "nara.anim.value_input", "");
            return Ok(());
        }
        "tangent" => {
            let keys = editor.selected_track_keys();
            let key_index = keys
                .partition_point(|key| key.time_ms <= editor.playhead_ms())
                .saturating_sub(1);
            Cmd::CycleKeyEasing {
                track_index: selected,
                key_index,
            }
        }
        "cycle" => Cmd::CycleKeyEasing {
            track_index: selected,
            key_index: index()?,
        },
        "remove_key" => Cmd::RemoveKey {
            track_index: selected,
            key_index: index()?,
        },
        "marker" => {
            let markers = editor.marker_summaries();
            let mut number = markers.len() + 1;
            let time_ms = if time.is_empty() {
                editor.playhead_ms()
            } else {
                time.parse()?
            };
            let name = loop {
                let name = format!("Marker {number}");
                if !markers
                    .iter()
                    .any(|m| m.time_ms == time_ms && m.name == name)
                {
                    break name;
                }
                number += 1;
            };
            Cmd::AddMarker { time_ms, name }
        }
        "remove_marker" => Cmd::RemoveMarker { index: index()? },
        "undo" => {
            editor.undo()?;
            return Ok(());
        }
        "redo" => {
            editor.redo()?;
            return Ok(());
        }
        "save" => return editor.save().map_err(Into::into),
        "revert" => return editor.revert().map_err(Into::into),
        _ => return Ok(()),
    };
    editor.apply(command)?;
    Ok(())
}

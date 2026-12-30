//! Reconcile visible lanes and stable drag handles with the data store.
use super::*;

fn easing_label(easing: Easing, explicit: bool) -> String {
    if explicit {
        return "Hermite".into();
    }
    match easing {
        Easing::Step => "Step".into(),
        Easing::Linear => "Linear".into(),
        Easing::QuadInOut => "Smooth".into(),
        Easing::CubicIn => "Bézier In".into(),
        other => format!("{other:?}"),
    }
}

impl InspectorPanel {
    pub fn seed_timeline(store: &mut DataStore) {
        crate::panels::set_i64(store, "nara.timeline.drag_kind", Self::KEY_DRAG_KIND);
        animation::AnimationInspector::seed(store);
        for field in [
            "playing",
            "loop",
            "ready",
            "add",
            "remove",
            "cycle",
            "dirty",
            "multi",
            "solo",
            "selection",
            "single",
            "head_visible",
        ] {
            set_bool(store, &format!("nara.timeline.{field}"), false);
        }
        for field in ["clip", "clock", "summary", "error", "grid"] {
            set_str(store, &format!("nara.timeline.{field}"), "");
        }
        set_value(store, "nara.timeline.head", UiValue::F64(0.));
        set_value(store, "nara.timeline.width", UiValue::F64(640.));
        set_value(store, "nara.timeline.ticks", list([]));
        set_value(store, "nara.timeline.lanes", list([]));
    }
    pub fn animation_preview(
        &self,
        ws: &Workspace,
    ) -> Option<(
        EntityUuid,
        &nara_editor_core::animation_timeline::PropertyAnimationClip,
        std::time::Duration,
    )> {
        let editor = self.animation.editor.as_ref()?;
        if !self
            .transport
            .can_preview(ws, self.animation.selection.as_ref())
        {
            return None;
        }
        let target = ws
            .session()
            .selection()
            .active()
            .or(self.transport.binding)?;
        Some((
            target,
            editor.clip(),
            editor.playhead().min(editor.clip().duration()),
        ))
    }

    pub fn flipbook_preview(
        &self,
        ws: &Workspace,
    ) -> Option<(EntityUuid, &nara_sprite_anim::Clip, std::time::Duration)> {
        if !self
            .transport
            .can_preview(ws, self.flipbook.selection.as_ref())
        {
            return None;
        }
        let clip = self.flipbook.editor.as_ref()?.selected_clip()?;
        Some((self.transport.binding?, clip, self.transport.elapsed))
    }

    pub(crate) fn timeline_playing(&self) -> bool {
        self.transport.playing
    }
    pub fn sync_timeline(
        &mut self,
        store: &mut DataStore,
        ws: &Workspace,
        delta: f32,
        force: bool,
    ) {
        if self.transport.playing && self.transport.source == ws.selected_asset {
            if let Some(clip) = self
                .flipbook
                .editor
                .as_ref()
                .and_then(|editor| editor.selected_clip())
            {
                self.transport
                    .advance_flipbook(clip, Duration::try_from_secs_f32(delta).unwrap_or_default());
            } else {
                self.transport.advance(delta);
            }
            let mut focus_changed = false;
            if let Some(editor) = &mut self.animation.editor {
                let _ = editor.apply(Cmd::SetPlayhead(self.transport.cursor_time()));
                focus_changed = self.transport.focused_key(editor) != self.transport.selected;
            }
            if !force && self.transport.playing && !focus_changed {
                self.transport.publish_clock(store);
                return;
            }
            if !self.transport.playing {
                self.animation.refresh = true;
            }
        }
        self.animation.load(ws);
        self.flipbook.load(ws);
        let t = &mut self.transport;
        if t.source != ws.selected_asset {
            set_str(store, "nara.anim.time_input", "");
            set_str(store, "nara.anim.value_input", "");
            *t = Transport {
                source: ws.selected_asset.clone(),
                binding: ws.session().selection().active().or_else(|| {
                    let asset = ws.project.asset_reference(ws.selected_asset.as_ref()?)?;
                    ws.session()
                        .preview_scene()
                        .entities
                        .iter()
                        .find(|entity| {
                            entity
                                .typed::<nara_scene::components::AnimationSource>()
                                .ok()
                                .flatten()
                                .is_some_and(|source| source.clip == asset.id)
                        })
                        .map(|entity| entity.id)
                }),
                ..Default::default()
            };
        }
        let mut lanes = Vec::new();
        let mut selection = 0;
        let mut summary = String::from("Select a keyframe");
        let mut add = false;
        let mut cycle = false;
        t.selected = None;
        t.frames.clear();
        let mut name = String::new();
        if let Some(editor) = &self.animation.editor {
            name = editor
                .path()
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            t.duration = millis(editor.clip().duration());
            t.ping_pong = editor.mode()
                == nara_editor_core::animation_timeline::PropertyPlaybackMode::PingPong;
            if !t.playing {
                t.cursor = millis(editor.playhead());
            }
            selection = editor.selected_key_count();
            t.selected = t.focused_key(editor);
            for (index, track) in editor.track_summaries().into_iter().enumerate() {
                let active = editor.selected_track_index() == Some(index);
                if active {
                    add = track.editable_channels > 0;
                }
                if t.solo && !active {
                    continue;
                }
                let keys = editor.clip().tracks()[index].keyframes();
                let mut diamonds = Vec::new();
                for (i, key) in keys.iter().enumerate() {
                    let id = tick(key.time);
                    let focused = active && t.selected == Some(i);
                    let selected = if selection == 0 && !t.multi {
                        focused
                    } else {
                        editor.key_selected(index, i)
                    };
                    if focused {
                        cycle = track.editable_easing && selection <= 1;
                        summary = format!(
                            "{} · {:?} · {} ms",
                            easing_label(key.easing, key.tangents.is_some()),
                            key.value,
                            millis(key.time)
                        );
                    }
                    if let Some(key) = t.project_key(id.as_i64() as u64, key.time, selected) {
                        diamonds.push(key);
                    }
                }
                lanes.push(ProjectedLane {
                    index,
                    label: track.label,
                    active,
                    diamonds,
                });
            }
            if selection > 1 || (selection > 0 && t.selected.is_none()) {
                summary = format!("{selection} selected across all tracks");
            }
        } else if let Some(editor) = &mut self.flipbook.editor {
            let active = ws.session().selection().active();
            let binding = ws
                .selected_asset
                .as_ref()
                .and_then(|path| ws.project.asset_reference(path))
                .and_then(|asset| {
                    ws.session()
                        .preview_scene()
                        .entities
                        .iter()
                        .filter_map(|row| {
                            use nara_scene::components::{Sprite3dSource, SpriteAnimatorSource};
                            let sprite = row.typed::<Sprite3dSource>().ok().flatten();
                            let animator = row.typed::<SpriteAnimatorSource>().ok().flatten();
                            let (set, clip) = nara_sprite_anim::effective_flipbook_binding(
                                animator.as_ref(),
                                sprite.as_ref(),
                            )?;
                            (set == asset.id).then(|| (row.id, sprite.is_some(), clip.to_owned()))
                        })
                        .max_by_key(|(id, spatial, _)| (*spatial, Some(*id) == active))
                });
            t.binding = binding.as_ref().map(|b| b.0);
            let preferred = if t.clip_name.is_none() {
                binding.map(|b| b.2)
            } else if t.scan != ws.asset_scan_revision && !editor.is_dirty() {
                t.clip_name.clone()
            } else {
                None
            };
            t.scan = ws.asset_scan_revision;
            if let Some(preferred) = preferred
                && editor.animation_set().get(&preferred).is_some()
                && editor.selected_clip_name() != Some(preferred.as_str())
            {
                let _ = editor.apply(FlipbookCommand::SelectClip(preferred));
                self.flipbook.refresh = true;
            }
            let (Some(clip), Some(animation)) =
                (editor.selected_clip_name(), editor.selected_clip())
            else {
                return;
            };
            if t.clip_name.as_deref() != Some(clip) {
                t.clip_name = Some(clip.to_owned());
                t.seek_frame(Duration::ZERO);
                t.flipbook_mode = None;
            }
            let mode = Some(animation.mode());
            if t.flipbook_mode != mode {
                t.flipbook_mode = mode;
                t.looping = mode != Some(nara_sprite_anim::PlaybackMode::Once);
                t.returning = false;
            }
            t.ping_pong = mode == Some(nara_sprite_anim::PlaybackMode::PingPong);
            name = clip.to_owned();
            t.duration = millis(animation.duration());
            let mut start = Duration::ZERO;
            for frame in animation.frames() {
                t.frames.push(start);
                start += frame.duration();
            }
            t.sample_flipbook(animation);
            let mut diamonds = Vec::new();
            for (i, &time) in t.frames.iter().enumerate() {
                let ms = millis(time);
                let selected = i == t.frame();
                if selected {
                    t.selected = Some(i);
                    add = true;
                    summary = format!("Step · Frame {i} · {ms} ms");
                }
                if let Some(key) = t.project_key(i as u64, time, selected) {
                    diamonds.push(key);
                }
            }
            lanes.push(ProjectedLane {
                index: 0,
                label: "Sprite frames".into(),
                active: true,
                diamonds,
            });
        } else {
            t.playing = false;
            t.cursor = 0.;
            t.duration = 0.;
        }
        set_bool(
            store,
            "nara.anim.editable",
            add && self.animation.editor.is_some(),
        );
        set_bool(store, "nara.anim.ready", self.animation.editor.is_some());
        set_bool(store, "nara.timeline.ready", !name.is_empty());
        set_bool(store, "nara.timeline.loop", t.looping);
        set_bool(store, "nara.timeline.add", add);
        set_bool(store, "nara.timeline.multi", t.multi);
        set_bool(store, "nara.timeline.solo", t.solo);
        set_bool(store, "nara.timeline.selection", selection > 0);
        set_bool(
            store,
            "nara.timeline.single",
            selection <= 1 && t.selected.is_some(),
        );
        set_bool(
            store,
            "nara.timeline.remove",
            selection > 0 || t.selected.is_some(),
        );
        set_str(
            store,
            "nara.timeline.grid",
            t.grid
                .fps()
                .map_or_else(|| "Snap off".into(), |fps| format!("{fps} fps")),
        );
        set_bool(store, "nara.timeline.cycle", cycle);
        set_bool(
            store,
            "nara.timeline.dirty",
            self.animation.dirty() || self.flipbook.dirty(),
        );
        set_str(store, "nara.timeline.clip", name);
        set_str(store, "nara.timeline.summary", summary);
        set_str(
            store,
            "nara.timeline.error",
            format!("{}{}", self.animation.error, self.flipbook.error),
        );
        set_value(store, "nara.timeline.width", UiValue::F64(t.width()));
        if t.ruler != Some((t.view, t.duration))
            || store
                .find_path("nara.timeline.ticks")
                .and_then(|path| store.get(path))
                .and_then(UiValue::as_list)
                .is_none_or(|rows| rows.is_empty())
        {
            let divisions = (t.width() / 80.) as usize;
            crate::panels::sync_indexed_rows(store, "nara.timeline.ticks", divisions + 1, |i| {
                let x = i as f64 * t.width() / divisions as f64;
                let time = t.view.fraction(x) * t.duration;
                [
                    ("x", UiValue::F64(x)),
                    ("label", format!("{time:.0}").into()),
                ]
            });
            t.ruler = Some((t.view, t.duration));
        }
        // Flipbook frame indices can keep their ID while their start times change.
        if self.animation.editor.is_none() || !sync_property_lanes(store, &lanes) {
            set_value(
                store,
                "nara.timeline.lanes",
                list(lanes.into_iter().map(ProjectedLane::into_value)),
            );
        }
        t.publish_clock(store);
    }
}

impl Transport {
    fn can_preview(&self, ws: &Workspace, asset: Option<&VfsPath>) -> bool {
        !self.cancelled && asset == ws.selected_asset.as_ref() && !ws.session().gesture_active()
    }

    fn project_key(&self, id: u64, time: Duration, selected: bool) -> Option<ProjectedKey> {
        let time = millis(time);
        let x = self.x(time);
        (0.0..=self.width()).contains(&x).then_some(ProjectedKey {
            id,
            x,
            selected,
            time,
        })
    }
}

struct ProjectedKey {
    id: u64,
    x: f64,
    selected: bool,
    time: f64,
}

struct ProjectedLane {
    index: usize,
    label: String,
    active: bool,
    diamonds: Vec<ProjectedKey>,
}

impl ProjectedLane {
    fn into_value(self) -> UiValue {
        let index = self.index;
        let diamonds = self.diamonds.into_iter().map(|key| {
            obj([
                ("id", format!("{index}:{}", key.id).into()),
                ("handle", UiValue::U64(key.id + 1)),
                ("x", UiValue::F64(key.x)),
                ("active", UiValue::Bool(key.selected)),
                ("label", format!("Key at {} ms", key.time).into()),
            ])
        });
        obj([
            ("id", format!("{index}:").into()),
            ("label", self.label.into()),
            ("active", UiValue::Bool(self.active)),
            ("diamonds", list(diamonds)),
        ])
    }

    fn matches(&self, value: &UiValue) -> bool {
        let Some(row) = value.as_object() else {
            return false;
        };
        let Some(keys) = row.get("diamonds").and_then(UiValue::as_list) else {
            return false;
        };
        row.get("id").and_then(UiValue::as_str) == Some(format!("{}:", self.index).as_str())
            && row.get("label").and_then(UiValue::as_str) == Some(self.label.as_str())
            && keys.len() == self.diamonds.len()
            && keys.iter().zip(&self.diamonds).all(|(item, key)| {
                item.as_object().and_then(|obj| obj.get("handle"))
                    == Some(&UiValue::U64(key.id + 1))
            })
    }
}

// Check all row identities before publishing any scalar changes. Filtering,
// insertion and retiming can change both nested list keys and drag handles.
fn sync_property_lanes(store: &mut DataStore, lanes: &[ProjectedLane]) -> bool {
    use fret_data::store::ValueStep::{Field, Index};

    let path = store.path("nara.timeline.lanes");
    let Some(rows) = store.get(path).and_then(UiValue::as_list) else {
        return false;
    };
    if rows.len() != lanes.len() || !lanes.iter().zip(rows).all(|(lane, row)| lane.matches(row)) {
        return false;
    }
    for (i, lane) in lanes.iter().enumerate() {
        let active = UiValue::Bool(lane.active);
        let _ = store.update_in_place(path, &[Index(i), Field("active")], active);
        for (j, key) in lane.diamonds.iter().enumerate() {
            for (field, value) in [
                ("x", UiValue::F64(key.x)),
                ("active", UiValue::Bool(key.selected)),
            ] {
                let steps = [Index(i), Field("diamonds"), Index(j), Field(field)];
                let _ = store.update_in_place(path, &steps, value);
            }
        }
    }
    true
}

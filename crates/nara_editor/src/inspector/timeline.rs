//! A separate presentation of the inspector sessions. Preview ticks never enter Undo.
use super::*;
use nara_editor_core::{
    AnimationTimelineCommand as Cmd, FlipbookCommand,
    animation_timeline::{Easing, FrameGrid, KeySelectionEdit, TimelineView, tick},
};

#[derive(Default)]
pub(super) struct Transport {
    pub(super) playing: bool,
    looping: bool,
    ping_pong: bool,
    flipbook_mode: Option<nara_sprite_anim::PlaybackMode>,
    returning: bool,
    cancelled: bool,
    binding: Option<EntityUuid>,
    view: TimelineView,
    grid: FrameGrid,
    multi: bool,
    solo: bool,
    ruler: Option<(TimelineView, f64)>,
    cursor: f64,
    source: Option<nara_core::vfs::VfsPath>,
    duration: f64,
    selected: Option<usize>,
    frames: Vec<u64>,
}

impl Transport {
    fn advance(&mut self, seconds: f32) {
        if !self.playing {
            return;
        }
        let elapsed = if seconds.is_finite() {
            f64::from(seconds.max(0.)) * 1000.
        } else {
            0.
        };
        self.cursor = self.cursor.clamp(0., self.duration);
        if self.ping_pong && self.duration > 0. {
            let end = self.duration;
            let period = end * 2.;
            let phase = if self.returning {
                period - self.cursor
            } else {
                self.cursor
            } + elapsed;
            let phase = if self.looping {
                phase % period
            } else {
                phase.min(period)
            };
            self.returning = phase >= end && phase < period;
            self.cursor = phase.min(period - phase);
            self.playing = phase < period;
            return;
        }
        self.cursor += elapsed;
        if self.cursor >= self.duration {
            if self.looping && self.duration > 0. {
                if self.cursor > self.duration {
                    self.cursor %= self.duration;
                }
            } else {
                self.cursor = self.duration;
                self.playing = false;
            }
        }
    }
    fn width(&self) -> f64 {
        self.view.width()
    }
    fn x(&self, time: f64) -> f64 {
        self.view.x(time / self.duration.max(f64::EPSILON))
    }
    fn frame(&self) -> usize {
        if self.frames.is_empty() {
            (self.cursor * f64::from(self.grid.fps().unwrap_or(60)) / 1000.).round() as usize
        } else {
            self.frames
                .partition_point(|t| *t <= self.cursor as u64)
                .saturating_sub(1)
        }
    }
    fn flipbook_step(&self, forward: bool) -> u64 {
        let frame = if forward {
            self.frame() + 1
        } else {
            self.frame().saturating_sub(1)
        };
        self.frames
            .get(frame)
            .copied()
            .unwrap_or(self.duration as u64)
    }
    fn publish_clock(&self, store: &mut DataStore) {
        set_bool(store, "nara.timeline.playing", self.playing);
        set_bool(
            store,
            "nara.timeline.head_visible",
            (0.0..=self.width()).contains(&self.x(self.cursor)),
        );
        set_value(
            store,
            "nara.timeline.head",
            UiValue::F64(self.x(self.cursor)),
        );
        set_str(
            store,
            "nara.timeline.clock",
            format!(
                "{:.0} / {} ms · F{}",
                self.cursor,
                self.duration,
                self.frame()
            ),
        );
    }
}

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
    pub(crate) const KEY_DRAG_KIND: i64 = 0x4E41_524B;

    pub(crate) fn timeline_view_command(action: &str) -> bool {
        matches!(
            action,
            "in" | "out" | "pan_left" | "pan_right" | "fit" | "solo" | "multi" | "snap"
        )
    }

    pub(crate) fn zoom_timeline(&mut self, content_x: f32, dy: f32) -> bool {
        // The track header occupies 172 dp and the diamond centre is inset 8 dp.
        let x = content_x - 180.;
        let view = &mut self.transport.view;
        if !(0.0..=view.width() as f32).contains(&x) {
            return false;
        }
        let before = *view;
        let factor = (-f64::from(dy) * 0.002).exp().clamp(0.5, 2.);
        view.zoom_at(x, factor).is_ok() && *view != before
    }

    pub fn move_timeline_key(&mut self, handle: u64, local_x: f32, ws: &mut Workspace) {
        let t = &mut self.transport;
        let Some(editor) = &mut self.animation.editor else {
            return;
        };
        let Some(track_index) = editor.selected_track_index() else {
            return;
        };
        if self.animation.selection != ws.selected_asset || handle == 0 {
            return;
        }
        let Some(key_index) = editor.selected_key_index(handle - 1) else {
            return;
        };
        if !local_x.is_finite() {
            return;
        }
        let fraction = t.view.fraction(f64::from(local_x) - 8.);
        let target = editor.clip().duration().mul_f64(fraction);
        t.playing = false;
        t.cancelled = false;
        self.animation.refresh = true;
        self.animation.error.clear();
        let result = t.grid.snap(target).and_then(|time| {
            editor.apply(Cmd::MoveTo {
                track_index,
                key_index,
                time: time.min(editor.clip().duration()),
            })
        });
        if let Err(error) = result {
            self.animation.error = error.to_string();
            ws.warn(&self.animation.error);
        }
    }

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
        if self.transport.cancelled
            || self.animation.selection != ws.selected_asset
            || ws.session().gesture_active()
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
        if self.transport.cancelled
            || self.flipbook.selection != ws.selected_asset
            || ws.session().gesture_active()
        {
            return None;
        }
        let clip = self.flipbook.editor.as_ref()?.selected_clip()?;
        // The timeline cursor already reflects the return leg and can sit at the exact end.
        let time = std::time::Duration::from_secs_f64(self.transport.cursor / 1000.).min(
            clip.duration()
                .saturating_sub(std::time::Duration::from_nanos(1)),
        );
        Some((self.transport.binding?, clip, time))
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
            self.transport.advance(delta);
            if let Some(editor) = &mut self.animation.editor {
                let _ = editor.apply(Cmd::SetPlayhead(std::time::Duration::from_secs_f64(
                    self.transport.cursor / 1000.,
                )));
            }
            if !force && self.transport.playing {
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
        let mut patch_lanes = false;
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
            t.duration = editor.clip().duration().as_secs_f64() * 1000.;
            t.ping_pong = editor.mode()
                == nara_editor_core::animation_timeline::PropertyPlaybackMode::PingPong;
            if !t.playing {
                t.cursor = editor.playhead().as_secs_f64() * 1000.;
            }
            selection = editor.selected_key_count();
            let tracks = editor.track_summaries();
            let mut projection = Vec::new();
            for (index, track) in tracks.iter().enumerate() {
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
                    let selected = if selection == 0 && !t.multi {
                        active && tick(key.time) == tick(editor.playhead())
                    } else {
                        editor.key_selected(index, i)
                    };
                    if selected && active && tick(key.time) == tick(editor.playhead()) {
                        t.selected = Some(i);
                        cycle = track.editable_easing && selection <= 1;
                        summary = format!(
                            "{} · {:?} · {} ms",
                            easing_label(key.easing, key.tangents.is_some()),
                            key.value,
                            key.time.as_secs_f64() * 1000.
                        );
                    }
                    let time = key.time.as_secs_f64() * 1000.;
                    let x = t.x(time);
                    if (0.0..=t.width()).contains(&x) {
                        diamonds.push(ProjectedKey {
                            id: tick(key.time).as_i64() as u64,
                            x,
                            selected,
                            time,
                        });
                    }
                }
                projection.push(ProjectedLane {
                    index,
                    label: &track.label,
                    active,
                    diamonds,
                });
            }
            if selection > 1 || (selection > 0 && t.selected.is_none()) {
                summary = format!("{selection} selected across all tracks");
            }
            patch_lanes = sync_property_lanes(store, &projection);
            if !patch_lanes {
                lanes.extend(projection.into_iter().map(ProjectedLane::into_value));
            }
        } else if let Some(editor) = &self.flipbook.editor
            && let Some(clip) = editor.selected_clip_name()
        {
            let active = ws.session().selection().active();
            t.binding = ws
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
                            let matches = animator.as_ref().is_some_and(|a| a.set == asset.id)
                                || sprite
                                    .as_ref()
                                    .is_some_and(|s| s.flipbook == Some(asset.id));
                            matches.then_some((row.id, sprite.is_some()))
                        })
                        .max_by_key(|(id, spatial)| (*spatial, Some(*id) == active))
                        .map(|(id, _)| id)
                });
            let mode = editor.selected_clip().map(nara_sprite_anim::Clip::mode);
            if t.flipbook_mode != mode {
                t.flipbook_mode = mode;
                t.looping = mode != Some(nara_sprite_anim::PlaybackMode::Once);
                t.returning = false;
            }
            t.ping_pong = mode == Some(nara_sprite_anim::PlaybackMode::PingPong);
            name = clip.to_owned();
            t.duration = editor.clip_duration_ms(clip).unwrap_or_default() as f64;
            t.cursor = t.cursor.min(t.duration);
            t.frames = editor
                .frame_timings(clip)
                .unwrap_or_default()
                .into_iter()
                .map(|f| f.start_ms)
                .collect();
            let mut diamonds = Vec::new();
            for (i, &ms) in t.frames.iter().enumerate() {
                let selected = i == t.frame();
                if selected {
                    t.selected = Some(i);
                    add = true;
                    summary = format!("Step · Frame {i} · {ms} ms");
                }
                let x = t.x(ms as f64);
                if (0.0..=t.width()).contains(&x) {
                    diamonds.push(diamond(0, i as u64, x, selected, ms as f64));
                }
            }
            lanes.push(lane(0, "Sprite frames".into(), true, diamonds));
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
        if !patch_lanes {
            set_value(store, "nara.timeline.lanes", list(lanes));
        }
        t.publish_clock(store);
    }

    pub fn timeline_command(&mut self, action: &str, store: &mut DataStore, ws: &mut Workspace) {
        if let Err(error) = self.run_timeline_command(action, store, ws) {
            self.animation.error = error.to_string();
            ws.warn(format!("Timeline: {error}"));
        }
    }
    fn run_timeline_command(
        &mut self,
        action: &str,
        store: &mut DataStore,
        ws: &mut Workspace,
    ) -> anyhow::Result<()> {
        let t = &mut self.transport;
        if t.source != ws.selected_asset {
            return Ok(());
        }
        if matches!(action, "cancel" | "revert") {
            t.cancelled = true;
            t.playing = false;
            if action == "cancel" {
                return Ok(());
            }
        } else if !Self::timeline_view_command(action) && !matches!(action, "save" | "loop") {
            t.cancelled = false;
        }
        match action {
            "play" if !t.playing => {
                if t.cursor >= t.duration && !t.ping_pong {
                    t.cursor = 0.;
                }
                t.playing = t.duration > 0.;
                return Ok(());
            }
            "loop" => {
                t.looping = !t.looping;
                return Ok(());
            }
            "in" | "out" => {
                let anchor = t.x(t.cursor) as f32;
                t.view
                    .zoom_at(anchor, if action == "in" { 1.25 } else { 0.8 })?;
                return Ok(());
            }
            "pan_left" | "pan_right" => {
                t.view
                    .pan(if action == "pan_left" { -120. } else { 120. })?;
                return Ok(());
            }
            "fit" => {
                t.view = TimelineView::default();
                return Ok(());
            }
            "snap" => {
                t.grid = match t.grid {
                    FrameGrid::Free => FrameGrid::Fps24,
                    FrameGrid::Fps24 => FrameGrid::Fps30,
                    FrameGrid::Fps30 => FrameGrid::Fps60,
                    FrameGrid::Fps60 => FrameGrid::Free,
                };
                return Ok(());
            }
            "multi" => {
                t.multi = !t.multi;
                return Ok(());
            }
            "solo" => {
                t.solo = !t.solo;
                return Ok(());
            }
            _ => t.playing = false,
        }
        if let Some(editor) = &mut self.animation.editor {
            self.animation.refresh = true;
            if action == "play" {
                return Ok(());
            }
            self.animation.error.clear();
            let track_index = editor.selected_track_index().unwrap_or_default();
            let batch = match action {
                "nudge_left" | "nudge_right" => Some(KeySelectionEdit::Nudge {
                    grid: t.grid,
                    forward: action == "nudge_right",
                }),
                "duplicate_selected" => Some(KeySelectionEdit::Duplicate(t.grid)),
                "remove" if editor.selected_key_count() > 0 => Some(KeySelectionEdit::Delete),
                _ => None,
            };
            if let Some(edit) = batch {
                editor.apply(Cmd::EditSelection(edit))?;
                t.cursor = editor.playhead().as_secs_f64() * 1000.;
                return Ok(());
            }
            if matches!(action, "scrub" | "move" | "add" | "value") {
                let time = crate::panels::get_str(store, "nara.anim.time_input")
                    .unwrap_or_default()
                    .trim();
                let time = if time.is_empty() || action == "value" {
                    editor.playhead()
                } else {
                    std::time::Duration::from_millis(time.parse()?)
                };
                let time = t.grid.snap(time)?;
                let selected = || {
                    editor
                        .selected_key_index(tick(editor.playhead()).as_i64() as u64)
                        .ok_or_else(|| anyhow::anyhow!("Select a keyframe"))
                };
                let command = match action {
                    "scrub" => Cmd::SetPlayhead(time),
                    "move" => Cmd::MoveTo {
                        track_index,
                        key_index: selected()?,
                        time,
                    },
                    "value" => {
                        let key_index = selected()?;
                        let keys = editor.selected_track_keys();
                        let template = &keys
                            .get(key_index)
                            .ok_or_else(|| anyhow::anyhow!("Select a keyframe"))?
                            .value;
                        let input = crate::panels::get_str(store, "nara.anim.value_input")
                            .unwrap_or_default();
                        Cmd::SetKeyValue {
                            track_index,
                            key_index,
                            value: animation::parse_value(template, input)?,
                        }
                    }
                    _ => Cmd::InsertAt { track_index, time },
                };
                editor.apply(command)?;
                if matches!(action, "scrub" | "add") && !t.multi {
                    editor.clear_key_selection();
                }
                t.cursor = editor.playhead().as_secs_f64() * 1000.;
                t.returning = false;
                set_str(store, "nara.anim.time_input", "");
                set_str(store, "nara.anim.value_input", "");
                return Ok(());
            }
            if let Some((track, key)) = action.split_once(':') {
                let index = track.parse()?;
                if key.is_empty() {
                    editor.apply(Cmd::SelectTrack(index))?;
                } else {
                    let id = key.parse()?;
                    editor.select_key(index, id, t.multi)?;
                    t.selected = editor.selected_key_index(id);
                    t.cursor = editor.playhead().as_secs_f64() * 1000.;
                }
                return Ok(());
            }
            if matches!(action, "prev" | "next") {
                let cursor = std::time::Duration::from_secs_f64(t.cursor / 1000.);
                let time =
                    t.grid
                        .adjacent_frame(cursor, editor.clip().duration(), action == "next");
                editor.apply(Cmd::SetPlayhead(time))?;
                t.cursor = time.as_secs_f64() * 1000.;
                t.returning = false;
                if !t.multi {
                    editor.clear_key_selection();
                }
                return Ok(());
            }
            let payload = t
                .selected
                .map(|_| tick(editor.playhead()).as_i64().to_string());
            let command = match action {
                "remove" => "remove_key",
                "cycle" => "cycle",
                other => other,
            };
            self.edit_animation(command, payload.as_deref(), store, ws);
        } else if let Some(editor) = &mut self.flipbook.editor {
            let mut seek = match action {
                "play" => Some(t.cursor.round() as u64),
                "prev" | "next" => Some(t.flipbook_step(action == "next")),
                _ => None,
            };
            if let Some((_, key)) = action.split_once(':')
                && !key.is_empty()
            {
                seek = t.frames.get(key.parse::<usize>()?).copied();
            }
            if let Some(ms) = seek {
                t.cursor = ms as f64;
                return Ok(());
            }
            if matches!(action, "add" | "remove") {
                if t.frames.is_empty() {
                    return Ok(());
                }
                let frame = t.frame();
                let clip = editor.selected_clip_name().unwrap_or_default().to_owned();
                self.flipbook.refresh = true;
                editor.apply(if action == "add" {
                    FlipbookCommand::DuplicateFrame { clip, frame }
                } else {
                    FlipbookCommand::DeleteFrame { clip, frame }
                })?;
            } else {
                self.edit_flipbook(action, ws);
            }
        }
        Ok(())
    }
}

struct ProjectedKey {
    id: u64,
    x: f64,
    selected: bool,
    time: f64,
}

struct ProjectedLane<'a> {
    index: usize,
    label: &'a str,
    active: bool,
    diamonds: Vec<ProjectedKey>,
}

impl ProjectedLane<'_> {
    fn into_value(self) -> UiValue {
        let diamonds = self
            .diamonds
            .into_iter()
            .map(|key| diamond(self.index, key.id, key.x, key.selected, key.time))
            .collect();
        lane(self.index, self.label.to_owned(), self.active, diamonds)
    }

    fn matches(&self, value: &UiValue) -> bool {
        let Some(row) = value.as_object() else {
            return false;
        };
        let Some(keys) = row.get("diamonds").and_then(UiValue::as_list) else {
            return false;
        };
        row.get("id").and_then(UiValue::as_str) == Some(format!("{}:", self.index).as_str())
            && row.get("label").and_then(UiValue::as_str) == Some(self.label)
            && keys.len() == self.diamonds.len()
            && keys.iter().zip(&self.diamonds).all(|(item, key)| {
                item.as_object().and_then(|obj| obj.get("handle"))
                    == Some(&UiValue::U64(key.id + 1))
            })
    }
}

// Check all row identities before publishing any scalar changes. Filtering,
// insertion and retiming can change both nested list keys and drag handles.
fn sync_property_lanes(store: &mut DataStore, lanes: &[ProjectedLane<'_>]) -> bool {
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

fn diamond(track: usize, index: u64, x: f64, selected: bool, time: f64) -> UiValue {
    obj([
        ("id", format!("{track}:{index}").into()),
        ("handle", UiValue::U64(index + 1)),
        ("x", UiValue::F64(x)),
        ("active", UiValue::Bool(selected)),
        ("label", format!("Key at {time} ms").into()),
    ])
}
fn lane(index: usize, label: String, active: bool, diamonds: Vec<UiValue>) -> UiValue {
    obj([
        ("id", format!("{index}:").into()),
        ("label", label.into()),
        ("active", UiValue::Bool(active)),
        ("diamonds", list(diamonds)),
    ])
}

#[test]
fn transport_keeps_fractional_time_and_wraps_at_duration() {
    let mut t = Transport {
        duration: 1000.,
        playing: true,
        looping: true,
        ..Default::default()
    };
    t.advance(1.);
    assert_eq!(t.cursor, 1000.);
    t.advance(0.25);
    assert_eq!(t.cursor, 250.);
    assert_eq!(t.frame(), 15);
    assert_eq!(
        t.grid
            .adjacent_frame(
                std::time::Duration::from_millis(250),
                std::time::Duration::from_secs(1),
                false
            )
            .as_nanos(),
        233_333_333
    );
    t.looping = false;
    t.advance(0.8);
    assert_eq!(t.cursor, 1000.);
    assert!(!t.playing);
}
#[test]
fn property_frame_commands_keep_partial_last_frames_and_short_clips() {
    use nara_core::vfs::VfsPath;
    use std::time::Duration;

    let (_tmp, mut ws) = crate::workspace::fixture();
    for ns in [1_005_000_000, 5_000_005] {
        let asset = VfsPath::new(format!("step-{ns}.anim.ron")).unwrap();
        std::fs::write(ws.project.asset_directory().join(asset.as_str()), format!(
            r#"(duration_ns: {ns}, tracks: [(component: "game.Test", path: "a", keyframes: [(time_ns: 0, value: F32(1.0))])])"#
        )).unwrap();
        ws.selected_asset = Some(asset);
        let mut panel = InspectorPanel::default();
        let mut store = DataStore::new();
        InspectorPanel::seed_timeline(&mut store);
        panel.sync_timeline(&mut store, &ws, 0., true);
        let end = Duration::from_nanos(ns);
        let last = Duration::from_secs(ns / 1_000_000_000);
        for grid in [FrameGrid::Fps24, FrameGrid::Fps30, FrameGrid::Fps60] {
            panel.transport.grid = grid;
            panel.transport.cursor = last.as_secs_f64() * 1000.;
            for (action, expected) in [("next", end), ("next", end), ("prev", last)] {
                panel
                    .run_timeline_command(action, &mut store, &mut ws)
                    .unwrap();
                assert_eq!(
                    panel.animation.editor.as_ref().unwrap().playhead(),
                    expected
                );
            }
            let frame = grid.adjacent_frame(Duration::ZERO, end, true);
            assert_eq!(grid.adjacent_frame(frame, end, false), Duration::ZERO);
            if end > Duration::from_secs(1) {
                let between = frame + Duration::from_millis(1);
                assert_eq!(grid.adjacent_frame(between, end, false), frame);
                assert_eq!(
                    grid.adjacent_frame(between, end, true),
                    grid.adjacent_frame(frame, end, true)
                );
            }
        }
    }
}

#[test]
fn flipbook_binds_the_spatial_actor_and_previews_unsaved_playback_modes() {
    use nara_scene::components::{Sprite3dSource, SpriteAnimatorSource};
    use nara_sprite_anim::PlaybackMode;
    let (_tmp, mut ws) = crate::workspace::fixture();
    let path = VfsPath::new("courier.flipbook.ron").unwrap();
    let set = ws.project.asset_reference(&path).unwrap().id;
    ws.selected_asset = Some(path);
    let mut panel = InspectorPanel::default();
    let mut store = DataStore::new();
    InspectorPanel::seed_timeline(&mut store);
    panel.sync_timeline(&mut store, &ws, 0., true);
    let (courier, _, _) = panel.flipbook_preview(&ws).unwrap();
    let actor = ws
        .session()
        .preview_scene()
        .entities
        .iter()
        .find(|row| row.typed::<SpriteAnimatorSource>().unwrap().is_none())
        .unwrap()
        .id;
    let mut row = nara_scene::authoring::SceneEntity::new(actor, "Actor");
    row.set(&Sprite3dSource {
        flipbook: Some(set),
        flipbook_clip: Some("idle".into()),
        ..Default::default()
    })
    .unwrap();
    let (component, value) = row.components.into_iter().next().unwrap();
    assert!(ws.apply(EditorCommand::SetComponent {
        entities: vec![actor],
        component,
        value
    }));
    ws.select([courier]);
    for (mode, looping, ping_pong) in [
        (PlaybackMode::Once, false, false),
        (PlaybackMode::PingPong, true, true),
        (PlaybackMode::Loop, true, false),
    ] {
        panel
            .flipbook
            .editor
            .as_mut()
            .unwrap()
            .apply(FlipbookCommand::SetPlaybackMode {
                clip: "idle".into(),
                mode,
            })
            .unwrap();
        panel.sync_timeline(&mut store, &ws, 0., true);
        let (target, clip, _) = panel.flipbook_preview(&ws).unwrap();
        assert_eq!((target, clip.mode()), (actor, mode));
        assert_eq!(
            (panel.transport.looping, panel.transport.ping_pong),
            (looping, ping_pong)
        );
    }
    panel.timeline_command("loop", &mut store, &mut ws);
    panel.sync_timeline(&mut store, &ws, 0., true);
    assert!(!panel.transport.looping);
    panel.timeline_command("cancel", &mut store, &mut ws);
    assert!(panel.flipbook_preview(&ws).is_none());
}

#[test]
fn duplicate_uses_the_frame_reached_during_playback() {
    let (_tmp, mut ws) = crate::workspace::fixture();
    ws.selected_asset = Some(nara_core::vfs::VfsPath::new("courier.flipbook.ron").unwrap());
    let mut panel = InspectorPanel::default();
    let mut store = DataStore::new();
    InspectorPanel::seed_timeline(&mut store);
    panel.sync_timeline(&mut store, &ws, 0., true);
    panel
        .flipbook
        .editor
        .as_mut()
        .unwrap()
        .apply(FlipbookCommand::SelectClip("thrust".into()))
        .unwrap();
    panel.sync_timeline(&mut store, &ws, 0., true);
    panel.timeline_command("play", &mut store, &mut ws);
    panel.sync_timeline(&mut store, &ws, 0.14, false);
    assert_eq!(panel.transport.frame(), 1);
    panel.timeline_command("add", &mut store, &mut ws);
    let frames = panel
        .flipbook
        .editor
        .as_ref()
        .unwrap()
        .selected_clip()
        .unwrap()
        .frames();
    assert_eq!(frames.len(), 3);
    assert_eq!(frames[1], frames[2]);
    assert_ne!(frames[0], frames[1]);
}

#[test]
fn timeline_selection_survives_solo_zoom_snap_and_history() {
    use crate::panels::get_bool;
    use nara_core::vfs::VfsPath;
    use nara_editor_core::ns_to_tick;

    let (_tmp, mut ws) = crate::workspace::fixture();
    let asset = VfsPath::new("selection.anim.ron").unwrap();
    std::fs::write(
        ws.project.asset_directory().join(asset.as_str()),
        r#"(duration_ns: 1000000000, tracks: [
            (component: "game.Test", path: "a", keyframes: [
                (time_ns: 100000, value: F32(1.0)), (time_ns: 200000, value: F32(2.0)),
            ]),
            (component: "game.Test", path: "b", keyframes: [
                (time_ns: 200000, value: F32(3.0)), (time_ns: 500000000, value: F32(4.0)),
            ]),
        ])"#,
    )
    .unwrap();
    ws.selected_asset = Some(asset);
    let mut panel = InspectorPanel::default();
    let mut store = DataStore::new();
    InspectorPanel::seed_timeline(&mut store);
    panel.sync_timeline(&mut store, &ws, 0., true);
    let lanes = store.path("nara.timeline.lanes");
    let ticks = store.path("nara.timeline.ticks");
    let id = ns_to_tick(200_000).as_i64();
    let ruler = store.revision(ticks);
    for action in [format!("0:{id}"), "multi".into(), format!("1:{id}")] {
        panel
            .run_timeline_command(&action, &mut store, &mut ws)
            .unwrap();
        panel.sync_timeline(&mut store, &ws, 0., true);
    }
    assert_eq!(store.revision(ticks), ruler);
    let rows = store.get(lanes).unwrap().as_list().unwrap();
    for (i, j) in [(0usize, 1usize), (1, 0)] {
        let keys = rows[i].as_object().unwrap()["diamonds"].as_list().unwrap();
        assert_eq!(keys[j].as_object().unwrap()["active"], UiValue::Bool(true));
    }
    let before = store.value_revision();
    panel.sync_timeline(&mut store, &ws, 0., true);
    assert_eq!(store.value_revision(), before);
    assert!(panel.zoom_timeline(340., -120.));
    assert!((panel.transport.view.x(0.25) - 160.).abs() < 1e-5);
    panel.timeline_command("fit", &mut store, &mut ws);
    let anchor = panel.transport.x(panel.transport.cursor);
    for action in ["solo", "in", "snap"] {
        panel
            .run_timeline_command(action, &mut store, &mut ws)
            .unwrap();
        panel.sync_timeline(&mut store, &ws, 0., true);
    }
    assert!((panel.transport.x(panel.transport.cursor) - anchor).abs() < 1e-5);
    assert_eq!(store.get(lanes).unwrap().as_list().unwrap().len(), 1);
    assert_eq!(get_bool(&store, "nara.timeline.selection"), Some(true));
    let original = panel.animation.editor.as_ref().unwrap().clip().clone();
    for action in ["pan_right", "fit", "solo", "nudge_right"] {
        panel
            .run_timeline_command(action, &mut store, &mut ws)
            .unwrap();
        panel.sync_timeline(&mut store, &ws, 0., true);
    }
    let editor = panel.animation.editor.as_ref().unwrap();
    assert_eq!(editor.selected_key_count(), 2);
    let moved = editor.clip().clone();
    for (i, j) in [(0usize, 1usize), (1, 0)] {
        let time = moved.tracks()[i].keyframes()[j].time;
        assert_eq!(
            tick(time).as_i64(),
            id + ns_to_tick(1_000_000_000).as_i64() / 24
        );
    }
    panel.timeline_command("undo", &mut store, &mut ws);
    assert_eq!(panel.animation.editor.as_ref().unwrap().clip(), &original);
    panel.timeline_command("redo", &mut store, &mut ws);
    assert_eq!(panel.animation.editor.as_ref().unwrap().clip(), &moved);
}

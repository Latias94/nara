//! A separate presentation of the inspector sessions. Preview ticks never enter Undo.
use super::*;
use nara_editor_core::{
    AnimationTimelineCommand as Cmd, FlipbookCommand,
    animation_timeline::{Easing, tick},
};

#[derive(Default)]
pub(super) struct Transport {
    pub(super) playing: bool,
    looping: bool,
    ping_pong: bool,
    returning: bool,
    cancelled: bool,
    binding: Option<EntityUuid>,
    zoom: i8,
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
        640. * 2f64.powi(self.zoom.into())
    }
    fn x(&self, time: f64) -> f64 {
        time / self.duration.max(f64::EPSILON) * self.width()
    }
    fn frame(&self) -> usize {
        if self.frames.is_empty() {
            (self.cursor * 60. / 1000.).round() as usize
        } else {
            self.frames
                .partition_point(|t| *t <= self.cursor as u64)
                .saturating_sub(1)
        }
    }
    fn step(&self, forward: bool) -> u64 {
        let frame = if forward {
            self.frame() + 1
        } else {
            self.frame().saturating_sub(1)
        };
        if self.frames.is_empty() {
            ((frame as f64 * 1000. / 60.).round() as u64).min(self.duration.ceil() as u64)
        } else {
            self.frames
                .get(frame)
                .copied()
                .unwrap_or(self.duration as u64)
        }
    }
    fn publish_clock(&self, store: &mut DataStore) {
        set_bool(store, "nara.timeline.playing", self.playing);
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

    pub(crate) fn move_timeline_key(&mut self, handle: u64, local_x: f32, ws: &mut Workspace) {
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
        let fraction = ((f64::from(local_x) - 8.) / t.width()).clamp(0., 1.);
        let time_ms = (fraction * t.duration).round() as u64;
        t.playing = false;
        t.cancelled = false;
        self.animation.refresh = true;
        self.animation.error.clear();
        if let Err(error) = editor.apply(Cmd::MoveKey {
            track_index,
            key_index,
            time_ms,
        }) {
            self.animation.error = error.to_string();
            ws.warn(&self.animation.error);
        }
    }

    pub(crate) fn seed_timeline(store: &mut DataStore) {
        crate::panels::set_i64(store, "nara.timeline.drag_kind", Self::KEY_DRAG_KIND);
        animation::AnimationInspector::seed(store);
        for field in [
            "playing", "loop", "ready", "add", "remove", "cycle", "dirty",
        ] {
            set_bool(store, &format!("nara.timeline.{field}"), false);
        }
        for field in ["clip", "clock", "summary", "error"] {
            set_str(store, &format!("nara.timeline.{field}"), "");
        }
        set_value(store, "nara.timeline.head", UiValue::F64(0.));
        set_value(store, "nara.timeline.width", UiValue::F64(640.));
        set_value(store, "nara.timeline.ticks", list([]));
        set_value(store, "nara.timeline.lanes", list([]));
    }
    pub(crate) fn animation_preview(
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

    pub(crate) fn timeline_playing(&self) -> bool {
        self.transport.playing
    }
    pub(crate) fn sync_timeline(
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
            for (index, track) in editor.track_summaries().into_iter().enumerate() {
                let active = editor.selected_track_index() == Some(index);
                if active {
                    add = track.editable_channels > 0;
                }
                let mut diamonds = Vec::new();
                for (i, key) in editor.track_keys(index).into_iter().enumerate() {
                    let selected = active && tick(key.time) == tick(editor.playhead());
                    if selected {
                        t.selected = Some(i);
                        cycle = track.editable_easing;
                        summary = format!(
                            "{} · {:?} · {} ms",
                            easing_label(key.easing, key.explicit_tangents),
                            key.value,
                            key.time.as_secs_f64() * 1000.
                        );
                    }
                    diamonds.push(diamond(
                        index,
                        tick(key.time).as_i64() as u64,
                        t.x(key.time.as_secs_f64() * 1000.),
                        selected,
                        key.time.as_secs_f64() * 1000.,
                    ));
                }
                lanes.push(lane(index, track.label, active, diamonds));
            }
        } else if let Some(editor) = &self.flipbook.editor
            && let Some(clip) = editor.selected_clip_name()
        {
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
                diamonds.push(diamond(0, i as u64, t.x(ms as f64), selected, ms as f64));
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
        set_bool(store, "nara.timeline.remove", t.selected.is_some());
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
        let divisions = (t.width() / 80.) as u64;
        set_value(
            store,
            "nara.timeline.ticks",
            list((0..=divisions).map(|i| {
                let fraction = i as f64 / divisions as f64;
                obj([
                    ("id", UiValue::U64(i + 1)),
                    ("x", UiValue::F64(fraction * t.width())),
                    ("label", format!("{:.0}", fraction * t.duration).into()),
                ])
            })),
        );
        set_value(store, "nara.timeline.lanes", list(lanes));
        t.publish_clock(store);
    }

    pub(crate) fn timeline_command(
        &mut self,
        action: &str,
        store: &mut DataStore,
        ws: &mut Workspace,
    ) {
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
        } else if !matches!(action, "save" | "in" | "out" | "loop") {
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
                t.zoom = (t.zoom + if action == "in" { 1 } else { -1 }).clamp(-1, 4);
                return Ok(());
            }
            _ => t.playing = false,
        }
        let mut seek = match action {
            "play" => Some(t.cursor.round() as u64),
            "prev" | "next" => Some(t.step(action == "next")),
            _ => None,
        };
        if let Some(editor) = &mut self.animation.editor {
            self.animation.refresh = true;
            if action == "play" {
                return Ok(());
            }
            self.animation.error.clear();
            let track_index = editor.selected_track_index().unwrap_or_default();
            if matches!(action, "scrub" | "move" | "add" | "value") {
                let time = crate::panels::get_str(store, "nara.anim.time_input")
                    .unwrap_or_default()
                    .trim();
                let time_ms = if time.is_empty() {
                    t.cursor.round() as u64
                } else {
                    time.parse()?
                };
                let selected = || {
                    editor
                        .selected_key_index(tick(editor.playhead()).as_i64() as u64)
                        .ok_or_else(|| anyhow::anyhow!("Select a keyframe"))
                };
                let command = match action {
                    "scrub" => Cmd::SetPlayheadMs(time_ms),
                    "move" => Cmd::MoveKey {
                        track_index,
                        key_index: selected()?,
                        time_ms,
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
                    _ => Cmd::InsertSampledKey {
                        track_index,
                        time_ms,
                    },
                };
                editor.apply(command)?;
                t.cursor = editor.playhead().as_secs_f64() * 1000.;
                t.returning = false;
                set_str(store, "nara.anim.time_input", "");
                set_str(store, "nara.anim.value_input", "");
                return Ok(());
            }
            if let Some((track, key)) = action.split_once(':') {
                let index = track.parse()?;
                editor.apply(Cmd::SelectTrack(index))?;
                if !key.is_empty() {
                    let keys = editor.selected_track_keys();
                    let i = editor
                        .selected_key_index(key.parse()?)
                        .ok_or_else(|| anyhow::anyhow!("The selected keyframe no longer exists"))?;
                    let key = keys
                        .get(i)
                        .ok_or_else(|| anyhow::anyhow!("Select a keyframe"))?;
                    editor.apply(Cmd::SetPlayhead(key.time))?;
                    t.selected = Some(i);
                    t.cursor = key.time.as_secs_f64() * 1000.;
                    return Ok(());
                }
            }
            if let Some(time) = seek {
                editor.apply(Cmd::SetPlayheadMs(time))?;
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
    assert_eq!(t.step(false), 233);
    t.looping = false;
    t.advance(0.8);
    assert_eq!(t.cursor, 1000.);
    assert!(!t.playing);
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

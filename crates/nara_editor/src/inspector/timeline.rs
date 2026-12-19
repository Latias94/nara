//! A separate presentation of the inspector sessions. Preview ticks never enter Undo.
use super::*;
use nara_editor_core::{
    AnimationTimelineCommand as Cmd, FlipbookCommand, animation_timeline::Easing,
};

#[derive(Default)]
pub(super) struct Transport {
    pub(super) playing: bool,
    looping: bool,
    zoom: i8,
    cursor: f64,
    source: Option<nara_core::vfs::VfsPath>,
    duration: u64,
    selected: Option<usize>,
    frames: Vec<u64>,
}

impl Transport {
    fn advance(&mut self, seconds: f32) {
        if !self.playing {
            return;
        }
        self.cursor += f64::from(seconds.max(0.)) * 1000.;
        if self.cursor >= self.duration as f64 {
            if self.looping && self.duration > 0 {
                self.cursor %= self.duration as f64;
            } else {
                self.cursor = self.duration as f64;
                self.playing = false;
            }
        }
    }
    fn width(&self) -> f64 {
        640. * 2f64.powi(self.zoom.into())
    }
    fn x(&self, time: f64) -> f64 {
        time / self.duration.max(1) as f64 * self.width()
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
            ((frame as f64 * 1000. / 60.).round() as u64).min(self.duration)
        } else {
            self.frames.get(frame).copied().unwrap_or(self.duration)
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
    pub(crate) fn seed_timeline(store: &mut DataStore) {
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
            if !force && self.transport.playing {
                self.transport.publish_clock(store);
                return;
            }
            if !self.transport.playing
                && let Some(editor) = &mut self.animation.editor
            {
                if let Err(error) = editor.apply(Cmd::SetPlayheadMs(self.transport.duration)) {
                    self.animation.error = error.to_string();
                }
                self.animation.refresh = true;
            }
        }
        self.animation.load(ws);
        self.flipbook.load(ws);
        let t = &mut self.transport;
        if t.source != ws.selected_asset {
            *t = Transport {
                source: ws.selected_asset.clone(),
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
            t.duration = editor.duration_ms();
            if !t.playing {
                t.cursor = editor.playhead_ms() as f64;
            }
            for (index, track) in editor.track_summaries().into_iter().enumerate() {
                let active = editor.selected_track_index() == Some(index);
                if active {
                    add = track.scalar;
                }
                let mut diamonds = Vec::new();
                for (i, key) in editor.track_keys(index).into_iter().enumerate() {
                    let selected = active && key.time_ms == editor.playhead_ms();
                    if selected {
                        t.selected = Some(i);
                        cycle = track.editable_easing;
                        summary = format!(
                            "{} · {:?} · {} ms",
                            easing_label(key.easing, key.explicit_tangents),
                            key.value,
                            key.time_ms
                        );
                    }
                    diamonds.push(diamond(
                        index,
                        i,
                        t.x(key.time_ms as f64),
                        selected,
                        key.time_ms,
                    ));
                }
                lanes.push(lane(index, track.label, active, diamonds));
            }
        } else if let Some(editor) = &self.flipbook.editor
            && let Some(clip) = editor.selected_clip_name()
        {
            name = clip.to_owned();
            t.duration = editor.clip_duration_ms(clip).unwrap_or_default();
            t.cursor = t.cursor.min(t.duration as f64);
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
                diamonds.push(diamond(0, i, t.x(ms as f64), selected, ms));
            }
            lanes.push(lane(0, "Sprite frames".into(), true, diamonds));
        } else {
            t.playing = false;
            t.cursor = 0.;
            t.duration = 0;
        }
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
                    (
                        "label",
                        format!("{:.0}", fraction * t.duration as f64).into(),
                    ),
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
        match action {
            "play" if !t.playing => {
                if t.cursor >= t.duration as f64 {
                    t.cursor = 0.;
                }
                t.playing = t.duration > 0;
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
            if action == "add" && t.cursor.round() as u64 != editor.playhead_ms() {
                set_str(store, "nara.anim.time_input", format!("{:.0}", t.cursor));
            }
            if let Some((track, key)) = action.split_once(':') {
                let index = track.parse()?;
                editor.apply(Cmd::SelectTrack(index))?;
                if !key.is_empty() {
                    let keys = editor.selected_track_keys();
                    seek = keys.get(key.parse::<usize>()?).map(|k| k.time_ms);
                }
            }
            if let Some(time) = seek {
                editor.apply(Cmd::SetPlayheadMs(time))?;
                return Ok(());
            }
            let payload = t.selected.map(|i| i.to_string());
            let command = match action {
                "add" => "key",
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
                let Some(frame) = t.selected else {
                    return Ok(());
                };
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
fn diamond(track: usize, index: usize, x: f64, selected: bool, time: u64) -> UiValue {
    obj([
        ("id", format!("{track}:{index}").into()),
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
        duration: 1000,
        playing: true,
        looping: true,
        ..Default::default()
    };
    t.advance(1.25);
    assert_eq!(t.cursor, 250.);
    assert_eq!(t.frame(), 15);
    assert_eq!(t.step(false), 233);
    t.looping = false;
    t.advance(0.8);
    assert_eq!(t.cursor, 1000.);
    assert!(!t.playing);
}

//! A separate presentation of the inspector sessions. Preview ticks never enter Undo.
use super::*;
use nara_editor_core::{
    AnimationTimelineCommand as Cmd, FlipbookCommand,
    animation_timeline::{Easing, FrameGrid, KeySelectionEdit, TimelineView, tick},
};
use std::time::Duration;

mod commands;
mod projection;

fn millis(time: Duration) -> f64 {
    time.as_secs_f64() * 1000.
}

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
    frames: Vec<Duration>,
    clip_name: Option<String>,
    elapsed: Duration,
    sampled_frame: usize,
    scan: u64,
}

impl super::flipbook::FlipbookInspector {
    pub(super) fn cycle_clip(&mut self) -> anyhow::Result<()> {
        let Some(editor) = &mut self.editor else {
            return Ok(());
        };
        let next = {
            let set = editor.animation_set();
            let mut names = set.clips().map(|(name, _)| name);
            let current = editor.selected_clip_name();
            names.find(|name| Some(*name) == current);
            names
                .next()
                .or_else(|| set.clips().next().map(|(name, _)| name))
                .map(str::to_owned)
        };
        if let Some(name) = next {
            editor.apply(FlipbookCommand::SelectClip(name))?;
            self.refresh = true;
        }
        Ok(())
    }
}

impl Transport {
    fn focused_key(&self, editor: &nara_editor_core::AnimationTimelineSession) -> Option<usize> {
        let track = editor.selected_track_index()?;
        let key = editor.selected_key_index(tick(editor.playhead()).as_i64() as u64)?;
        let implicit = editor.selected_key_count() == 0 && !self.multi;
        (implicit || editor.key_selected(track, key)).then_some(key)
    }

    fn cursor_time(&self) -> Duration {
        Duration::from_secs_f64(self.cursor / 1000.)
    }

    fn seek_frame(&mut self, time: Duration) {
        self.elapsed = time;
        self.sampled_frame = self
            .frames
            .partition_point(|start| *start <= time)
            .saturating_sub(1);
        self.cursor = millis(time);
    }

    fn advance_flipbook(&mut self, clip: &nara_sprite_anim::Clip, delta: Duration) {
        self.elapsed = self.elapsed.saturating_add(delta);
        if !self.looping && self.elapsed >= clip.period() {
            self.playing = false;
            self.elapsed = clip.period().saturating_sub(Duration::from_nanos(1));
        } else if self.looping && clip.mode() == nara_sprite_anim::PlaybackMode::Once {
            self.elapsed =
                Duration::from_nanos((self.elapsed.as_nanos() % clip.duration().as_nanos()) as u64);
        }
        self.sample_flipbook(clip);
    }

    fn sample_flipbook(&mut self, clip: &nara_sprite_anim::Clip) {
        self.sampled_frame = clip.sample(self.elapsed).index;
        self.cursor = millis(clip.forward_time(self.elapsed));
    }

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
            self.sampled_frame
        }
    }
    fn flipbook_step(&self, forward: bool) -> Duration {
        let frame = if forward {
            self.frame() + 1
        } else {
            self.frame().saturating_sub(1)
        };
        self.frames
            .get(frame)
            .copied()
            .unwrap_or_else(|| self.frames.last().copied().unwrap_or_default())
    }
    fn publish_clock(&self, store: &mut DataStore) {
        let x = self.x(self.cursor);
        set_bool(store, "nara.timeline.playing", self.playing);
        set_bool(
            store,
            "nara.timeline.head_visible",
            (0.0..=self.width()).contains(&x),
        );
        set_value(store, "nara.timeline.head", UiValue::F64(x));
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

#[test]
fn effective_clip_opens_first_and_manual_cycle_survives_sync_and_stop() {
    use nara_scene::components::{Sprite3dSource, SpriteAnimatorSource};
    let (_tmp, mut ws) = crate::workspace::fixture();
    let path = VfsPath::new("courier.flipbook.ron").unwrap();
    let set = ws.project.asset_reference(&path).unwrap().id;
    let actor = ws.create(nara_core::Vec2::ZERO, None, None).unwrap();
    let mut row = nara_scene::authoring::SceneEntity::new(actor, "Actor");
    row.set(&Sprite3dSource {
        flipbook: Some(set),
        flipbook_clip: Some("idle".into()),
        ..Default::default()
    })
    .unwrap();
    row.set(&SpriteAnimatorSource {
        set,
        clip: "thrust".into(),
    })
    .unwrap();
    for (component, value) in row.components {
        assert!(ws.apply(EditorCommand::SetComponent {
            entities: vec![actor],
            component,
            value
        }));
    }
    ws.select([actor]);
    ws.selected_asset = Some(path);
    let mut panel = InspectorPanel::default();
    let mut store = DataStore::new();
    InspectorPanel::seed_timeline(&mut store);
    panel.sync_timeline(&mut store, &ws, 0., true);
    assert_eq!(
        panel.flipbook.editor.as_ref().unwrap().selected_clip_name(),
        Some("thrust")
    );
    for expected in ["idle", "thrust", "idle"] {
        panel.timeline_command("clip", &mut store, &mut ws);
        panel.sync_timeline(&mut store, &ws, 0., true);
        assert_eq!(
            panel.flipbook.editor.as_ref().unwrap().selected_clip_name(),
            Some(expected)
        );
        assert_eq!(panel.flipbook_preview(&ws).unwrap().0, actor);
    }
    panel.timeline_command("add", &mut store, &mut ws);
    panel.timeline_command("cancel", &mut store, &mut ws);
    panel.sync_timeline(&mut store, &ws, 0., true);
    assert!(panel.flipbook_preview(&ws).is_none());
    assert!(panel.flipbook.dirty());
}

#[test]
fn fractional_frame_navigation_and_ping_pong_match_runtime_samples() {
    use nara_sprite_anim::{Clip, Frame, PlaybackMode, SpriteAnimationSet, TextureRegion};
    let (_tmp, mut ws) = crate::workspace::fixture();
    let path = VfsPath::new("courier.flipbook.ron").unwrap();
    let times = [300_000, 16_666_667, 16_666_667, 500_000].map(Duration::from_nanos);
    let clip = Clip::new(
        PlaybackMode::PingPong,
        times.map(|d| Frame::new(TextureRegion::FULL, d).unwrap()),
    )
    .unwrap();
    let set = SpriteAnimationSet::new([("idle".into(), clip.clone())]).unwrap();
    std::fs::write(
        ws.project.asset_directory().join(path.as_str()),
        set.to_ron().unwrap(),
    )
    .unwrap();
    ws.selected_asset = Some(path);
    let mut panel = InspectorPanel::default();
    let mut store = DataStore::new();
    InspectorPanel::seed_timeline(&mut store);
    panel.sync_timeline(&mut store, &ws, 0., true);
    for (action, i) in [
        ("next", 1),
        ("next", 2),
        ("prev", 1),
        ("0:3", 3),
        ("0:0", 0),
    ] {
        panel.timeline_command(action, &mut store, &mut ws);
        panel.sync_timeline(&mut store, &ws, 0., true);
        let (_, _, time) = panel.flipbook_preview(&ws).unwrap();
        assert_eq!(time, times[..i].iter().sum::<Duration>());
        assert_eq!(clip.sample(time).index, i);
    }
    panel.timeline_command("play", &mut store, &mut ws);
    for step in [clip.duration(), times[2], times[1]] {
        panel.transport.advance_flipbook(&clip, step);
        let (_, _, time) = panel.flipbook_preview(&ws).unwrap();
        assert_eq!(panel.transport.frame(), clip.sample(time).index);
    }
    assert_eq!(panel.transport.frame(), 0);
}

#[cfg(test)]
fn timeline_fixture(ws: &mut Workspace, name: &str) {
    let path = nara_core::vfs::VfsPath::new(name).unwrap();
    std::fs::write(
        ws.project.asset_directory().join(path.as_str()),
        r#"(duration_ns: 1000000000, tracks: [
            (component: "game.Test", path: "a", keyframes: [
                (time_ns: 0, value: F32(1.0)), (time_ns: 500000000, value: F32(2.0)),
            ]),
        ])"#,
    )
    .unwrap();
    ws.selected_asset = Some(path);
}

#[test]
fn timeline_inputs_belong_to_the_current_source_and_only_consumed_fields_clear() {
    use crate::panels::get_str;
    let (_tmp, mut ws) = crate::workspace::fixture();
    let mut panel = InspectorPanel::default();
    let mut store = DataStore::new();
    InspectorPanel::seed_timeline(&mut store);
    let time = "nara.anim.time_input";
    let value = "nara.anim.value_input";
    timeline_fixture(&mut ws, "first.anim.ron");
    panel.sync_timeline(&mut store, &ws, 0., true);
    set_str(&mut store, time, "500");
    set_str(&mut store, value, "7");
    panel
        .run_timeline_command("scrub", &mut store, &mut ws)
        .unwrap();
    assert_eq!(get_str(&store, time), Some(""));
    assert_eq!(get_str(&store, value), Some("7"));
    set_str(&mut store, time, "123");
    timeline_fixture(&mut ws, "second.anim.ron");
    panel.sync_timeline(&mut store, &ws, 0., false);
    assert_eq!(get_str(&store, time), Some(""));
    assert_eq!(get_str(&store, value), Some(""));
    set_str(&mut store, time, "123");
    set_str(&mut store, value, "bad");
    assert!(
        panel
            .run_timeline_command("value", &mut store, &mut ws)
            .is_err()
    );
    assert_eq!(get_str(&store, value), Some("bad"));
    set_str(&mut store, value, "7");
    panel
        .run_timeline_command("value", &mut store, &mut ws)
        .unwrap();
    assert_eq!(get_str(&store, time), Some("123"));
    assert_eq!(get_str(&store, value), Some(""));
}

#[test]
fn playback_refreshes_key_focus_between_keys_and_at_the_next_key() {
    use crate::panels::get_bool;
    let (_tmp, mut ws) = crate::workspace::fixture();
    timeline_fixture(&mut ws, "focus.anim.ron");
    let mut panel = InspectorPanel::default();
    let mut store = DataStore::new();
    InspectorPanel::seed_timeline(&mut store);
    panel.sync_timeline(&mut store, &ws, 0., true);
    assert_eq!(panel.transport.selected, Some(0));
    panel.timeline_command("play", &mut store, &mut ws);
    for focus in [None, Some(1)] {
        panel.sync_timeline(&mut store, &ws, 0.25, false);
        assert!(panel.timeline_playing());
        assert_eq!(panel.transport.selected, focus);
        assert_eq!(
            get_bool(&store, "nara.timeline.single"),
            Some(focus.is_some())
        );
        let lanes = store.path("nara.timeline.lanes");
        let row = &store.get(lanes).unwrap().as_list().unwrap()[0];
        let diamonds = row.as_object().unwrap()["diamonds"].as_list().unwrap();
        for (i, diamond) in diamonds.iter().enumerate() {
            assert_eq!(
                diamond.as_object().unwrap()["active"],
                UiValue::Bool(focus == Some(i))
            );
        }
    }
    set_str(&mut store, "nara.anim.value_input", "7");
    panel
        .run_timeline_command("value", &mut store, &mut ws)
        .unwrap();
    let keys = panel
        .animation
        .editor
        .as_ref()
        .unwrap()
        .selected_track_keys();
    assert_eq!(
        keys[0].value,
        nara_editor_core::animation_timeline::KeyframeValue::F32(1.)
    );
    assert_eq!(
        keys[1].value,
        nara_editor_core::animation_timeline::KeyframeValue::F32(7.)
    );
}

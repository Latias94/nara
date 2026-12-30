use super::curves::{FAMILIES, component, interpolation};
use super::*;
use AnimationTimelineCommand::*;

const SOURCE: &str = r#"(
        duration_ns: 1000000001,
        tracks: [
            (component: "game.Test", path: "amount", keyframes: [
                (time_ns: 2, value: F32(1.0)), (time_ns: 500000000, value: F32(2.0)),
            ]),
            (component: "game.Test", path: "caption", keyframes: [
                (time_ns: 3, value: String("first")), (time_ns: 9, value: String("last")),
            ]),
            (component: "game.Test", path: "position", keyframes: [
                (time_ns: 0, value: Vec3((1.0, 2.0, 3.0))),
                (time_ns: 500000000, value: Vec3((3.0, 5.0, 7.0))),
            ]),
        ],
        markers: [(time_ns: 2, name: "intro")],
    )"#;

fn session() -> AnimationTimelineSession {
    let clip = PropertyAnimationClip::from_ron(SOURCE).unwrap();
    AnimationTimelineSession::new("test.anim.ron", clip).unwrap()
}

#[test]
fn multi_channel_selection_moves_and_duplicates_in_single_history_steps() {
    let mut editor = session();
    let before = editor.clip().clone();
    let at = ns_to_tick(500_000_000).as_i64() as u64;
    editor.select_key(0, at, false).unwrap();
    editor.select_key(2, at, true).unwrap();
    assert_eq!(editor.selected_key_count(), 2);
    assert!(editor.select_key(1, 999, false).is_err());
    assert_eq!(editor.selected_track_index(), Some(2));
    editor
        .apply(EditSelection(KeySelectionEdit::Nudge {
            grid: FrameGrid::Fps24,
            forward: true,
        }))
        .unwrap();
    let nudged = editor.clip().clone();
    for index in [0, 2] {
        assert!(editor.key_selected(index, 1));
        assert_eq!(
            tick(nudged.tracks()[index].keyframes()[1].time).as_i64(),
            at as i64 + FLICKS_PER_SECOND / 24
        );
    }
    assert_eq!(editor.to_clip().unwrap(), nudged);
    assert!(editor.undo().unwrap());
    assert_eq!(editor.clip(), &before);
    assert!(editor.redo().unwrap());
    assert_eq!(editor.clip(), &nudged);
    assert_eq!(editor.selected_key_count(), 2);
    editor
        .apply(EditSelection(KeySelectionEdit::Duplicate(FrameGrid::Fps30)))
        .unwrap();
    let duplicated = editor.clip().clone();
    for index in [0, 2] {
        let keys = duplicated.tracks()[index].keyframes();
        assert_eq!(keys.len(), 3);
        assert_eq!(keys[1].value, keys[2].value);
        assert!(editor.key_selected(index, 2));
    }
    editor
        .apply(EditSelection(KeySelectionEdit::Delete))
        .unwrap();
    assert_eq!(editor.clip(), &nudged);
    assert!(editor.undo().unwrap());
    assert_eq!(editor.clip(), &duplicated);
    assert!(editor.undo().unwrap());
    assert_eq!(editor.clip(), &nudged);
    assert!(editor.redo().unwrap());
    assert_eq!(editor.clip(), &duplicated);
    assert!(editor.redo().unwrap());
    assert_eq!(editor.clip(), &nudged);
}

#[test]
fn failed_batch_keeps_sub_millisecond_handles_and_redo() {
    let mut editor = session();
    editor
        .select_key(0, ns_to_tick(2).as_i64() as u64, false)
        .unwrap();
    editor.select_key(2, 0, true).unwrap();
    editor.apply(upsert(4.)).unwrap();
    editor.undo().unwrap();
    let before = editor.clip().clone();
    let edit = KeySelectionEdit::Nudge {
        grid: FrameGrid::Free,
        forward: false,
    };
    assert!(editor.apply(EditSelection(edit)).is_err());
    assert!(editor.key_selected(0, 0));
    assert!(editor.key_selected(2, 0));
    assert_eq!(editor.clip(), &before);
    assert!(editor.redo().unwrap());
}

#[test]
fn frame_grid_uses_exact_ticks_and_free_time_is_lossless() {
    let original = Duration::from_nanos(123_456);
    assert_eq!(FrameGrid::Free.snap(original).unwrap(), original);
    for grid in [FrameGrid::Fps24, FrameGrid::Fps30, FrameGrid::Fps60] {
        let fps = i64::from(grid.fps().unwrap());
        let input = Duration::from_millis((1000 / fps) as u64);
        let snapped = grid.snap(input).unwrap();
        assert_eq!(tick(snapped).as_i64(), FLICKS_PER_SECOND / fps);
        assert_eq!(grid.snap(snapped).unwrap(), snapped);
        let mut editor = session();
        editor
            .apply(InsertAt {
                track_index: 0,
                time: snapped,
            })
            .unwrap();
        assert_eq!(editor.to_clip().unwrap(), *editor.clip());
        assert_eq!(editor.selected_track_keys()[1].time, snapped);
    }
}

#[test]
fn viewport_keeps_cursor_time_and_clamps_at_clip_edges() {
    let mut view = TimelineView::default();
    let anchor = view.fraction(160.);
    view.zoom_at(160., 2.).unwrap();
    assert_eq!(view.x(anchor), 160.);
    view.pan(-1000.).unwrap();
    assert_eq!(view.fraction(0.), 0.);
    view.pan(1000.).unwrap();
    assert_eq!(view.fraction(view.width()), 1.);
    let before = view;
    assert!(view.zoom_at(0., f64::NAN).is_err());
    assert_eq!(view, before);
    view.zoom_at(320., 0.1).unwrap();
    assert_eq!(view, TimelineView::default());
}

fn upsert(value: f32) -> AnimationTimelineCommand {
    UpsertScalarKey {
        track_index: 0,
        time_ms: 1500,
        value,
        easing: Easing::Linear,
    }
}

#[test]
fn nearest_ticks_saturate_and_preserve_source_precision() {
    assert_eq!(ns_to_tick(1_000_000_000), Tick::new(FLICKS_PER_SECOND));
    assert_eq!(ns_to_tick(u64::MAX), Tick::new(i64::MAX));
    assert_eq!(tick_to_ns(Tick::new(-1)), 0);
    for ns in [0, 1, 2, 17, 999_999_999, 4_500_000_000] {
        assert!(tick_to_ns(ns_to_tick(ns)).abs_diff(ns) <= 1);
    }
    let mut editor = session();
    assert!(editor.rebuild_snapshot_row_count().unwrap() >= 6);
    assert_eq!(editor.to_clip().unwrap(), editor.source);
    for (_, family) in FAMILIES {
        for value in family {
            assert_eq!(easing(interpolation(value)).unwrap(), value);
        }
    }
}

#[test]
fn unified_spatial_tracks_keep_their_paths_through_dopesheet_edits() {
    for (component, path, value, channels) in [
        ("nara.Transform", "translation", "Vec3((1.0, 2.0, 3.0))", 3),
        ("nara.Transform", "rotation_z", "F32(12.0)", 1),
        (
            "nara.Transform",
            "rotation_euler",
            "Vec3((1.0, 2.0, 12.0))",
            3,
        ),
        ("nara.Transform", "scale", "Vec3((1.0, -2.0, 3.0))", 3),
        ("nara.RenderOrder2d", "sub_order", "F32(1.25)", 1),
    ] {
        let clip = PropertyAnimationClip::from_ron(&format!(
            r#"(duration_ns:100000000, tracks:[(component:"{component}",path:"{path}",
                    keyframes:[(time_ns:0,value:{value})])])"#,
        ))
        .unwrap();
        let mut editor = AnimationTimelineSession::new("spatial.anim.ron", clip.clone()).unwrap();
        let summary = &editor.track_summaries()[0];
        assert_eq!(summary.label, format!("{component}.{path}"));
        assert_eq!(summary.editable_channels, channels);
        assert!(
            editor
                .apply(InsertSampledKey {
                    track_index: 0,
                    time_ms: 50
                })
                .unwrap()
        );
        let rebuilt = editor.to_clip().unwrap();
        assert_eq!(rebuilt.tracks()[0].component.as_str(), component);
        assert_eq!(rebuilt.tracks()[0].path.to_string(), path);
        assert_eq!(
            rebuilt.tracks()[0].keyframes()[1].value,
            clip.tracks()[0].keyframes()[0].value
        );
        assert!(editor.undo().unwrap());
        assert_eq!(editor.to_clip().unwrap(), clip);
        assert!(editor.redo().unwrap());
        assert_eq!(editor.to_clip().unwrap(), rebuilt);
    }
}

#[test]
fn rejected_changes_are_atomic_and_preserve_redo() {
    let mut editor = session();
    assert!(editor.apply(upsert(4.0)).unwrap());
    assert_eq!(editor.duration_ms(), 1500);
    assert_eq!(editor.undo_label(), Some("Insert key"));
    assert!(editor.apply(upsert(5.0)).unwrap());
    assert!(!editor.apply(upsert(5.0)).unwrap());
    assert_eq!(editor.selected_track_keys().len(), 3);
    assert!(editor.undo().unwrap());
    assert_eq!(
        editor.selected_track_keys()[2].value,
        KeyframeValue::F32(4.0)
    );
    assert!(editor.undo().unwrap());
    assert_eq!(editor.duration_ms(), 1000);
    assert!(!editor.is_dirty());
    assert_eq!(editor.playhead_ms(), editor.duration_ms());
    assert_eq!(editor.redo_label(), Some("Insert key"));
    assert!(editor.apply(upsert(f32::NAN)).is_err());
    assert!(editor.apply(SetDurationMs(100)).is_err());
    assert!(editor.apply(SetDurationMs(u64::MAX)).is_err());
    assert!(editor.redo().unwrap());
    editor
        .apply(SetPlaybackMode(PropertyPlaybackMode::Loop))
        .unwrap();
    assert!(!editor.can_redo());
    assert_eq!(editor.to_clip().unwrap().mode(), PropertyPlaybackMode::Loop);
    editor.undo().unwrap();
    assert_eq!(editor.mode(), PropertyPlaybackMode::Once);
}

#[test]
fn duration_changes_validate_endpoints_and_restore_exact_nanoseconds() {
    let mut editor = session();
    assert!(editor.apply(SetDurationMs(500)).unwrap());
    assert_eq!(
        editor.to_clip().unwrap().duration(),
        Duration::from_millis(500)
    );
    assert!(editor.apply(SetDurationMs(499)).is_err());
    assert!(editor.undo().unwrap());
    assert_eq!(editor.to_clip().unwrap(), editor.source);
    assert!(editor.redo().unwrap());
    assert_eq!(editor.duration_ms(), 500);
}

#[test]
fn scrubbing_skips_history_and_preserves_redo() {
    let mut editor = session();
    editor.apply(SelectTrack(1)).unwrap();
    editor.apply(SetPlayheadMs(3000)).unwrap();
    assert_eq!(editor.playhead_ms(), 1000);
    assert_eq!(editor.selected_track_index(), Some(1));
    assert!(!editor.is_dirty());
    assert!(editor.undo().unwrap());
    assert!(!editor.can_undo());
    editor.apply(SetPlayheadMs(300)).unwrap();
    assert_eq!(editor.selected_track_index(), Some(0));
    editor.redo().unwrap();
    assert_eq!(editor.selected_track_index(), Some(1));
    assert!(editor.apply(SelectTrack(99)).is_err());
    assert!(!editor.is_dirty());
}

#[test]
fn cycle_and_remove_update_all_channels_and_keep_discrete_payloads() {
    let mut editor = session();
    for expected in [
        Easing::QuadInOut,
        Easing::CubicIn,
        Easing::Step,
        Easing::Linear,
    ] {
        editor
            .apply(CycleKeyEasing {
                track_index: 2,
                key_index: 0,
            })
            .unwrap();
        for &id in &editor.bindings[2].tracks {
            let TrackKind::Curve(curve) = editor.kind(id).unwrap() else {
                panic!("expected a vector channel");
            };
            assert_eq!(curve.tangents()[0].interpolation, interpolation(expected));
        }
        let clip = editor.to_clip().unwrap();
        assert_eq!(clip.tracks()[2].keyframes()[0].easing, expected);
    }
    for track_index in [1, 2] {
        let remove = RemoveKey {
            track_index,
            key_index: 0,
        };
        editor.apply(remove.clone()).unwrap();
        assert!(editor.apply(remove).is_err());
        let clip = editor.to_clip().unwrap();
        assert_eq!(
            clip.tracks()[track_index].keyframes(),
            &editor.source.tracks()[track_index].keyframes()[1..]
        );
        editor.undo().unwrap();
        assert_eq!(editor.to_clip().unwrap(), editor.source);
    }
}

#[test]
fn simultaneous_markers_follow_nara_order_and_undo_duration_growth() {
    let mut editor = session();
    for name in ["z", "a"] {
        editor
            .apply(AddMarker {
                time_ms: 2000,
                name: name.into(),
            })
            .unwrap();
    }
    let duplicate = AddMarker {
        time_ms: 2000,
        name: "a".into(),
    };
    assert!(editor.apply(duplicate).is_err());
    editor.apply(RemoveMarker { index: 1 }).unwrap();
    assert_eq!(editor.to_clip().unwrap().markers()[1].name, "z");
    for _ in 0..3 {
        editor.undo().unwrap();
    }
    assert_eq!(editor.to_clip().unwrap(), editor.source);
}

#[test]
fn imported_derivatives_and_large_integers_survive_edit_history() {
    let source = r#"(
            duration_ns: 1000000000,
            tracks: [
                (component: "game.Test", path: "amount", keyframes: [
                    (time_ns: 0, value: F32(1.0), tangents: Some((
                        incoming: F32(-1.0), outgoing: F32(3.0)))),
                ]),
                (component: "game.Test", path: "counter", keyframes: [
                    (time_ns: 0, value: I64(9223372036854775807)),
                ]),
            ],
        )"#;
    let clip = PropertyAnimationClip::from_ron(source).unwrap();
    let mut editor = AnimationTimelineSession::new("test.anim.ron", clip.clone()).unwrap();
    let cycle = CycleKeyEasing {
        track_index: 0,
        key_index: 0,
    };
    assert!(matches!(
        editor.apply(cycle),
        Err(Error::FixedInterpolation)
    ));
    editor.apply(upsert(9.0)).unwrap();
    assert_eq!(editor.to_clip().unwrap(), editor.current);
    editor.undo().unwrap();
    assert_eq!(editor.to_clip().unwrap(), clip);
    editor.redo().unwrap();
    assert_eq!(editor.to_clip().unwrap().tracks()[1], clip.tracks()[1]);
}

#[test]
fn keys_within_one_millisecond_retain_distinct_selection_and_values() {
    let text = SOURCE
        .replace("time_ns: 2, value", "time_ns: 1100000, value")
        .replace(
            "time_ns: 500000000, value: F32",
            "time_ns: 1500000, value: F32",
        );
    let mut editor = AnimationTimelineSession::new(
        "sub.anim.ron",
        PropertyAnimationClip::from_ron(&text).unwrap(),
    )
    .unwrap();
    let keys = editor.selected_track_keys();
    assert_ne!(tick(keys[0].time), tick(keys[1].time));
    editor.apply(SetPlayhead(keys[1].time)).unwrap();
    editor
        .apply(SetKeyValue {
            track_index: 0,
            key_index: 1,
            value: KeyframeValue::F32(8.),
        })
        .unwrap();
    assert_eq!(editor.playhead(), Duration::from_micros(1500));
    editor
        .apply(InsertSampledKey {
            track_index: 0,
            time_ms: 1,
        })
        .unwrap();
    let after = editor.selected_track_keys();
    assert_eq!(after.len(), 3);
    assert_eq!(after[1], keys[0]);
    assert_eq!(after[2].value, KeyframeValue::F32(8.));
}

#[test]
fn indistinguishable_source_ticks_are_rejected_without_losing_a_key() {
    let text = SOURCE
        .replace("time_ns: 2, value", "time_ns: 1, value")
        .replace("time_ns: 500000000, value: F32", "time_ns: 2, value: F32");
    let clip = PropertyAnimationClip::from_ron(&text).unwrap();
    assert!(matches!(
        AnimationTimelineSession::new("test.anim.ron", clip),
        Err(Error::TickCollision)
    ));
}

#[cfg(any(unix, windows))]
#[test]
fn free_edits_at_fractional_tick_end_replay_exactly_across_save() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("end.anim.ron");
    let time = Duration::from_nanos(1_000_000_005);
    assert_eq!(tick_to_ns(tick(time)), 1_000_000_006);
    for command in [
        MoveTo {
            track_index: 0,
            key_index: 1,
            time,
        },
        InsertAt {
            track_index: 0,
            time,
        },
    ] {
        std::fs::write(&path, SOURCE.replace("1000000001", "1000000005")).unwrap();
        let mut editor = AnimationTimelineSession::open(&path).unwrap();
        let before = editor.clip().clone();
        assert!(editor.apply(command).unwrap());
        let after = editor.clip().clone();
        assert_eq!(after.duration(), time);
        assert_eq!(after.tracks()[0].keyframes().last().unwrap().time, time);
        assert_eq!(editor.to_clip().unwrap(), after);
        editor.save().unwrap();
        assert_eq!(
            AnimationTimelineSession::open(&path).unwrap().clip(),
            &after
        );
        assert!(editor.undo().unwrap());
        assert_eq!(editor.to_clip().unwrap(), before);
        assert!(editor.is_dirty());
        assert!(editor.redo().unwrap());
        assert_eq!(editor.to_clip().unwrap(), after);
        assert_eq!(editor.clip(), &after);
        assert!(!editor.is_dirty());
        assert!(!editor.can_redo());
    }
}

#[cfg(any(unix, windows))]
#[test]
fn save_reopen_revert_and_undo_across_save() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("clip.anim.ron");
    std::fs::write(&path, SOURCE).unwrap();
    let mut editor = AnimationTimelineSession::open(&path).unwrap();
    editor.apply(upsert(3.0)).unwrap();
    editor.save().unwrap();
    assert!(!editor.is_dirty());
    editor.undo().unwrap();
    assert!(editor.is_dirty());
    editor.revert().unwrap();
    assert!(!editor.can_redo());
    assert!(!editor.is_dirty());
    let reopened = AnimationTimelineSession::open(&path).unwrap();
    assert_eq!(editor.to_clip().unwrap(), reopened.to_clip().unwrap());
}

#[cfg(any(unix, windows))]
#[test]
fn relay_curve_insertion_is_one_undo_and_round_trips_with_disk_guard() {
    use nara_core::Vec3;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cell-breathe.anim.ron");
    let source = r#"(
    duration_ns: 1600000000,
    mode: PingPong,
    tracks: [
        (component: "nara.Transform", path: "scale", keyframes: [
            (time_ns: 0, value: Vec3((1.0, 1.0, 1.0)), easing: SineInOut),
            (time_ns: 1600000000, value: Vec3((1.22, 1.22, 1.0))),
        ]),
    ],
)
"#;
    std::fs::write(&path, source).unwrap();
    let mut editor = AnimationTimelineSession::open(&path).unwrap();
    let original = editor.to_clip().unwrap();
    for (ms, expected) in [(0, 1.), (800, 1.11), (1600, 1.22), (2400, 1.11)] {
        let KeyframeValue::Vec3(value) = editor.sample(0, Duration::from_millis(ms)).unwrap()
        else {
            panic!()
        };
        assert!(value.abs_diff_eq(Vec3::new(expected, expected, 1.0), 1e-5));
    }
    editor
        .apply(InsertSampledKey {
            track_index: 0,
            time_ms: 800,
        })
        .unwrap();
    editor.select_key(0, 0, false).unwrap();
    editor
        .select_key(0, tick(Duration::from_millis(800)).as_i64() as u64, true)
        .unwrap();
    let selection = editor.selection_addresses().unwrap();
    let sampled = original.tracks()[0].sample(Duration::from_millis(800));
    assert_eq!(&editor.selected_track_keys()[1].value, sampled.as_ref());
    let value = KeyframeValue::Vec3(Vec3::new(1.30, 0.90, 1.0));
    editor
        .apply(SetKeyValue {
            track_index: 0,
            key_index: 1,
            value: value.clone(),
        })
        .unwrap();
    let edited = editor.to_clip().unwrap();
    assert_eq!(editor.selection_addresses().unwrap(), selection);
    assert!(editor.key_selected(0, 1));
    assert_eq!(edited.tracks()[0].keyframes()[1].value, value);
    assert_eq!(edited.tracks()[0].keyframes()[1].easing, Easing::SineInOut);
    assert_eq!(edited.mode(), PropertyPlaybackMode::PingPong);
    assert_eq!(edited.duration(), original.duration());
    editor.undo().unwrap();
    assert_eq!(editor.to_clip().unwrap(), original);
    assert!(!editor.is_dirty());
    editor.redo().unwrap();
    editor.save().unwrap();
    assert_eq!(
        AnimationTimelineSession::open(&path)
            .unwrap()
            .to_clip()
            .unwrap(),
        edited
    );
    std::fs::write(&path, source).unwrap();
    assert!(matches!(editor.save(), Err(Error::ExternalModification(_))));
}

#[test]
fn channel_edits_and_moves_preserve_exact_source_times_and_other_channels() {
    let mut editor = session();
    editor
        .apply(SetKeyChannel {
            track_index: 2,
            key_index: 0,
            channel: 1,
            value: 9.,
        })
        .unwrap();
    let edited = editor.to_clip().unwrap();
    assert_eq!(
        edited.tracks()[2].keyframes()[0].value,
        KeyframeValue::Vec3(nara_core::Vec3::new(1., 9., 3.))
    );
    assert_eq!(edited.tracks()[0], editor.source.tracks()[0]);
    assert_eq!(edited.markers(), editor.source.markers());
    editor
        .apply(MoveKey {
            track_index: 2,
            key_index: 0,
            time_ms: 700,
        })
        .unwrap();
    let moved = editor.to_clip().unwrap();
    assert_eq!(
        moved.tracks()[2].keyframes()[1].value,
        edited.tracks()[2].keyframes()[0].value
    );
    assert_eq!(
        moved.tracks()[2].keyframes()[1].time,
        Duration::from_millis(700)
    );
    editor.undo().unwrap();
    assert_eq!(editor.to_clip().unwrap(), edited);
    editor.redo().unwrap();
    assert_eq!(editor.to_clip().unwrap(), moved);
}

#[test]
fn four_channels_survive_hermite_moves_insert_delete_and_reopen() {
    use nara_core::{Color, Vec4};
    let template = session().source.tracks()[2].clone();
    for value in [
        KeyframeValue::Vec4(Vec4::new(1., 2., 3., 4.)),
        KeyframeValue::Color(Color::rgba(0.1, 0.2, 0.3, 0.4)),
    ] {
        let keys = [111_111_111, 800_000_007].map(|ns| {
            PropertyKeyframe::new(Duration::from_nanos(ns), value.clone(), Easing::Linear)
                .with_tangents(value.clone(), value.clone())
        });
        let track = replace_keys(&template, keys.to_vec()).unwrap();
        let clip = PropertyAnimationClip::new(
            Duration::from_secs(1),
            PropertyPlaybackMode::Loop,
            vec![track],
            vec![],
        )
        .unwrap();
        let mut editor = AnimationTimelineSession::new("vector.anim.ron", clip.clone()).unwrap();
        editor
            .apply(InsertSampledKey {
                track_index: 0,
                time_ms: 400,
            })
            .unwrap();
        editor
            .apply(SetKeyChannel {
                track_index: 0,
                key_index: 1,
                channel: 3,
                value: 0.75,
            })
            .unwrap();
        let edited = editor.to_clip().unwrap();
        assert_eq!(edited, editor.current);
        assert_eq!(&edited.tracks()[0].keyframes()[0], &keys[0]);
        assert_eq!(&edited.tracks()[0].keyframes()[2], &keys[1]);
        assert_eq!(component(&edited.tracks()[0].keyframes()[1].value, 3), 0.75);
        editor
            .apply(RemoveKey {
                track_index: 0,
                key_index: 1,
            })
            .unwrap();
        assert_eq!(editor.to_clip().unwrap(), clip);
        editor
            .apply(MoveKey {
                track_index: 0,
                key_index: 0,
                time_ms: 900,
            })
            .unwrap();
        let moved = editor.to_clip().unwrap();
        assert_eq!(moved, editor.current);
        assert_eq!(
            PropertyAnimationClip::from_ron(&moved.to_ron().unwrap()).unwrap(),
            moved
        );
        editor.undo().unwrap();
        assert_eq!(editor.to_clip().unwrap(), clip);
    }
}

#[test]
fn adjacent_nudges_keep_handles_and_reject_occupied_destinations() {
    let mut editor = session();
    for ms in [501, 502] {
        editor
            .apply(InsertSampledKey {
                track_index: 0,
                time_ms: ms,
            })
            .unwrap();
    }
    let original = editor.clip().clone();
    for ms in [500, 501] {
        editor
            .select_key(0, tick(Duration::from_millis(ms)).as_i64() as u64, true)
            .unwrap();
    }
    let nudge = |forward| {
        EditSelection(KeySelectionEdit::Nudge {
            grid: FrameGrid::Free,
            forward,
        })
    };
    assert!(matches!(
        editor.apply(nudge(true)),
        Err(Error::TickCollision)
    ));
    assert_eq!(editor.clip(), &original);
    editor.apply(nudge(false)).unwrap();
    let moved = editor.to_clip().unwrap();
    assert_eq!(&moved, editor.clip());
    for i in [1, 2] {
        assert!(editor.key_selected(0, i));
        assert_eq!(
            moved.tracks()[0].keyframes()[i].time + Duration::from_millis(1),
            original.tracks()[0].keyframes()[i].time
        );
    }
    editor.apply(nudge(true)).unwrap();
    assert_eq!(editor.to_clip().unwrap(), original);
    assert!(editor.undo().unwrap());
    assert_eq!(editor.clip(), &moved);
}

#[test]
fn rejected_channel_edit_keeps_provisional_insert_and_duration_in_one_step() {
    let mut editor = session();
    let before = editor.clip().clone();
    let time = Duration::from_nanos(1_500_000_005);
    editor
        .apply(InsertAt {
            track_index: 2,
            time,
        })
        .unwrap();
    let channel = |value| SetKeyChannel {
        track_index: 2,
        key_index: 2,
        channel: 1,
        value,
    };
    assert!(editor.apply(channel(f32::NAN)).is_err());
    editor.apply(channel(8.)).unwrap();
    let after = editor.to_clip().unwrap();
    assert_eq!(&after, editor.clip());
    assert_eq!(after.duration(), time);
    assert_eq!(editor.undo_label(), Some("Insert key"));
    assert!(editor.undo().unwrap());
    assert_eq!(editor.clip(), &before);
    assert!(!editor.can_undo());
    assert!(editor.redo().unwrap());
    assert_eq!(editor.clip(), &after);
}

#[test]
fn failed_coalesced_commit_restores_insert_and_ordered_key_selection() {
    let mut editor = session();
    let at = Duration::from_millis(250);
    editor
        .apply(InsertAt {
            track_index: 0,
            time: at,
        })
        .unwrap();
    editor
        .select_key(0, tick(at).as_i64() as u64, false)
        .unwrap();
    let before = editor.to_clip().unwrap();
    // Fail settings diff after the internal undo, before applying the replacement.
    let settings = editor.settings;
    editor.settings = editor.markers;
    let change = SetKeyValue {
        track_index: 0,
        key_index: 1,
        value: KeyframeValue::F32(8.),
    };
    assert!(matches!(editor.apply(change), Err(Error::InvalidBinding)));
    editor.settings = settings;
    assert_eq!(editor.to_clip().unwrap(), before);
    assert_eq!(editor.selected_key_count(), 1);
    assert!(editor.key_selected(0, 1));
    assert!(!editor.can_redo());
}

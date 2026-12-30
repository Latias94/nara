use super::*;
use nara_animation::timeline::{CameraCutMarker, TimelineCameraCutEvent, TimelineTarget};
use nara_app::{FixedMessage, FixedTime, SimClock};
#[cfg(all(feature = "2d", not(feature = "3d")))]
use nara_scene::spatial::Transform;

const PIPELINES: &[bool] = &[
    #[cfg(any(feature = "3d", not(feature = "2d")))]
    false,
    #[cfg(any(feature = "2d", not(feature = "3d")))]
    true,
];

const STEP: Duration = FixedTime::DEFAULT_TIMESTEP;

fn fixture(flat: bool) -> (App, Entity, [Entity; 3]) {
    let mut app = app();
    app.add_rollback_message::<FixedMessage<TimelineCameraCutEvent>>()
        .unwrap();
    let world = app.world_mut().unwrap();
    let mut camera = if flat {
        Camera::flat_2d()
    } else {
        Camera::pbr_3d()
    };
    camera.viewport = nara_core::ViewportRect::new(0, 0, 128, 128);
    let eye = world.spawn((camera, CameraBrain::default())).id();
    let shots = [0, 1, 2].map(|i| {
        let mut shot = if flat {
            VirtualCamera::default()
        } else {
            VirtualCamera::pbr_3d()
        };
        shot.priority = -i;
        world
            .spawn((shot, Transform::from_xyz(i as f32 * 10., 0., 0.)))
            .id()
    });
    (app, eye, shots)
}

fn cut(app: &mut App, target: Entity, seconds: f32) {
    app.world_mut()
        .unwrap()
        .write_message(FixedMessage(TimelineCameraCutEvent {
            entity: target,
            camera: Some(target),
            timeline: nara_asset::allocate_anonymous_handle().unwrap(),
            marker: CameraCutMarker {
                time_secs: 0.,
                camera: TimelineTarget::SelfEntity,
                blend_secs: seconds,
            },
            clock: SimClock::Fixed,
        }))
        .unwrap();
    app.step_fixed_simulation(STEP).unwrap();
}

fn brain(app: &App, eye: Entity) -> &CameraBrain {
    app.world().get::<CameraBrain>(eye).unwrap()
}

#[cfg(any(feature = "3d", not(feature = "2d")))]
fn revision(app: &App, eye: Entity) -> Option<u64> {
    app.world()
        .get::<Camera>(eye)
        .unwrap()
        .pbr()
        .unwrap()
        .history_cut
        .map(|cut| cut.revision())
}

#[cfg(any(feature = "3d", not(feature = "2d")))]
#[test]
fn speculative_cut_can_disappear_or_change_without_duplicate_history() {
    let (mut app, eye, [a, b, c]) = fixture(false);
    app.update_with_delta(Duration::ZERO).unwrap();
    let before = app.capture_fixed_timeline().unwrap();
    let original = revision(&app, eye);
    assert_eq!(brain(&app, eye).active(), Some(a));
    cut(&mut app, b, 0.);
    assert_eq!(brain(&app, eye).active(), Some(b));
    assert_eq!(revision(&app, eye), original);
    app.restore_fixed_timeline(&before).unwrap();
    app.step_fixed_simulation(STEP).unwrap();
    app.update_display_boundary(true).unwrap();
    assert_eq!(brain(&app, eye).active(), Some(a));
    assert_eq!(revision(&app, eye), original);

    let mut last = original;
    for (target, changed) in [(b, true), (b, false), (c, true), (c, false)] {
        app.restore_fixed_timeline(&before).unwrap();
        cut(&mut app, target, 0.);
        assert_eq!(revision(&app, eye), last);
        app.update_display_boundary(true).unwrap();
        assert_eq!(brain(&app, eye).active(), Some(target));
        assert_eq!(revision(&app, eye) != last, changed);
        last = revision(&app, eye);
        assert!(last.is_some());
        app.update_with_delta(STEP).unwrap();
        assert_eq!(revision(&app, eye), last);
    }
}

#[cfg(any(feature = "3d", not(feature = "2d")))]
#[test]
fn rollback_resumes_the_displayed_blend_and_prefab_clone_starts_empty() {
    let (mut app, eye, [_, b, c]) = fixture(false);
    app.update_with_delta(Duration::ZERO).unwrap();
    let history = revision(&app, eye);
    cut(&mut app, b, 1.);
    assert_eq!(brain(&app, eye).blend_progress(), 0.);
    app.update_with_delta(Duration::from_millis(100)).unwrap();
    let snapshot = app.capture_fixed_timeline().unwrap();
    let saved = brain(&app, eye).checkpoint();
    let mut prefab = brain(&app, eye).clone();
    assert_eq!(prefab.active(), None);
    assert!(prefab.transition().is_none());
    prefab.restore_checkpoint(&saved);
    assert_eq!(prefab.checkpoint(), saved);
    let progress = prefab.blend_progress();
    assert!(progress > 0. && progress < 1.);
    let mut expected_progress = progress;
    for _ in 0..3 {
        cut(&mut app, c, 0.);
        app.restore_fixed_timeline(&snapshot).unwrap();
        assert_eq!(brain(&app, eye).checkpoint(), saved);
        app.step_fixed_simulation(STEP).unwrap();
        assert_eq!(brain(&app, eye).blend_progress(), progress);
        app.update_with_delta(Duration::from_millis(50)).unwrap();
        let live = brain(&app, eye);
        assert_eq!(live.active(), Some(b));
        expected_progress += 0.05;
        assert!(
            (live.blend_progress() - expected_progress).abs() < 1e-5,
            "expected monotonic blend progress {expected_progress}, got {}",
            live.blend_progress()
        );
        assert_eq!(revision(&app, eye), history);
    }
}

#[test]
fn mid_blend_rollback_resumes_monotonically_including_after_completion() {
    for &flat in PIPELINES {
        let (mut app, eye, [_, b, _]) = fixture(flat);
        app.update_with_delta(Duration::ZERO).unwrap();
        cut(&mut app, b, 1.);
        app.update_display_boundary(true).unwrap();
        app.update_display_frame(Duration::from_millis(100), false)
            .unwrap();
        let mid_snapshot = app.capture_fixed_timeline().unwrap();
        assert!((brain(&app, eye).blend_progress() - 0.10).abs() < 1e-5);

        app.update_display_frame(Duration::from_millis(150), false)
            .unwrap();
        assert!((brain(&app, eye).blend_progress() - 0.25).abs() < 1e-5);

        // Rolling back to the 100ms checkpoint while displaying 250ms must resume at 250ms+.
        app.restore_fixed_timeline(&mid_snapshot).unwrap();
        assert!((brain(&app, eye).blend_progress() - 0.10).abs() < 1e-5);
        app.update_display_boundary(true).unwrap();
        assert!((brain(&app, eye).blend_progress() - 0.25).abs() < 1e-5);
        app.update_display_frame(Duration::from_millis(50), false)
            .unwrap();
        assert!((brain(&app, eye).blend_progress() - 0.30).abs() < 1e-5);

        // Once completed, rolling back into the mid-blend snapshot must not un-finish the blend.
        for _ in 0..8 {
            app.update_display_frame(Duration::from_millis(100), false)
                .unwrap();
        }
        assert!(brain(&app, eye).transition().is_none());
        app.restore_fixed_timeline(&mid_snapshot).unwrap();
        assert!(brain(&app, eye).transition().is_some());
        app.update_display_boundary(true).unwrap();
        assert_eq!(brain(&app, eye).active(), Some(b));
        assert!(
            brain(&app, eye).transition().is_none(),
            "flat={flat}: completed blend must not un-finish after mid-blend rollback"
        );
    }
}

#[test]
fn manual_retarget_does_not_inherit_prior_fixed_blend_progress() {
    for &flat in PIPELINES {
        let (mut app, eye, [_, b, _]) = fixture(flat);
        app.update_with_delta(Duration::ZERO).unwrap();
        cut(&mut app, b, 1.);
        app.update_display_boundary(true).unwrap();
        for _ in 0..8 {
            app.update_display_frame(Duration::from_millis(100), false)
                .unwrap();
        }
        assert!((brain(&app, eye).blend_progress() - 0.80).abs() < 1e-5);

        let fallback = brain(&app, eye).current_shot().unwrap();
        app.world_mut()
            .unwrap()
            .get_mut::<CameraBrain>(eye)
            .unwrap()
            .blend_state_mut()
            .retarget(Some(b), fallback, 0.5, nara_scene::Easing::Linear, true);
        app.update_display_boundary(true).unwrap();
        assert_eq!(
            brain(&app, eye).blend_progress(),
            0.0,
            "flat={flat}: manual retarget must start fresh instead of inheriting 0.8s fixed blend receipt"
        );
    }
}

#[cfg(any(feature = "2d", not(feature = "3d")))]
#[test]
fn flat_cuts_remain_queued_until_viewport_extraction() {
    let (mut app, eye, [a, b, c]) = fixture(true);
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(brain(&app, eye).active(), Some(a));
    cut(&mut app, b, 0.5);
    let queued = app.capture_fixed_timeline().unwrap();
    assert_eq!(brain(&app, eye).active(), Some(a));
    cut(&mut app, c, 0.);
    app.update_display_boundary(true).unwrap();
    assert_eq!(brain(&app, eye).active(), Some(c));
    app.restore_fixed_timeline(&queued).unwrap();
    app.update_display_boundary(true).unwrap();
    assert_eq!(brain(&app, eye).active(), Some(b));
    assert_eq!(brain(&app, eye).blend_progress(), 0.);
    app.update_with_delta(STEP).unwrap();
    assert!(brain(&app, eye).blend_progress() > 0.);
}

#[cfg(any(feature = "3d", not(feature = "2d")))]
#[test]
fn history_tokens_do_not_enter_the_fixed_digest() {
    let (mut app, eye, _) = fixture(false);
    app.update_with_delta(Duration::ZERO).unwrap();
    let digest = |app: &App| {
        let mut out = nara_app::FixedBytes::new(&|_| None);
        app.encode_fixed_checkpoints(&[], &mut out);
        out.try_finish().unwrap()
    };
    let before = (digest(&app), brain(&app, eye).checkpoint());
    let history = revision(&app, eye);
    app.world_mut()
        .unwrap()
        .get_mut::<Camera>(eye)
        .unwrap()
        .reset_history();
    assert_ne!(revision(&app, eye), history);
    assert_eq!(before, (digest(&app), brain(&app, eye).checkpoint()));
}

fn install_strict_cut(app: &mut App, b: Entity, blend_secs: f32) {
    use nara_animation::timeline::{
        StrictTimelinePlugin, TimelineAsset, TimelinePlayer, TimelineTrack,
    };
    let handle = nara_asset::allocate_anonymous_handle().unwrap();
    let asset = TimelineAsset::new(
        1.,
        vec![TimelineTrack::CameraCut {
            markers: vec![CameraCutMarker {
                time_secs: 0.,
                camera: TimelineTarget::SelfEntity,
                blend_secs,
            }],
        }],
    )
    .unwrap();
    app.add_plugin(StrictTimelinePlugin::new([(handle, asset)]))
        .unwrap();
    app.world_mut().unwrap().entity_mut(b).insert((
        TimelinePlayer::new_fixed(handle, 1),
        nara_scene::EntityIdentity("87ff874b-ee5c-4757-929b-fd069e1c62bf".parse().unwrap()),
    ));
}

#[test]
fn same_transition_from_a_new_strict_occurrence_starts_fresh() {
    for &flat in PIPELINES {
        let (mut app, eye, [_, b, _]) = fixture(flat);
        install_strict_cut(&mut app, b, 1.);
        app.update_with_delta(Duration::ZERO).unwrap();
        let before = app.capture_fixed_timeline().unwrap();
        for incarnation in [1, 2] {
            app.restore_fixed_timeline(&before).unwrap();
            app.world_mut()
                .unwrap()
                .get_mut::<nara_animation::timeline::TimelinePlayer>(b)
                .unwrap()
                .incarnation = incarnation;
            app.step_fixed_simulation(STEP).unwrap();
            app.update_display_boundary(true).unwrap();
            assert_eq!(brain(&app, eye).active(), Some(b));
            assert_eq!(brain(&app, eye).blend_progress(), 0.);
            app.update_with_delta(STEP).unwrap();
            assert!(brain(&app, eye).blend_progress() > 0.);
        }
    }
}

#[cfg(any(feature = "3d", not(feature = "2d")))]
#[test]
fn strict_cut_survives_a_batch_but_not_an_abandoned_branch() {
    let (mut app, eye, [a, b, _]) = fixture(false);
    install_strict_cut(&mut app, b, 0.);
    app.update_with_delta(Duration::ZERO).unwrap();
    let before = app.capture_fixed_timeline().unwrap();
    let history = revision(&app, eye);
    app.step_fixed_simulation(STEP).unwrap();
    assert_eq!(brain(&app, eye).active(), Some(b));
    let position = |app: &App| {
        app.world()
            .resource::<CameraPresentationPoses>()
            .get(eye)
            .unwrap()
            .translation
            .x
    };
    assert_eq!(position(&app), 10.);
    app.restore_fixed_timeline(&before).unwrap();
    assert_eq!(position(&app), 0.);
    app.update_display_boundary(true).unwrap();
    assert_eq!(brain(&app, eye).active(), Some(a));
    assert_eq!(revision(&app, eye), history);
    app.step_fixed_simulation_batch(STEP, std::num::NonZeroU32::new(3).unwrap())
        .unwrap();
    assert_eq!(revision(&app, eye), history);
    app.update_display_boundary(true).unwrap();
    assert_eq!(brain(&app, eye).active(), Some(b));
    assert_ne!(revision(&app, eye), history);
}

#[test]
fn replay_across_a_displayed_blend_start_resumes_only_the_same_cut() {
    for &flat in PIPELINES {
        let (mut app, eye, [_, b, c]) = fixture(flat);
        app.update_with_delta(Duration::ZERO).unwrap();
        let before = app.capture_fixed_timeline().unwrap();
        cut(&mut app, b, 1.);
        app.update_display_boundary(true).unwrap();
        app.update_with_delta(STEP).unwrap();
        let progress = brain(&app, eye).blend_progress();
        assert!(progress > 0. && progress < 1.);
        for (target, expected) in [(b, progress), (c, 0.)] {
            app.restore_fixed_timeline(&before).unwrap();
            cut(&mut app, target, 1.);
            app.step_fixed_simulation(STEP).unwrap();
            app.update_display_boundary(true).unwrap();
            let live = brain(&app, eye);
            assert_eq!(live.active(), Some(target));
            assert_eq!(live.blend_progress(), expected);
        }
    }
}

#[test]
fn repeated_replay_across_blend_start_advances_once_per_display_frame() {
    for &flat in PIPELINES {
        let (mut app, eye, [_, b, _]) = fixture(flat);
        app.update_with_delta(Duration::ZERO).unwrap();
        let before = app.capture_fixed_timeline().unwrap();
        cut(&mut app, b, 1.);
        app.update_display_boundary(true).unwrap();
        for frame in 1..=5 {
            app.restore_fixed_timeline(&before).unwrap();
            cut(&mut app, b, 1.);
            app.update_with_delta(Duration::from_millis(40)).unwrap();
            let progress = brain(&app, eye).blend_progress();
            assert!(
                (progress - frame as f32 * 0.04).abs() < 1e-6,
                "flat={flat} frame={frame} progress={progress}"
            );
            app.update_display_boundary(true).unwrap();
            assert_eq!(brain(&app, eye).blend_progress(), progress);
        }
    }
}

#[test]
fn same_tick_same_destination_from_a_different_source_starts_fresh() {
    for &flat in PIPELINES {
        let (mut app, eye, [a, b, c]) = fixture(flat);
        app.update_with_delta(Duration::ZERO).unwrap();
        let from_a = app.capture_fixed_timeline().unwrap();
        app.world_mut()
            .unwrap()
            .get_mut::<CameraBrain>(eye)
            .unwrap()
            .default_blend_duration = 0.;
        app.world_mut()
            .unwrap()
            .get_mut::<VirtualCamera>(c)
            .unwrap()
            .priority = 10;
        app.update_with_delta(Duration::ZERO).unwrap();
        let from_c = app.capture_fixed_timeline().unwrap();
        for (source, snapshot) in [(a, from_a), (c, from_c)] {
            app.restore_fixed_timeline(&snapshot).unwrap();
            assert_eq!(brain(&app, eye).active(), Some(source));
            cut(&mut app, b, 1.);
            app.update_display_boundary(true).unwrap();
            assert_eq!(brain(&app, eye).blend_progress(), 0.);
            app.update_with_delta(STEP).unwrap();
            assert!(brain(&app, eye).blend_progress() > 0.);
        }
    }
}

#[cfg(any(feature = "3d", not(feature = "2d")))]
#[test]
fn restore_does_not_publish_a_retired_camera_to_its_replacement() {
    use nara_scene::spatial::{AudioListener3d, AudioListenerPoses3d};
    let (mut app, eye, [_, b, _]) = fixture(false);
    let listener = app
        .world_mut()
        .unwrap()
        .spawn((
            ChildOf(eye),
            Transform::from_xyz(1., 0., 0.),
            AudioListener3d,
        ))
        .id();
    app.update_with_delta(Duration::ZERO).unwrap();
    cut(&mut app, b, 0.);
    let position = |app: &App| {
        let w = app.world();
        w.resource::<AudioListenerPoses3d>()
            .resolve(listener, w.get::<GlobalTransform>(listener).unwrap())
            .translation()
            .x
    };
    assert_eq!(position(&app), 11.);
    let snapshot = app.capture_fixed_timeline().unwrap();
    app.world_mut()
        .unwrap()
        .entity_mut(eye)
        .remove::<Camera>()
        .insert(Camera::pbr_3d());
    app.restore_fixed_timeline(&snapshot).unwrap();
    assert_eq!(brain(&app, eye).active(), None);
    assert_eq!(position(&app), 1.);
    assert!(
        app.world()
            .resource::<CameraPresentationPoses>()
            .get(listener)
            .is_none()
    );
}

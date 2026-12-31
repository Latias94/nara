use std::{borrow::Cow, ops::ControlFlow, time::Duration};

use nara_app::App;
use nara_asset::AssetPlugin;
use nara_core::{Quat, Vec3, Vec4};
use nara_ecs::{Component, World};
use nara_reflect::{
    ComponentCodecError, ComponentRegistryPlugin, ComponentTypeId, ComponentValueError, Schema,
};

use super::{
    AnimationPlugin, KeyframeValue, MarkerBudget, MarkerTracks, PropertyAnimationClip,
    PropertyAnimationError, PropertyMarker, PropertyPlaybackMode, PropertySample,
    commit_properties, read_rest_property, read_transform3d_rest, scan_markers, stage_properties,
    visit_markers,
};
use nara_scene::{
    RegisterSceneComponent, ScenePlugin,
    spatial::{MorphWeights3d, Transform},
};

#[test]
fn indexed_morph_staging_produces_one_commit_per_target_and_rejects_nonfinite_samples() {
    let mut world = World::new();
    let a = world
        .spawn(MorphWeights3d {
            weights: vec![0.0; 256],
        })
        .id();
    let b = world
        .spawn(MorphWeights3d {
            weights: vec![0.0; 256],
        })
        .id();
    let missing = world.spawn_empty().id();
    let component = ComponentTypeId::new(MorphWeights3d::COMPONENT_ID);
    let paths: Vec<_> = (0..256)
        .map(|i| format!("weights[{i}]").parse().unwrap())
        .collect();
    let samples = || {
        paths.iter().flat_map(|path| {
            [a, b].map(|target| PropertySample {
                target,
                component: &component,
                path,
                value: Cow::Owned(KeyframeValue::F32(0.5)),
            })
        })
    };
    let resolve = |_: &World, target| Ok(Some(target));
    let writes = stage_properties(&world, samples(), resolve, |_| false)
        .unwrap()
        .unwrap();
    assert_eq!(writes.len(), 2);
    assert_eq!(world.get::<MorphWeights3d>(a).unwrap().weights, [0.0; 256]);
    assert!(commit_properties(&mut world, writes, false, |_| true).unwrap());
    for entity in [a, b] {
        assert_eq!(
            world.get::<MorphWeights3d>(entity).unwrap().weights,
            [0.5; 256]
        );
    }
    let invalid = |target, value| PropertySample {
        target,
        component: &component,
        path: &paths[0],
        value: Cow::Owned(KeyframeValue::F32(value)),
    };
    assert!(matches!(
        stage_properties(
            &world,
            samples().chain([invalid(b, f32::INFINITY)]),
            resolve,
            |_| false,
        ),
        Err(PropertyAnimationError::Schema(ComponentCodecError::Value(
            ComponentValueError::NonFiniteFloat
        )))
    ));
    assert!(matches!(
        stage_properties(
            &world,
            samples().chain([invalid(missing, 0.0)]),
            resolve,
            |_| false
        ),
        Err(PropertyAnimationError::MissingComponent(
            MorphWeights3d::COMPONENT_ID
        ))
    ));
}

#[derive(Component, Schema)]
#[schema(crate = "nara_reflect", id = "test.RestFields", version = 1)]
struct RestFields {
    channels: Vec4,
    count: u16,
}

#[test]
fn rest_reads_use_authored_kinds_for_native_and_registered_properties() {
    let mut app = App::new();
    app.add_plugins((
        AssetPlugin,
        AnimationPlugin,
        ComponentRegistryPlugin,
        ScenePlugin,
    ))
    .unwrap();
    app.register_scene_component::<RestFields>().unwrap();
    let rotation = Quat::from_rotation_z(1.0);
    let transform = Transform {
        translation: Vec3::new(3.0, 4.0, 5.0),
        rotation,
        ..Transform::IDENTITY
    };
    let channels = Vec4::from(rotation);
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((
            transform,
            MorphWeights3d {
                weights: vec![0.25, 0.75],
            },
            RestFields { channels, count: 7 },
        ))
        .id();
    let read = |component, path: &str, authored| {
        read_rest_property(
            app.world(),
            entity,
            &ComponentTypeId::new(component),
            &path.parse().unwrap(),
            &authored,
        )
        .unwrap()
    };
    assert_eq!(
        read(
            Transform::COMPONENT_ID,
            "rotation",
            KeyframeValue::Vec4(Vec4::ZERO)
        ),
        KeyframeValue::Vec4(channels)
    );
    assert_eq!(
        read_transform3d_rest(
            &transform,
            &"translation.y".parse().unwrap(),
            &KeyframeValue::F32(0.0)
        )
        .unwrap(),
        KeyframeValue::F32(4.0)
    );
    assert_eq!(
        read_transform3d_rest(
            &Transform {
                rotation: Quat::from_array([0.0; 4]),
                ..transform
            },
            &"rotation".parse().unwrap(),
            &KeyframeValue::Quat(Quat::IDENTITY),
        )
        .unwrap(),
        KeyframeValue::Quat(Quat::IDENTITY)
    );
    assert_eq!(
        read(
            MorphWeights3d::COMPONENT_ID,
            "weights[1]",
            KeyframeValue::F32(0.0)
        ),
        KeyframeValue::F32(0.75)
    );
    assert_eq!(
        read(
            RestFields::COMPONENT_ID,
            "channels",
            KeyframeValue::Vec4(Vec4::ZERO)
        ),
        KeyframeValue::Vec4(channels)
    );
    assert_eq!(
        read(
            RestFields::COMPONENT_ID,
            "channels",
            KeyframeValue::Quat(Quat::IDENTITY)
        ),
        KeyframeValue::Quat(rotation)
    );
    assert_eq!(
        read(RestFields::COMPONENT_ID, "count", KeyframeValue::I64(0)),
        KeyframeValue::I64(7)
    );
}

#[test]
fn marker_scan_budgets_count_rejections_and_emissions_separately_across_calls() {
    let clip = PropertyAnimationClip::new(
        Duration::from_nanos(4),
        PropertyPlaybackMode::Loop,
        vec![],
        [(0, "start"), (1, "middle"), (4, "end")]
            .into_iter()
            .map(|(nanos, name)| PropertyMarker {
                time: Duration::from_nanos(nanos),
                name: name.to_owned(),
            })
            .collect(),
    )
    .unwrap();
    let mut budget = MarkerBudget::new(2, 5);
    let mut offsets = Vec::new();
    scan_markers(
        MarkerTracks {
            clip: &clip,
            overlay: &[],
        },
        clip.mode(),
        true,
        Duration::ZERO,
        Duration::from_nanos(1),
        &mut budget,
        |offset, _| {
            offsets.push(offset);
            ControlFlow::Continue(false)
        },
    );
    scan_markers(
        MarkerTracks {
            clip: &clip,
            overlay: &[],
        },
        clip.mode(),
        false,
        Duration::from_nanos(1),
        Duration::MAX,
        &mut budget,
        |offset, _| {
            offsets.push(offset);
            ControlFlow::Continue(true)
        },
    );
    assert_eq!(offsets, [0, 1, 4, 4]);

    let mut budget = MarkerBudget::new(usize::MAX, 3);
    offsets.clear();
    scan_markers(
        MarkerTracks {
            clip: &clip,
            overlay: &[],
        },
        clip.mode(),
        true,
        Duration::ZERO,
        Duration::MAX,
        &mut budget,
        |offset, _| {
            offsets.push(offset);
            ControlFlow::Continue(false)
        },
    );
    scan_markers(
        MarkerTracks {
            clip: &clip,
            overlay: &[],
        },
        clip.mode(),
        false,
        Duration::from_nanos(4),
        Duration::MAX,
        &mut budget,
        |_, _| {
            panic!("the shared scan budget is exhausted");
        },
    );
    assert_eq!(offsets, [0, 1, 4]);

    let mut ordinary = Vec::new();
    visit_markers(
        &clip,
        PropertyPlaybackMode::PingPong,
        true,
        Duration::ZERO,
        Duration::from_nanos(8),
        |offset, marker| {
            ordinary.push((offset, marker.name.clone()));
        },
    );
    assert_eq!(
        ordinary,
        [
            (0, "start".into()),
            (1, "middle".into()),
            (4, "end".into()),
            (7, "middle".into()),
            (8, "start".into())
        ]
    );
    let mut count = 0;
    visit_markers(
        &clip,
        clip.mode(),
        true,
        Duration::ZERO,
        Duration::MAX,
        |_, _| count += 1,
    );
    assert_eq!(count, 1024);
}

#[test]
fn scan_markers_after_seek_is_monotonic_across_before_at_and_after_markers() {
    let make_clip = |duration_ns: u64, mode, items: &[(u64, &str)]| {
        PropertyAnimationClip::new(
            Duration::from_nanos(duration_ns),
            mode,
            vec![],
            items
                .iter()
                .map(|&(nanos, name)| PropertyMarker {
                    time: Duration::from_nanos(nanos),
                    name: name.to_owned(),
                })
                .collect(),
        )
        .unwrap()
    };
    let collect = |clip: &PropertyAnimationClip, mode, first, before, after| {
        let mut hit = Vec::new();
        visit_markers(
            clip,
            mode,
            first,
            Duration::from_nanos(before),
            Duration::from_nanos(after),
            |offset, marker| hit.push((offset, marker.name.clone())),
        );
        hit
    };

    // Minimal 2-marker case where a non-monotonic predicate `[false, false]`
    // caused `partition_point` to return 0 and emit the `t == 0` marker on seek(t > 0).
    let minimal = make_clip(
        10,
        PropertyPlaybackMode::Once,
        &[(0, "start"), (8, "after")],
    );
    assert_eq!(
        collect(&minimal, PropertyPlaybackMode::Once, true, 5, 9),
        [(8, "after".into())]
    );
    assert!(collect(&minimal, PropertyPlaybackMode::Once, true, 5, 5).is_empty());

    // Dense markers before, at, and after `t` including multiple `t == 0` entries.
    let dense = make_clip(
        10,
        PropertyPlaybackMode::Loop,
        &[
            (0, "zero_a"),
            (0, "zero_b"),
            (2, "before"),
            (5, "at"),
            (7, "after"),
            (10, "end"),
        ],
    );
    // Seeking to `t = 5` with `first = true` must skip markers at 0, 2, and 5,
    // emitting only markers strictly after `t = 5`.
    assert_eq!(
        collect(&dense, PropertyPlaybackMode::Once, true, 5, 8),
        [(7, "after".into())]
    );
    assert_eq!(
        collect(&dense, PropertyPlaybackMode::Loop, true, 5, 11),
        [
            (7, "after".into()),
            (10, "end".into()),
            (10, "zero_a".into()),
            (10, "zero_b".into()),
        ]
    );
    // Seeking into the backward leg of a PingPong clip (cycle = 20, reverse at 10..20):
    // interior markers map to backward offsets 18 (time=2), 15 (time=5), 13 (time=7).
    assert_eq!(
        collect(&dense, PropertyPlaybackMode::PingPong, true, 13, 16),
        [(15, "at".into())]
    );

    // `t == 0` on first tick emits `t == 0` markers once; non-first tick at `t == 0`
    // does not re-emit them; looping across `end` emits the next cycle's `t == 0` once.
    assert_eq!(
        collect(&dense, PropertyPlaybackMode::Loop, true, 0, 0),
        [(0, "zero_a".into()), (0, "zero_b".into())]
    );
    assert!(collect(&dense, PropertyPlaybackMode::Loop, false, 0, 0).is_empty());
    assert_eq!(
        collect(&dense, PropertyPlaybackMode::Loop, false, 0, 3),
        [(2, "before".into())]
    );
    assert_eq!(
        collect(&dense, PropertyPlaybackMode::Loop, false, 10, 13),
        [(12, "before".into())]
    );

    // End-to-end `AnimationPlayer::seek(t > 0)` emits only markers strictly after `t`.
    let mut app = App::new();
    app.add_plugins((AssetPlugin, AnimationPlugin)).unwrap();
    let clip = make_clip(
        40_000_000,
        PropertyPlaybackMode::Loop,
        &[
            (0, "start"),
            (10_000_000, "before"),
            (20_000_000, "at"),
            (25_000_000, "after"),
            (40_000_000, "end"),
        ],
    );
    let handle = nara_asset::add_asset(app.world_mut().unwrap(), clip).unwrap();
    let mut player = super::AnimationPlayer::new(handle);
    player.seek(Duration::from_millis(20));
    app.world_mut().unwrap().spawn(player);
    let mut cursor = app
        .world()
        .resource::<nara_ecs::bevy_ecs::message::Messages<super::PropertyAnimationEvent>>()
        .get_cursor_current();
    let drain_names = |app: &App,
                       cursor: &mut nara_ecs::bevy_ecs::message::MessageCursor<
        super::PropertyAnimationEvent,
    >| {
        cursor
            .read(
                app.world()
                    .resource::<nara_ecs::bevy_ecs::message::Messages<super::PropertyAnimationEvent>>(
                    ),
            )
            .filter_map(|event| match event {
                super::PropertyAnimationEvent::Marker { name, .. } => Some(name.clone()),
                super::PropertyAnimationEvent::Completed { .. } => None,
            })
            .collect::<Vec<_>>()
    };

    app.step_fixed(Duration::from_millis(10)).unwrap();
    assert_eq!(drain_names(&app, &mut cursor), ["after"]);
    // Next step crosses the loop boundary at 40 ms -> emits "end" and the next cycle's "start".
    app.step_fixed(Duration::from_millis(15)).unwrap();
    assert_eq!(drain_names(&app, &mut cursor), ["end", "start"]);
}

#[test]
fn fixed_restore_replays_first_source_hydration_and_restores_applied_clip() {
    use super::{AnimationPlayer, AnimationRequest};
    use nara_app::{FixedBytes, FixedCheckpoint, FixedRestorePhase};
    let mut world = World::new();
    let a = nara_asset::allocate_anonymous_handle().unwrap();
    let b = nara_asset::allocate_anonymous_handle().unwrap();
    let owner = world.spawn(AnimationPlayer::new(a)).id();
    let encode = |w: &World| {
        let mut out = FixedBytes::new(&|_| None);
        w.get::<AnimationPlayer>(owner)
            .unwrap()
            .encode(w, owner, &mut out);
        out.finish()
    };
    let before = encode(&world);
    let restore = AnimationPlayer::capture_components(&world, &[owner]);
    let clip = PropertyAnimationClip::new(
        Duration::from_secs(1),
        PropertyPlaybackMode::Once,
        vec![],
        vec![],
    )
    .unwrap();
    let mut clips = nara_asset::Assets::default();
    clips.insert(b, clip.clone());
    let revision = clips.slot_revision(b);
    world.insert_resource(clips);
    let hydrate = |w: &mut World| {
        let mut request = w
            .get::<AnimationRequest>(owner)
            .cloned()
            .unwrap_or(AnimationRequest { applied_clip: None });
        request.apply(w.get_mut::<AnimationPlayer>(owner).unwrap(), b, revision);
        w.entity_mut(owner).insert(request);
    };
    hydrate(&mut world);
    let after = encode(&world);
    use nara_ecs::DetectChanges;
    let changed = |w: &World| {
        w.entity(owner)
            .get_ref::<AnimationPlayer>()
            .unwrap()
            .last_changed()
    };
    let initial = changed(&world);
    world.increment_change_tick();
    hydrate(&mut world);
    assert_eq!(changed(&world), initial);
    let applied = AnimationPlayer::capture_components(&world, &[owner]);
    world.entity_mut(owner).remove::<AnimationRequest>();
    assert_ne!(encode(&world), after);
    applied(&mut world, FixedRestorePhase::Write, &[]).unwrap();
    assert_eq!(
        world.get::<AnimationRequest>(owner).unwrap().applied_clip,
        Some(b)
    );
    for phase in [
        FixedRestorePhase::Write,
        FixedRestorePhase::Prune,
        FixedRestorePhase::Finalize,
    ] {
        restore(&mut world, phase, &[]).unwrap();
    }
    assert!(world.get::<AnimationRequest>(owner).is_none());
    assert_eq!(encode(&world), before);
    hydrate(&mut world);
    assert_eq!(world.get::<AnimationPlayer>(owner).unwrap().clip(), b);
    assert_eq!(encode(&world), after);
    // Replacing a clip with identical content invalidates the observed slot.
    world
        .resource_mut::<nara_asset::Assets<PropertyAnimationClip>>()
        .insert(b, clip);
    assert_ne!(encode(&world), after);
}

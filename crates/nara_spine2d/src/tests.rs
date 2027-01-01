use super::*;
use nara_app::{App, FixedTime, RuntimeTimeSettings, SimClock};
use nara_core::{Affine2, Vec2};
use nara_render_data::{DynamicMesh2d, RenderImage2d, TextureRef};
use spine2d::{Atlas, SkeletonData};
use std::{sync::Arc, time::Duration};

const ATLAS: &str = "ink.png\nsize: 4,4\npma: false\nink\nbounds: 0,0,4,4\n\nglow.png\nsize: 4,4\npma: true\nglow\nbounds: 0,0,4,4\n";
fn texture() -> SpinePageTextures {
    SpinePageTextures::new(TextureRef::render_target(
        RenderImage2d::allocate_handle().unwrap(),
    ))
}
fn empty() -> SpineAsset {
    SpineAsset::bind(
        Arc::new(SkeletonData::default()),
        Arc::new(Atlas::parse(ATLAS).unwrap()),
        LoadLimits::default(),
        |_| Some(texture()),
    )
    .unwrap()
}
fn near(a: f32, b: f32) {
    assert!((a - b).abs() < 1e-5, "{a} != {b}");
}

#[test]
fn page_identity_and_missing_binding() {
    let asset = empty();
    let id = asset.atlas().id();
    assert_ne!(
        asset.page(id, 0).unwrap().textures.texture,
        asset.page(id, 1).unwrap().textures.texture
    );
    assert!(asset.page(empty().atlas().id(), 0).is_none());
    let bad = SpineAsset::bind(
        asset.data().clone(),
        Arc::new(Atlas::parse(ATLAS).unwrap()),
        LoadLimits::default(),
        |p| (p.index == 0).then(texture),
    );
    assert!(matches!(
        bad,
        Err(SpineAssetError::MissingPage { index: 1, .. })
    ));
}
#[test]
fn socket_reflection_and_degenerate_axes() {
    let m = Affine2::from_scale_angle_translation(Vec2::new(-2., 1.), 0.7, Vec2::X);
    let pose = SpineBonePose2d::from_affine(m).unwrap();
    assert!(pose.non_uniform_scale && !pose.has_shear && !pose.singular);
    let trs = pose.trs.unwrap();
    let recovered =
        Affine2::from_scale_angle_translation(trs.scale, trs.rotation_radians, trs.translation);
    assert!(recovered.abs_diff_eq(m, 1e-5));
    assert!(
        SpineBonePose2d::from_affine(Affine2::from_scale(Vec2::Y))
            .unwrap()
            .singular
    );
}
#[test]
fn socket_rejects_non_finite_affines() {
    for invalid in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        let axis = Vec2::new(invalid, 0.0);
        for m in [
            Affine2::from_cols(axis, Vec2::Y, Vec2::ZERO),
            Affine2::from_cols(Vec2::X, axis, Vec2::ZERO),
            Affine2::from_translation(axis),
        ] {
            assert!(SpineBonePose2d::from_affine(m).is_none());
        }
    }
}
#[test]
fn socket_reflection_overflows_trs_without_losing_affine_geometry() {
    let m = Affine2::from_cols(
        Vec2::splat(f32::MAX),
        Vec2::new(f32::MAX, -f32::MAX),
        Vec2::ZERO,
    );
    let pose = SpineBonePose2d::from_affine(m).unwrap();
    assert_eq!(pose.affine, m);
    assert!(!pose.singular && !pose.has_shear && !pose.non_uniform_scale);
    assert!(pose.trs.is_none());
}
#[test]
fn socket_nonzero_reflected_projection_cannot_round_to_negative_zero() {
    let m = Affine2::from_cols(
        Vec2::new(3., 1.),
        Vec2::new(f32::from_bits(1), 0.),
        Vec2::ZERO,
    );
    let pose = SpineBonePose2d::from_affine(m).unwrap();
    assert_eq!(pose.affine, m);
    assert!(!pose.singular && pose.has_shear && pose.non_uniform_scale);
    assert!(pose.trs.is_none());
}
#[test]
fn socket_classification_is_invariant_under_extreme_uniform_scales() {
    for scale in [1e-30, 1e30] {
        let m = Affine2::from_cols(Vec2::Y * scale, Vec2::X * scale, Vec2::ZERO);
        let pose = SpineBonePose2d::from_affine(m).unwrap();
        assert!(!pose.singular && !pose.has_shear && !pose.non_uniform_scale);
        assert_eq!(pose.trs.unwrap().scale, Vec2::new(scale, -scale));
        near(
            pose.trs.unwrap().rotation_radians,
            std::f32::consts::FRAC_PI_2,
        );
        let sheared = Affine2::from_cols(Vec2::X * scale, Vec2::ONE * scale, Vec2::ZERO);
        assert!(SpineBonePose2d::from_affine(sheared).unwrap().has_shear);
    }
}

#[test]
fn clock_domains_drive_distinct_schedules() {
    let mut app = App::new();
    app.add_plugins(Spine2dPlugin).unwrap();
    let world = app.world_mut().unwrap();
    world
        .resource_mut::<RuntimeTimeSettings>()
        .set_time_scale(0.5)
        .unwrap();
    world
        .resource_mut::<FixedTime>()
        .set_timestep(Duration::from_millis(10))
        .unwrap();
    let asset = empty();
    let ids = [SimClock::Fixed, SimClock::Virtual, SimClock::Real]
        .map(|clock| world.spawn(SpinePlayer::new(asset.clone(), clock)).id());
    app.update_with_delta(Duration::from_millis(46)).unwrap();
    let world = app.world();
    for ((id, seconds), updates) in ids.into_iter().zip([0.020, 0.023, 0.046]).zip([2, 1, 1]) {
        near(
            world.get::<SpinePlayer>(id).unwrap().skeleton().time(),
            seconds,
        );
        assert_eq!(world.get::<DynamicMesh2d>(id).unwrap().revision, updates);
    }
}

#[test]
fn mid_frame_clock_changes_apply_on_the_next_frame() {
    use nara_app::CoreStage;
    use nara_ecs::{IntoScheduleConfigs, Local, Query};

    fn switch_once(mut switched: Local<bool>, mut players: Query<&mut SpinePlayer>) {
        if !*switched {
            for mut player in &mut players {
                player.clock = match player.clock {
                    SimClock::Fixed => SimClock::Virtual,
                    _ => SimClock::Fixed,
                };
            }
            *switched = true;
        }
    }
    for (millis, ticks) in [(32, 3), (2, 0)] {
        let mut app = App::new();
        app.add_plugins(Spine2dPlugin).unwrap();
        if ticks == 0 {
            app.add_systems(CoreStage::Update, switch_once.before(SpineUpdateSet))
                .unwrap();
        } else {
            app.add_systems(CoreStage::FixedUpdate, switch_once.after(SpineUpdateSet))
                .unwrap();
        }
        let world = app.world_mut().unwrap();
        world
            .resource_mut::<FixedTime>()
            .set_timestep(Duration::from_millis(10))
            .unwrap();
        let ids = [SimClock::Fixed, SimClock::Virtual]
            .map(|clock| world.spawn(SpinePlayer::new(empty(), clock)).id());
        let check = |app: &App, times: [f32; 2], revisions: [u64; 2]| {
            for ((id, time), revision) in ids.into_iter().zip(times).zip(revisions) {
                near(
                    app.world()
                        .get::<SpinePlayer>(id)
                        .unwrap()
                        .skeleton()
                        .time(),
                    time,
                );
                assert_eq!(
                    app.world().get::<DynamicMesh2d>(id).unwrap().revision,
                    revision
                );
            }
        };
        let fixed = ticks as f32 * 0.01;
        let scaled = millis as f32 * 0.001;
        app.update_with_delta(Duration::from_millis(millis))
            .unwrap();
        check(&app, [fixed, scaled], [ticks, 1]);
        app.update_with_delta(Duration::from_millis(21)).unwrap();
        check(&app, [fixed + 0.021, scaled + 0.020], [ticks + 1, 3]);
    }
}

#[cfg(feature = "binary")]
fn binary_export() -> Vec<u8> {
    // All counts fit single-byte varints. No external export or encoder needed.
    let mut bytes = vec![0; 8];
    bytes.extend(b"\x074.3.00");
    let floats =
        |out: &mut Vec<u8>, values: &[f32]| out.extend(values.iter().flat_map(|x| x.to_be_bytes()));
    floats(&mut bytes, &[0., 0., 0., 0., 100.]);
    bytes.extend(b"\x00\x01\x04ink\x01"); // essential only, one string, one root
    bytes.extend(b"\x05root");
    floats(&mut bytes, &[0., 0., 0., 1., 1., 0., 0.]);
    bytes.extend([0; 6]); // inherit, length, skinRequired
    bytes.extend(b"\x01\x05face\x00"); // one slot on root
    bytes.extend([255; 8]); // white, no dark tint
    bytes.extend([1, 0, 0]); // ink, normal blend, no constraints
    bytes.extend([1, 0, 1, 1, 2, 3, 3]); // default skin, mesh, hull and vertex counts
    floats(&mut bytes, &[0., 0., 4., 0., 0., 4.]);
    floats(&mut bytes, &[0., 0., 1., 0., 0., 1.]);
    bytes.extend([0, 1, 2, 0]); // triangle, no timeline slots
    bytes.extend(b"\x01\x04alt\x00\x00"); // named skin, no bones or constraints
    bytes.extend([1, 0, 1, 1, 0]); // region in the same slot
    floats(&mut bytes, &[0., 0., 1., 1., 4., 4.]);
    bytes.push(0); // events
    bytes.extend(b"\x01\x06slide");
    bytes.extend([1, 0, 1, 0, 1, 2, 2, 0]); // one translateX with two keys
    floats(&mut bytes, &[0., 0., 1., 8.]);
    bytes.push(0); // linear
    bytes.extend([0; 9]); // constraints, attachments, draw orders, events
    bytes
}

#[cfg(feature = "binary")]
#[test]
fn binary_translation_matches_export() {
    let bytes = binary_export();
    let load =
        |input: &[u8], limits| SpineAsset::from_binary(input, ATLAS, limits, |_| Some(texture()));
    assert!(matches!(
        load(
            &bytes,
            LoadLimits {
                max_binary_bytes: bytes.len() - 1,
                ..Default::default()
            }
        ),
        Err(SpineAssetError::Runtime(
            spine2d::Error::LimitExceeded { .. }
        ))
    ));
    assert!(load(&bytes[..bytes.len() - 1], LoadLimits::default()).is_err());
    let asset = load(&bytes, LoadLimits::default()).unwrap();
    let mut p = SpinePlayer::new(asset, SimClock::Fixed);
    p.set_animation(0, "slide", false);
    #[cfg(feature = "json")]
    let mut json = {
        let export = r#"{"skeleton":{"spine":"4.3.00"},"bones":[{"name":"root"}],"animations":{"slide":{"bones":{"root":{"translate":[{}, {"time":1,"x":8}]}}}}}"#;
        let mut player = SpinePlayer::new(
            SpineAsset::from_json(export, ATLAS, LoadLimits::default(), |_| Some(texture()))
                .unwrap(),
            SimClock::Fixed,
        );
        player.set_animation(0, "slide", false);
        player
    };
    for x in [2., 4., 6., 8.] {
        p.step(0.25, |_| {}).unwrap();
        near(p.skeleton().bones()[0].world_x(), x);
        #[cfg(feature = "json")]
        {
            json.step(0.25, |_| {}).unwrap();
            near(
                p.skeleton().bones()[0].world_x(),
                json.skeleton().bones()[0].world_x(),
            );
        }
    }
}

#[cfg(feature = "json")]
mod json;

#[cfg(any(feature = "json", feature = "binary"))]
mod admission;

#[cfg(feature = "binary")]
#[test]
fn cooked_page_bindings_must_match_atlas_before_resolution() {
    use nara_asset::{CookedSpine2d, CookedSpinePage};
    let mut cooked = CookedSpine2d {
        skel_bytes: binary_export(),
        atlas_text: "ink.png\nink\nbounds: 0,0,4,4\n".into(),
        pages: vec![CookedSpinePage {
            texture: "0193a100-1111-7000-8000-000000000001".parse().unwrap(),
            normal_map: None,
            width: 4,
            height: 4,
            pma: false,
        }],
    };
    let asset =
        SpineAsset::from_cooked(&cooked, LoadLimits::default(), |_| Some(texture())).unwrap();
    assert_eq!(asset.atlas().pages()[0].width, 4);
    let binary = SpineAsset::from_binary(&cooked.skel_bytes, ATLAS, LoadLimits::default(), |_| {
        Some(texture())
    })
    .unwrap();
    assert!(asset.same_export(&binary));
    assert_eq!(Arc::weak_count(asset.data()), 0);
    assert_eq!(Arc::weak_count(binary.data()), 0);
    let reject = |cooked: &CookedSpine2d| {
        assert!(matches!(
            SpineAsset::from_cooked(cooked, LoadLimits::default(), |_| panic!(
                "resolved before validation"
            )),
            Err(SpineAssetError::PageMismatch)
        ));
    };
    cooked.pages[0].pma = true;
    reject(&cooked);
    cooked.pages.clear();
    reject(&cooked);
}

#[cfg(feature = "json")]
#[test]
fn live_slots_restore_named_tracks_and_skin_without_replacing_mesh_ownership() {
    use nara_asset::{Assets, allocate_anonymous_handle};
    let export = r#"{"skeleton":{"spine":"4.3.00"},"bones":[{"name":"root"}],"skins":[{"name":"coat"}],"animations":{"idle":{},"slide":{"bones":{"root":{"translate":[{}, {"time":1,"x":8}]}}}}}"#;
    let load = |json: &str| {
        SpineAsset::from_json(json, ATLAS, LoadLimits::default(), |_| Some(texture())).unwrap()
    };
    let handle = allocate_anonymous_handle().unwrap();
    let mut app = App::new();
    app.add_plugins(Spine2dPlugin).unwrap();
    let swap = |app: &mut App, asset| {
        app.world_mut()
            .unwrap()
            .resource_mut::<Assets<SpineAsset>>()
            .insert(handle, asset);
    };
    let first = load(export);
    swap(&mut app, first.clone());
    let mut player = SpinePlayer::new(first, SimClock::Virtual).with_source_handle(handle);
    player.skeleton_mut().set_skin("coat").unwrap();
    player.skeleton_mut().set_position(3., 4.);
    player.skeleton_mut().set_y_down(true);
    player.skeleton_mut().set_scale(-1., 2.);
    player.skeleton_mut().set_color([0.2, 0.4, 0.6, 0.8]);
    player.mix_data_mut().set_default_mix(0.25).unwrap();
    player
        .mix_data_mut()
        .set_mix("idle", "slide", 0.75)
        .unwrap();
    player.mix_data_mut().set_mix("idle", "idle", 0.25).unwrap();
    player.set_time_scale(0.5).unwrap();
    player.set_animation(0, "slide", true);
    player.set_animation(3, "idle", false);
    let host = DynamicMesh2d::default();
    let original = host.snapshot();
    let id = app.world_mut().unwrap().spawn((player, host)).id();
    app.update_with_delta(Duration::from_millis(100)).unwrap();
    let second = load(&export.replace("\"x\":8", "\"x\":16"));
    swap(&mut app, second.clone());
    app.update_with_delta(Duration::ZERO).unwrap();
    let player = app.world().get::<SpinePlayer>(id).unwrap();
    assert!(Arc::ptr_eq(player.asset().data(), second.data()));
    assert_eq!(player.skeleton().skin().unwrap().name(), "coat");
    near(player.time_scale(), 0.5);
    for (index, name, looped) in [(0, "slide", true), (3, "idle", false)] {
        let state = player.state();
        let track = state.track(index).unwrap().entry(state).unwrap();
        assert_eq!(track.animation().name(), name);
        assert_eq!(track.looped(), looped);
        near(track.track_time(), 0.05);
    }
    let skeleton = player.skeleton();
    assert_eq!(skeleton.position(), (3., 4.));
    assert!(skeleton.is_y_down());
    assert_eq!((skeleton.scale_x(), skeleton.scale_y()), (-1., -2.));
    assert_eq!(skeleton.color(), [0.2, 0.4, 0.6, 0.8]);
    near(skeleton.bones()[0].world_x(), 3. - 0.8);
    let mixes = player.state().data();
    near(mixes.default_mix(), 0.25);
    near(mixes.mix_by_name("idle", "slide"), 0.75);
    near(mixes.mix_by_name("slide", "idle"), 0.25);
    app.world_mut()
        .unwrap()
        .get_mut::<SpinePlayer>(id)
        .unwrap()
        .mix_data_mut()
        .set_default_mix(0.5)
        .unwrap();
    swap(
        &mut app,
        load(&export.replace("slide", "gone").replace("coat", "gone")),
    );
    app.update_with_delta(Duration::ZERO).unwrap();
    let player = app.world().get::<SpinePlayer>(id).unwrap();
    assert!(player.state().track(0).is_none());
    assert!(player.state().track(3).is_some());
    assert!(player.skeleton().skin().is_none());
    let mixes = player.state().data();
    near(mixes.mix_by_name("idle", "slide"), 0.5);
    near(mixes.mix_by_name("idle", "idle"), 0.25);
    app.world_mut()
        .unwrap()
        .entity_mut(id)
        .remove::<SpinePlayer>();
    assert!(Arc::ptr_eq(
        &app.world().get::<DynamicMesh2d>(id).unwrap().snapshot(),
        &original
    ));
}

#[test]
fn fixed_catchup_can_publish_only_the_last_pose() {
    let mut app = App::new();
    app.add_plugins(Spine2dPlugin).unwrap();
    let world = app.world_mut().unwrap();
    world
        .resource_mut::<FixedTime>()
        .set_timestep(Duration::from_millis(10))
        .unwrap();
    let e = world
        .spawn(
            SpinePlayer::new(empty(), SimClock::Fixed)
                .with_publish_mode(SpinePublishMode::Coalesced),
        )
        .id();
    app.update_with_delta(Duration::from_millis(46)).unwrap();
    let p = app.world().get::<SpinePlayer>(e).unwrap();
    assert_eq!((p.pose_revision(), p.published_mesh_revision()), (4, 4));
    assert_eq!(app.world().get::<DynamicMesh2d>(e).unwrap().revision, 1);
}

#[test]
fn coalesced_publication_flushes_exact_batches_and_retries_at_zero_steps() {
    let mut app = App::new();
    app.add_plugins(Spine2dPlugin).unwrap();
    let id = app
        .world_mut()
        .unwrap()
        .spawn(
            SpinePlayer::new(empty(), SimClock::Fixed)
                .with_publish_mode(SpinePublishMode::Coalesced),
        )
        .id();
    let revision = |app: &App| {
        let player = app.world().get::<SpinePlayer>(id).unwrap();
        (player.pose_revision(), player.published_mesh_revision())
    };
    let step = Duration::from_millis(10);
    app.step_fixed_batch(step, 3.try_into().unwrap()).unwrap();
    assert_eq!(revision(&app), (3, 3));
    assert_eq!(app.world().get::<DynamicMesh2d>(id).unwrap().revision, 1);
    app.advance_simulation_frame_boundary(false).unwrap();
    assert_eq!(app.world().get::<DynamicMesh2d>(id).unwrap().revision, 1);
    app.world_mut()
        .unwrap()
        .entity_mut(id)
        .remove::<DynamicMesh2d>();
    app.replay_fixed_frame(step, 2.try_into().unwrap()).unwrap();
    assert_eq!(revision(&app), (5, 3));
    let failures = app.world().resource::<nara_ecs::Messages<SpineFailure>>();
    assert_eq!(
        failures
            .get_cursor()
            .read(failures)
            .filter(
                |failure| failure.entity == id && matches!(failure.error, SpineError::MissingMesh)
            )
            .count(),
        1
    );
    app.world_mut()
        .unwrap()
        .entity_mut(id)
        .insert(DynamicMesh2d::default());
    app.advance_simulation_frame_boundary(false).unwrap();
    assert_eq!(revision(&app), (5, 5));
    assert_eq!(app.world().get::<DynamicMesh2d>(id).unwrap().revision, 1);
}

#[cfg(all(feature = "json", feature = "binary"))]
#[test]
fn independently_parsed_binary_rebinds_without_resetting_mix() {
    let limits = LoadLimits::default();
    let json = r#"{"skeleton":{"spine":"4.3.00"},"bones":[{"name":"root"}],"animations":{"idle":{},"slide":{}}}"#;
    let bytes =
        SpineAsset::cook_json_to_skel(json, limits, spine2d::SkelEncodeOptions::default()).unwrap();
    let parse = || {
        SpineAsset::bind(
            SpineAsset::parse_skel(&bytes, limits).unwrap(),
            Arc::new(Atlas::parse(ATLAS).unwrap()),
            limits,
            |_| Some(texture()),
        )
        .unwrap()
    };
    let (first, second) = (parse(), parse());
    assert_ne!(first.data().id(), second.data().id());
    let original = first.data().clone();
    let mut app = App::new();
    app.add_plugins(Spine2dPlugin).unwrap();
    let handle = nara_asset::allocate_anonymous_handle().unwrap();
    let mut player = SpinePlayer::new(first, SimClock::Virtual).with_source_handle(handle);
    player.mix_data_mut().set_default_mix(1.).unwrap();
    player.set_animation(0, "idle", true);
    let id = app.world_mut().unwrap().spawn(player).id();
    app.update_with_delta(Duration::from_millis(10)).unwrap();
    app.world_mut()
        .unwrap()
        .get_mut::<SpinePlayer>(id)
        .unwrap()
        .set_animation(0, "slide", true);
    app.update_with_delta(Duration::from_millis(10)).unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<nara_asset::Assets<SpineAsset>>()
        .insert(handle, second.clone());
    app.update_with_delta(Duration::from_millis(10)).unwrap();
    let player = app.world().get::<SpinePlayer>(id).unwrap();
    assert!(Arc::ptr_eq(player.asset().data(), &original));
    assert!(player.asset().same_pages(&second));
    let state = player.state();
    assert!(state.track(0).unwrap().mixing_from(state).is_some());
}
#[cfg(feature = "json")]
#[test]
fn page_rebind_and_republication_keep_active_mix() {
    use nara_asset::{Assets, allocate_anonymous_handle};
    let export = r#"{"skeleton":{"spine":"4.3.00"},"bones":[{"name":"root"}],"animations":{"idle":{},"slide":{}}}"#;
    let asset =
        SpineAsset::from_json(export, ATLAS, LoadLimits::default(), |_| Some(texture())).unwrap();
    let rebound = SpineAsset::bind(
        asset.data().clone(),
        Arc::new(Atlas::parse(ATLAS).unwrap()),
        LoadLimits::default(),
        |_| Some(texture()),
    )
    .unwrap();
    let mut app = App::new();
    app.add_plugins(Spine2dPlugin).unwrap();
    let handle = allocate_anonymous_handle().unwrap();
    let mut p = SpinePlayer::new(asset, SimClock::Virtual).with_source_handle(handle);
    p.mix_data_mut().set_default_mix(1.).unwrap();
    p.set_animation(0, "idle", true);
    let e = app.world_mut().unwrap().spawn(p).id();
    app.update_with_delta(Duration::from_millis(10)).unwrap();
    app.world_mut()
        .unwrap()
        .get_mut::<SpinePlayer>(e)
        .unwrap()
        .set_animation(0, "slide", true);
    app.update_with_delta(Duration::from_millis(10)).unwrap();
    let reparsed =
        SpineAsset::from_json(export, ATLAS, LoadLimits::default(), |_| Some(texture())).unwrap();
    let initial_data = app
        .world()
        .get::<SpinePlayer>(e)
        .unwrap()
        .asset()
        .data()
        .clone();
    assert_ne!(initial_data.id(), reparsed.data().id());
    for updated in [rebound.clone(), rebound, reparsed] {
        app.world_mut()
            .unwrap()
            .resource_mut::<Assets<SpineAsset>>()
            .insert(handle, updated.clone());
        app.update_with_delta(Duration::from_millis(10)).unwrap();
        let player = app.world().get::<SpinePlayer>(e).unwrap();
        assert!(Arc::ptr_eq(&initial_data, player.asset().data()));
        assert!(player.asset().same_pages(&updated));
        let state = player.state();
        assert!(state.track(0).unwrap().mixing_from(state).is_some());
    }
}

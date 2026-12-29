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
    let pose = SpineBonePose2d::from_affine(m);
    assert!(pose.non_uniform_scale && !pose.has_shear && !pose.singular);
    let recovered =
        Affine2::from_scale_angle_translation(pose.scale, pose.rotation_radians, pose.translation);
    assert!(recovered.abs_diff_eq(m, 1e-5));
    assert!(SpineBonePose2d::from_affine(Affine2::from_scale(Vec2::Y)).singular);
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

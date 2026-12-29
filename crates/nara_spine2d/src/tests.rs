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
    assert!(matches!(bad, Err(SpineError::MissingPage { index: 1, .. })));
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

#[cfg(feature = "binary")]
#[test]
fn binary_translation_matches_export() {
    // All counts fit single-byte varints. No external export or encoder needed.
    let mut bytes = vec![0; 8];
    bytes.extend(b"\x074.3.00");
    let floats =
        |out: &mut Vec<u8>, values: &[f32]| out.extend(values.iter().flat_map(|x| x.to_be_bytes()));
    floats(&mut bytes, &[0., 0., 0., 0., 100.]);
    bytes.extend([0, 0, 1]); // essential only, empty string table, one root
    bytes.extend(b"\x05root");
    floats(&mut bytes, &[0., 0., 0., 1., 1., 0., 0.]);
    bytes.extend([0; 6]); // inherit, length, skinRequired
    bytes.extend([0; 5]); // slots, constraints, default skin, skins, events
    bytes.extend(b"\x01\x06slide");
    bytes.extend([1, 0, 1, 0, 1, 2, 2, 0]); // one translateX with two keys
    floats(&mut bytes, &[0., 0., 1., 8.]);
    bytes.push(0); // linear
    bytes.extend([0; 9]); // constraints, attachments, draw orders, events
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
        Err(SpineError::Runtime(spine2d::Error::LimitExceeded { .. }))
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

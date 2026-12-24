#![cfg(all(feature = "wgpu", not(target_family = "wasm")))]
use nara_app::App;
use nara_asset::{
    AssetPlugin,
    image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat},
};
use nara_core::{Color, LinearRgb, Vec2, Vec3};
use nara_ecs::{Entity, World};
use nara_render_3d::{
    AmbientLight, Camera, CameraCut3d, CameraProjection, DirectionalLight, Mesh3d, MotionVectors3d,
    MsaaSamples, PointLight, Render3dCorePlugin, Render3dShared, ShadowConfig3d, ShadowFilterMode,
    StandardMaterial, TaaSettings, geometry,
};
use nara_render_core::{Extent2d, RenderPlugin, RenderTarget, gpu::RenderFrameOutput};
use nara_scene::spatial::{SpatialPlugin, Transform};
use nara_sprite_3d::prelude::*;
mod support;
use support::{Scene, WIDTH, white};

fn sun(world: &mut World, direction: Vec3) {
    world.spawn((
        DirectionalLight {
            intensity: 2.,
            shadows_enabled: true,
            ..Default::default()
        },
        Transform::IDENTITY.with_looking_to(direction, Vec3::Y),
    ));
}
fn changes(a: &[u8], b: &[u8], channel: usize) -> usize {
    a.as_chunks::<4>()
        .0
        .iter()
        .zip(b.as_chunks::<4>().0)
        .filter(|(x, y)| y[channel].saturating_sub(x[channel]) > 4)
        .count()
}
#[test]
#[ignore = "requires a Vulkan adapter"]
fn uc1_sprite_only_scene_renders_without_terrain_and_with_shadows_and_lighting() {
    let mut scene = Scene::new(MsaaSamples::Off, false, true);
    let id = scene.sprite;
    let ambient = scene.render("no-cascades");
    assert!(
        ambient
            .as_chunks::<4>()
            .0
            .iter()
            .any(|p| p[1] > p[0].saturating_add(20))
    );
    scene.change(|w| sun(w, Vec3::new(0.7, -1., 0.45)));
    let lit = scene.render("scout");
    scene.change(|w| w.get_mut::<Sprite3d>(id).unwrap().shadow_policy = Sprite3dShadowPolicy::None);
    let unshadowed = scene.render("no-caster");
    // The light-facing card must not cast a hard line across the face.
    for x in 112..144 {
        let start = (112 * WIDTH as usize + x) * 4;
        assert!(
            lit[start..start + 3]
                .iter()
                .zip(&unshadowed[start..start + 3])
                .all(|(a, b)| a.abs_diff(*b) <= 3)
        );
    }
    assert!(changes(&lit, &unshadowed, 0) > 40, "missing ground shadow");
    scene.change(|w| w.get_mut::<Sprite3d>(id).unwrap().flash_white = 1.);
    assert!(changes(&unshadowed, &scene.render("hit-flash"), 2) > 300);
}
#[test]
#[ignore = "requires a Vulkan adapter"]
fn pcss_penumbra_differs_from_hard_pcf_on_sprite_receiver() {
    let mut scene = Scene::new(MsaaSamples::Off, false, false);
    let id = scene.sprite;
    scene.change(|w| {
        sun(w, Vec3::new(1., 0., -1.));
        w.get_mut::<Sprite3d>(id).unwrap().shadow_policy = Sprite3dShadowPolicy::None;
        w.spawn((
            white()
                .with_size(Vec2::splat(0.6))
                .with_shadow_policy(Sprite3dShadowPolicy::FollowTransform),
            Transform::from_xyz(-1.4, 0., 1.4),
        ));
    });
    let hard = scene.render("pcf");
    scene.change(|w| {
        w.insert_resource(ShadowFilterMode::Pcss {
            light_angular_radius: 0.08,
            pcss_penumbra_scale: 2.,
        })
    });
    let soft = scene.render("pcss");
    let delta = hard
        .as_chunks::<4>()
        .0
        .iter()
        .zip(soft.as_chunks::<4>().0)
        .enumerate()
        .filter(|(i, (a, b))| {
            let i = *i as u32;
            (70..186).contains(&(i % WIDTH))
                && (70..186).contains(&(i / WIDTH))
                && a[0].abs_diff(b[0]) > 3
        })
        .count();
    assert!(delta > 40, "only {delta} receiver pixels changed");
}
#[test]
#[ignore = "requires a Vulkan adapter"]
fn surface_outputs_1x_and_4x_msaa_normals_velocity_reactive_mask() {
    for samples in [MsaaSamples::Off, MsaaSamples::X4] {
        let mut scene = Scene::new(samples, true, false);
        let id = scene.sprite;
        let camera = scene.camera;
        scene.change(|w| w.get_mut::<Sprite3d>(id).unwrap().normal_bend = 0.5);
        let (normal, velocity, mask) = scene.surfaces();
        assert_eq!(velocity, Vec2::ZERO);
        for (value, expected) in normal.into_iter().zip([
            0.,
            std::f32::consts::FRAC_1_SQRT_2,
            std::f32::consts::FRAC_1_SQRT_2,
            1.,
        ]) {
            assert!((value - expected).abs() < 0.002, "{normal:?}");
        }
        assert!(mask.abs_diff(217) <= 1, "mask {mask}");
        scene.change(|w| w.get_mut::<Transform>(id).unwrap().translation.x = 0.25);
        let (_, velocity, _) = scene.surfaces();
        assert!(
            velocity.abs_diff_eq(Vec2::X * 0.0625, 0.0002),
            "{samples:?} {velocity}"
        );
        scene.change(|w| {
            w.entity_mut(camera).insert(CameraCut3d::default());
            w.get_mut::<Transform>(id).unwrap().translation.x = 0.5;
        });
        assert_eq!(scene.surfaces().1, Vec2::ZERO);
    }
}
#[test]
#[ignore = "requires a Vulkan adapter"]
fn steady_frames_zero_gpu_allocations() {
    let mut scene = Scene::new(MsaaSamples::Off, false, true);
    scene.change(|w| sun(w, Vec3::new(0.5, -1., -0.3)));
    for _ in 0..2 {
        scene.frame();
    }
    for i in 0..8 {
        let work = scene.frame().report.work;
        assert_eq!(
            (work.created_buffer_calls, work.created_texture_calls),
            (0, 0),
            "steady {i}"
        );
    }
}
#[test]
#[ignore = "requires a Vulkan adapter"]
fn local_shadow_multi_tile_isolation() {
    let mut scene = Scene::new(MsaaSamples::Off, false, true);
    let id = scene.sprite;
    scene.change(|w| {
        for (x, color) in [
            (-1.5, Color::rgba(1., 0., 0., 1.)),
            (1.5, Color::rgba(0., 0., 1., 1.)),
        ] {
            w.spawn((
                PointLight {
                    color,
                    intensity: 20.,
                    range: 8.,
                    shadows_enabled: true,
                },
                Transform::from_xyz(x, 3., -0.8),
            ));
        }
    });
    let both = scene.render("local-shadows");
    scene.change(|w| w.get_mut::<Sprite3d>(id).unwrap().cast_local_shadows = false);
    let off = scene.render("local-off");
    for channel in [0, 2] {
        assert!(
            changes(&both, &off, channel) > 30,
            "no shadow from light channel {channel}"
        );
    }
}

use nara_asset::model::Material3dDescriptor;
use nara_core::{Color, Quat, UVec3, Vec3};
use nara_ecs::Entity;
use nara_gi_3d::prelude::*;
use nara_render_3d::{
    AmbientLight, FeatureDescriptor, FeatureFlags, Gpu3dPass, RenderFeature3d, RenderFeature3dStage,
};
use nara_render_data::RenderLayers;
use nara_scene::spatial::{GlobalTransform3d, InheritedVisibility, Transform3d};

use super::support::{Frame, RenderTest, cuboid, looking_at, material};

const PROXY: Vec3 = Vec3::new(-0.65, 1.35, 5.05);
const EYE: Vec3 = Vec3::new(0.0, 1.65, 3.8);
const FLOOR: Vec3 = Vec3::new(-0.7, 0.002, 0.9);
const WALL: Vec3 = Vec3::new(-0.7, 0.8, -1.798);

fn alcove() -> (RenderTest, Entity, DdgiVolume3d) {
    alcove_with_feature(|_| {})
}

fn alcove_with_feature(extra: impl FnOnce(&mut Gpu3dPass)) -> (RenderTest, Entity, DdgiVolume3d) {
    let mut scene = RenderTest::new(extra);
    scene.pose = looking_at(EYE, Vec3::new(0.0, 1.05, -1.15));
    let settings = DdgiVolume3d {
        near: DdgiCascade3d {
            spacing: 2.0,
            counts: UVec3::new(7, 5, 7),
        },
        far: DdgiCascade3d {
            spacing: 3.0,
            counts: UVec3::new(7, 5, 7),
        },
        intensity: 1.5,
        ..Default::default()
    };
    scene.world.entity_mut(scene.camera).insert(settings);
    scene.world.spawn(AmbientLight {
        color: Color::WHITE,
        intensity: 0.13,
    });
    let plaster = material(Material3dDescriptor {
        base_color: Color::rgb(0.82, 0.81, 0.79),
        roughness: 0.9,
        ..Default::default()
    });
    let timber = material(Material3dDescriptor {
        base_color: Color::rgb(0.20, 0.12, 0.07),
        roughness: 0.85,
        ..Default::default()
    });
    for (center, size) in [
        (Vec3::new(0.0, -0.12, 1.2), Vec3::new(4.8, 0.24, 6.4)),
        (Vec3::new(0.0, 1.5, -1.9), Vec3::new(4.8, 3.0, 0.2)),
        (Vec3::new(-2.3, 1.5, 0.1), Vec3::new(0.2, 3.0, 4.0)),
        (Vec3::new(2.3, 1.5, 0.1), Vec3::new(0.2, 3.0, 4.0)),
        (Vec3::new(0.0, 3.04, 0.1), Vec3::new(4.8, 0.18, 4.0)),
    ] {
        cuboid(&mut scene.world, center, size, plaster.clone());
    }
    for (center, size) in [
        (Vec3::new(0.0, 2.68, -1.72), Vec3::new(4.45, 0.27, 0.23)),
        (Vec3::new(0.0, 2.78, 1.45), Vec3::new(4.45, 0.3, 0.24)),
        (Vec3::new(-2.05, 1.35, -1.67), Vec3::new(0.24, 2.7, 0.27)),
        (Vec3::new(2.05, 1.35, -1.67), Vec3::new(0.24, 2.7, 0.27)),
        (Vec3::new(1.3, 0.14, -1.35), Vec3::new(1.3, 0.28, 0.75)),
    ] {
        cuboid(&mut scene.world, center, size, timber.clone());
    }
    let pose = Transform3d::from_translation(PROXY);
    let proxy = scene
        .world
        .spawn((
            GiEmissiveProxy3d {
                enabled: false,
                shape: GiEmissiveProxyShape3d::Sphere { radius: 0.85 },
                color: Color::from_hex(0xff9c38),
                intensity: 18.0,
                range: 8.0,
                ..Default::default()
            },
            pose,
            GlobalTransform3d::from_transform(pose),
        ))
        .id();
    (scene, proxy, settings)
}

fn warm(scene: &mut RenderTest, frames: u32) -> Frame {
    let mut last = scene.draw();
    for _ in 1..frames {
        last = scene.draw();
    }
    last
}

fn amber(frame: &Frame, center: Vec3) -> f32 {
    let mut total = 0.0;
    for x in -4..=4 {
        for row in -2..=2 {
            let axis = if center.y < 0.01 { Vec3::Z } else { Vec3::Y };
            let [red, _, blue, _] =
                frame.at(center + Vec3::X * (x as f32 * 0.13) + axis * (row as f32 * 0.14));
            total += f32::from(red) - f32::from(blue);
        }
    }
    total / 45.0
}

fn enable(scene: &mut RenderTest, proxy: Entity, enabled: bool) {
    scene
        .world
        .get_mut::<GiEmissiveProxy3d>(proxy)
        .unwrap()
        .enabled = enabled;
}

#[test]
#[ignore = "requires a Vulkan WGPU adapter"]
fn ddgi_offscreen_emissive_proxy_lights_snow_and_plaster() {
    let (mut scene, proxy, settings) = alcove();
    assert!((PROXY - EYE).dot(scene.pose.z_axis.truncate()) > 0.85);
    let off = warm(&mut scene, 22);
    enable(&mut scene, proxy, true);
    let on = warm(&mut scene, 36);
    assert!(scene.gi_status().diffuse_probes_active);
    for point in [FLOOR, WALL] {
        let a = amber(&off, point);
        let b = amber(&on, point);
        eprintln!("amber contrast at {point:?}: {a:.2} -> {b:.2}");
        assert!(
            b > a + 10.0,
            "amber contrast at {point:?}: {a:.2} -> {b:.2}"
        );
    }
    off.save("ddgi_emissive_proxy_off");
    on.save("ddgi_emissive_proxy_on");

    let shift = Vec3::new(-128.0, 0.0, 0.0);
    scene.rebase(shift);
    let rebased = scene.draw();
    assert!((amber(&rebased, FLOOR + shift) - amber(&on, FLOOR)).abs() < 3.0);

    scene
        .world
        .entity_mut(scene.camera)
        .remove::<DdgiVolume3d>();
    let direct_only = scene.draw();
    enable(&mut scene, proxy, false);
    assert_eq!(scene.draw().pixels, direct_only.pixels);

    scene.world.entity_mut(scene.camera).insert(settings);
    enable(&mut scene, proxy, true);
    scene
        .world
        .get_mut::<GiEmissiveProxy3d>(proxy)
        .unwrap()
        .render_layers = RenderLayers::layer(5);
    let masked = warm(&mut scene, 22);
    scene
        .world
        .get_mut::<GiEmissiveProxy3d>(proxy)
        .unwrap()
        .render_layers = RenderLayers::ALL;
    scene
        .world
        .entity_mut(proxy)
        .insert(InheritedVisibility::HIDDEN);
    let hidden = warm(&mut scene, 22);
    for frame in [&masked, &hidden] {
        assert!((amber(frame, FLOOR + shift) - amber(&off, FLOOR)).abs() < 3.0);
    }
}

fn allocate_counts(frame: &Frame) -> [u64; 4] {
    let work = frame.report.work;
    [
        work.created_buffer_calls,
        work.created_texture_calls,
        work.total_bind_group_calls(),
        work.created_pipeline_calls,
    ]
}

#[test]
#[ignore = "requires a Vulkan WGPU adapter"]
fn ddgi_adapts_to_a_chroma_shift_from_a_rotated_proxy_box() {
    let mut gains = [0.0; 2];
    for (strength, gain) in [0.0, 0.55].into_iter().zip(&mut gains) {
        let (mut scene, proxy, mut settings) = alcove();
        settings.adaptive_hysteresis_strength = 0.0;
        scene.world.entity_mut(scene.camera).insert(settings);
        let pose = Transform3d {
            translation: PROXY,
            rotation: Quat::from_rotation_y(0.65),
            ..Transform3d::IDENTITY
        };
        scene
            .world
            .entity_mut(proxy)
            .insert((pose, GlobalTransform3d::from_transform(pose)));
        let tint = Color::rgb(2.6, 0.62, 0.06);
        {
            let mut light = scene.world.get_mut::<GiEmissiveProxy3d>(proxy).unwrap();
            light.enabled = true;
            light.shape = GiEmissiveProxyShape3d::Box {
                half_extents: Vec3::new(0.9, 1.0, 0.35),
            };
            light.color = Color::WHITE;
            light.intensity = 8.0;
        }
        let neutral = warm(&mut scene, 24);
        settings.adaptive_hysteresis_strength = strength;
        scene.world.entity_mut(scene.camera).insert(settings);
        scene
            .world
            .get_mut::<GiEmissiveProxy3d>(proxy)
            .unwrap()
            .color = tint;
        let shifted = warm(&mut scene, 4);
        *gain = amber(&shifted, FLOOR) - amber(&neutral, FLOOR);
    }
    let [fixed, adaptive] = gains;
    eprintln!(
        "4-frame amber contrast gain on chroma shift: fixed {fixed:.2}, adaptive {adaptive:.2}"
    );
    assert!(fixed > 0.0 && adaptive > fixed * 1.25, "{gains:?}");
}

#[test]
#[ignore = "requires a Vulkan WGPU adapter"]
fn ddgi_dirty_region_halves_convergence_time_without_steady_allocations() {
    let (mut history_only, _, _) =
        alcove_with_feature(|pass| pass.register_feature(OpaqueHistoryOnly));
    history_only
        .world
        .entity_mut(history_only.camera)
        .remove::<DdgiVolume3d>();
    warm(&mut history_only, 24);
    for _ in 0..8 {
        let frame = history_only.draw();
        assert!(frame.passes().contains(&"3d.opaque_history"));
        assert_eq!(allocate_counts(&frame), [0, 0, 0, 0]);
    }
    eprintln!(
        "stock opaque history only: 0 buffers, 0 textures, 0 bind groups, 0 pipelines per frame"
    );

    let mut comparisons = Vec::new();
    for inside in [false, true] {
        let (mut scene, proxy, mut settings) = alcove();
        // Isolate the authored refresh and hysteresis from the adaptive response.
        settings.adaptive_hysteresis_strength = 0.0;
        scene.world.entity_mut(scene.camera).insert(settings);
        let position = if inside {
            Vec3::new(0.0, 0.0, 0.75)
        } else {
            Vec3::X * 100.0
        };
        let transform = Transform3d {
            translation: position,
            rotation: Quat::from_rotation_y(0.22),
            ..Transform3d::IDENTITY
        };
        let region = scene
            .world
            .spawn((
                GiDirtyRegion3d {
                    enabled: false,
                    shape: GiDirtyRegionShape3d::Box {
                        half_extents: Vec3::new(5.5, 4.5, 6.5),
                    },
                    urgency: 0.9,
                    min_hysteresis: 0.35,
                    ..Default::default()
                },
                transform,
                GlobalTransform3d::from_transform(transform),
            ))
            .id();
        let before = warm(&mut scene, 24);
        let baseline = amber(&before, FLOOR);
        enable(&mut scene, proxy, true);
        scene
            .world
            .get_mut::<GiDirtyRegion3d>(region)
            .unwrap()
            .enabled = true;
        let mut samples = Vec::new();
        let mut comparison = None;
        let mut max_allocations = [0; 4];
        for step in 1..=48 {
            let frame = scene.draw();
            samples.push(amber(&frame, FLOOR) - baseline);
            for (maximum, count) in max_allocations.iter_mut().zip(allocate_counts(&frame)) {
                *maximum = (*maximum).max(count);
            }
            if step == 4 {
                comparison = Some(frame);
            }
        }
        eprintln!(
            "dirty box contains the receiver probe neighborhood={inside}, frame 4 amber gain={:.2}, frame 48={:.2}, allocations={max_allocations:?}",
            samples[3], samples[47]
        );
        assert_eq!(max_allocations, [0, 0, 0, 0]);
        comparisons.push((samples, comparison.unwrap()));
    }
    let [(outside, left), (inside, right)] = comparisons.try_into().ok().unwrap();
    let target = inside[47] * 0.5;
    assert!(target > 5.0);
    let time = |samples: &[f32]| samples.iter().position(|&value| value >= target).unwrap() + 1;
    let (outside_frames, inside_frames) = (time(&outside), time(&inside));
    eprintln!(
        "50% of settled amber contrast ({target:.2}): outside {outside_frames} frames, inside {inside_frames} frames"
    );
    assert!(outside_frames >= 2 * inside_frames);
    left.save_side_by_side(&right, "ddgi_dirty_region_convergence");
}

struct OpaqueHistoryOnly;

impl RenderFeature3d for OpaqueHistoryOnly {
    fn descriptor(&self) -> FeatureDescriptor {
        FeatureDescriptor {
            flags: FeatureFlags::OPAQUE_HISTORY | FeatureFlags::COMPUTE_ONLY,
            ..FeatureDescriptor::new(RenderFeature3dStage::AfterOpaque)
        }
    }
}

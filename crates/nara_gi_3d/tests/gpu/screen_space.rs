use nara_asset::model::Material3dDescriptor;
use nara_core::{Color, Quat, Vec3};
use nara_ecs::{Entity, World};
use nara_gi_3d::{SscsSettings, SsilSettings};
use nara_render_3d::{
    AmbientLight, Camera, CameraLightingCut3d, DirectionalLight, GtaoSettings, MsaaSamples,
    NotShadowCaster, PointLight, ShadowConfig3d, StandardMaterial,
};
use nara_scene::spatial::{GlobalTransform, Transform};

use super::support::{RenderTest, cuboid, material};

#[test]
#[ignore = "requires a Vulkan WGPU adapter"]
fn ssil_bounces_cornell_wall_radiance_and_resets_on_lighting_cut() {
    check_ssil(false);
}
#[test]
#[ignore = "requires a Vulkan WGPU adapter"]
fn half_resolution_ssil_preserves_bounce_and_lighting_cuts() {
    check_ssil(true);
}
fn check_ssil(half_resolution: bool) {
    let mut scene = RenderTest::new(|_| {});
    cornell(&mut scene.world);
    scene.world.entity_mut(scene.camera).insert(GtaoSettings {
        half_resolution,
        enabled: true,
        radius: 1.15,
        intensity: 0.45,
    });
    let off = scene.draw();
    assert_eq!(scene.draw().pixels, off.pixels);
    scene.world.entity_mut(scene.camera).insert(SsilSettings {
        intensity: 1.7,
        radius: 2.8,
        temporal_blend: 0.25,
        ..Default::default()
    });
    assert_eq!(
        scene.draw().pixels,
        off.pixels,
        "first SSIL frame has no history"
    );
    let mut bounce = scene.draw();
    for _ in 0..5 {
        bounce = scene.draw();
    }
    let shows_bounce = |world| {
        let a = off.at(world);
        let b = bounce.at(world);
        b[0] > a[0].saturating_add(8) && b[2].abs_diff(a[2]) <= 5
    };
    let mut colored_floor = 0;
    for row in 0..14 {
        for x in -12..=12 {
            let world = Vec3::new(x as f32 * 0.15, 0.002, -1.72 + row as f32 * 0.10);
            colored_floor += usize::from(shows_bounce(world));
        }
    }
    let mut colored_wall = 0;
    for y in 0..12 {
        for z in 0..11 {
            let world = Vec3::new(-2.389, 0.1 + y as f32 * 0.12, -1.81 + z as f32 * 0.12);
            colored_wall += usize::from(shows_bounce(world));
        }
    }
    assert!(
        colored_floor > 45 && colored_wall > 25,
        "warm samples: {colored_floor} floor, {colored_wall} wall"
    );
    eprintln!("SSIL warm samples: {colored_floor} floor, {colored_wall} wall");
    if half_resolution {
        off.save_side_by_side(&bounce, "ssil_half_resolution");
    } else {
        off.save("ssil_off");
        bounce.save("ssil_bounce");
    }
    scene
        .world
        .entity_mut(scene.camera)
        .insert(CameraLightingCut3d::default());
    assert_eq!(scene.draw().pixels, off.pixels);
    scene
        .world
        .get_mut::<SsilSettings>(scene.camera)
        .unwrap()
        .enabled = false;
    assert_eq!(
        scene.draw().pixels,
        off.pixels,
        "disabled SSIL clears all RGB contributions"
    );
}

#[test]
#[ignore = "requires a Vulkan WGPU adapter"]
fn sscs_matches_the_second_directional_caster_without_gtao() {
    let mut scene = RenderTest::new(|_| {});
    contacts(&mut scene.world);
    for msaa in [MsaaSamples::Off, MsaaSamples::X4] {
        scene
            .world
            .get_mut::<Camera>(scene.camera)
            .unwrap()
            .pbr_mut()
            .unwrap()
            .msaa = msaa;
        scene
            .world
            .entity_mut(scene.camera)
            .remove::<SscsSettings>();
        let off = scene.draw();
        scene.world.entity_mut(scene.camera).insert(SscsSettings {
            max_distance: 1.5,
            thickness: 0.22,
            step_count: 64,
            ..Default::default()
        });
        let on = scene.draw();
        assert!(!on.passes().contains(&"3d.gtao"));
        assert!(on.passes().contains(&"3d.csm"));
        assert!(on.passes().contains(&"3d.shadow_atlas"));
        assert!(on.passes().contains(&"3d.scene_color_mips"));
        let contacts = off
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .zip(on.pixels.as_chunks::<4>().0)
            .filter(|(a, b)| a[1] > b[1].saturating_add(8) && a[0].abs_diff(b[0]) <= 1)
            .count();
        let red_contacts = off
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .zip(on.pixels.as_chunks::<4>().0)
            .filter(|(a, b)| a[0] > b[0].saturating_add(4))
            .count();
        assert!(
            contacts > 40,
            "{msaa:?}: {contacts} contacts from the green caster"
        );
        assert_eq!(
            red_contacts, 0,
            "{msaa:?}: red non-caster must retain its contribution"
        );
        eprintln!(
            "SSCS {msaa:?}: {contacts} caster-shadow pixels, {red_contacts} non-caster-shadow pixels"
        );
        if msaa == MsaaSamples::X4 {
            off.save("sscs_off");
            on.save("sscs_on_msaa4_no_gtao");
        }
    }
}

pub(super) fn cornell(world: &mut World) {
    world.spawn(AmbientLight {
        intensity: 0.17,
        ..Default::default()
    });
    cuboid(
        world,
        Vec3::new(0.0, -0.09, 0.0),
        Vec3::new(6.8, 0.18, 5.2),
        neutral(),
    );
    cuboid(
        world,
        Vec3::new(0.0, 1.1, -2.0),
        Vec3::new(5.4, 2.2, 0.12),
        material(Material3dDescriptor {
            base_color: Color::rgb(0.55, 0.10, 0.05),
            emissive: Color::rgb(1.55, 0.22, 0.025).into(),
            roughness: 1.0,
            ..Default::default()
        }),
    );
    cuboid(
        world,
        Vec3::new(-2.45, 0.85, -0.65),
        Vec3::new(0.12, 1.7, 2.5),
        neutral(),
    );
    cuboid(
        world,
        Vec3::new(-0.8, 0.30, 0.35),
        Vec3::new(0.65, 0.6, 0.64),
        neutral(),
    );
}

pub(super) fn neutral() -> StandardMaterial {
    material(Material3dDescriptor {
        base_color: Color::rgb(0.68, 0.68, 0.68),
        roughness: 0.9,
        ..Default::default()
    })
}

pub(super) fn sun(world: &mut World, toward: Vec3, color: Color, shadows_enabled: bool) -> Entity {
    let transform = Transform::from_rotation(Quat::from_rotation_arc(Vec3::Z, toward.normalize()));
    world
        .spawn((
            DirectionalLight {
                color,
                intensity: 1.65,
                shadows_enabled,
            },
            transform,
            GlobalTransform::from_transform(transform),
        ))
        .id()
}

pub(super) fn contacts(world: &mut World) {
    world.insert_resource(ShadowConfig3d {
        cascade_resolution: 256,
        ..Default::default()
    });
    sun(
        world,
        Vec3::new(-0.3, 1.0, 0.3),
        Color::rgb(1.0, 0.0, 0.0),
        false,
    );
    sun(
        world,
        Vec3::new(0.7, 1.0, 0.2),
        Color::rgb(0.0, 1.0, 0.0),
        true,
    );
    world.spawn(AmbientLight {
        intensity: 0.11,
        ..Default::default()
    });
    cuboid(
        world,
        Vec3::new(0.0, -0.1, 0.0),
        Vec3::new(6.8, 0.2, 5.2),
        neutral(),
    );
    let small = cuboid(
        world,
        Vec3::new(0.15, 0.45, -0.1),
        Vec3::new(0.82, 0.52, 0.9),
        neutral(),
    );
    world.entity_mut(small).insert(NotShadowCaster);
    cuboid(
        world,
        Vec3::new(-1.75, 0.6, -1.0),
        Vec3::new(0.5, 1.2, 0.7),
        neutral(),
    );
    let transform = Transform::from_translation(Vec3::new(-2.0, 1.8, -1.6));
    world.spawn((
        PointLight {
            color: Color::rgb(0.0, 0.0, 1.0),
            intensity: 3.0,
            range: 3.0,
            shadows_enabled: true,
        },
        transform,
        GlobalTransform::from_transform(transform),
    ));
    cuboid(
        world,
        Vec3::new(1.9, 0.52, -0.85),
        Vec3::new(0.6, 1.04, 0.68),
        material(Material3dDescriptor {
            base_color: Color::rgb(0.75, 0.85, 0.96),
            transmission_factor: 0.9,
            roughness: 0.19,
            thickness_factor: 0.15,
            ..Default::default()
        }),
    );
}

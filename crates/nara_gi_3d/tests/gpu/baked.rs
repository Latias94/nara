use std::sync::Arc;

use nara_asset::{
    TextureRef,
    image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat},
};
use nara_core::{Color, EntityUuid, UVec3, Vec3};
use nara_gi_3d::{AmbientCubeGrid3d, DdgiVolume3d, GiDebugViewMode};
use nara_render_3d::{
    IrradianceProbe3d, IrradianceSh3d, Lightmap3d, LightmapAtlas3d, LightmapUvSet, Mesh3d,
    Projection3d, geometry,
};
use nara_render_data::LightmapPageLayout;
use nara_scene::{
    EntityIdentity, SceneInstanceId, SceneMember,
    authoring::{SceneDocument, SceneEntity},
    cook::cook_flattened_scene,
    cooked::{CookedRegistry, CookedScene},
    spatial::{GlobalTransform3d, Transform3d},
};

use super::{
    screen_space::{neutral, sun},
    support::{RenderTest, cuboid, looking_at},
};

fn facade() -> RenderTest {
    let mut scene = RenderTest::new(|_| {});
    scene.pose = looking_at(Vec3::new(0.0, 0.65, 5.5), Vec3::new(0.0, 0.65, 0.0));
    scene.projection = Projection3d::Orthographic {
        viewport_height: 3.25,
        near: 0.1,
        far: 32.0,
    };
    scene
}

#[test]
#[ignore = "requires a Vulkan WGPU adapter"]
fn disabled_probes_keep_an_indoor_floor_and_debug_colors_out_of_lit_frames() {
    let mut scene = facade();
    let center = Vec3::new(0., 0.65, 0.);
    cuboid(&mut scene.world, center, Vec3::splat(1.), neutral());
    scene.world.entity_mut(scene.camera).insert(DdgiVolume3d {
        enabled: false,
        ..Default::default()
    });
    let lit = scene.draw();
    let pixel = lit.at(center);
    assert!(pixel[0] > 0 && pixel[0] < 128, "{pixel:?}");
    scene
        .world
        .entity_mut(scene.camera)
        .insert(GiDebugViewMode::FallbackOnly);
    let missing = scene.draw();
    let amber = missing.at(center);
    assert!(amber[0] > amber[1] && amber[1] > amber[2], "{amber:?}");
    scene
        .world
        .entity_mut(scene.camera)
        .insert(GiDebugViewMode::Off);
    assert_eq!(scene.draw().at(center), pixel);
    lit.save_side_by_side(&missing, "indoor_fallback_and_debug_mask");
}

#[test]
#[ignore = "requires a Vulkan WGPU adapter"]
fn signed_lightmap_l1_uses_the_normal_map() {
    let mut scene = facade();
    let pages = [
        [0.34, 0.31, 0.27, 1.0],
        [0.42, -0.17, -0.30, 1.0],
        [0.0; 4],
        [0.0; 4],
    ];
    let atlas = Arc::new(
        LightmapAtlas3d::from_gi_pages(
            ImageExtent::new(4, 4),
            LightmapPageLayout {
                directional: true,
                shadowmask_lights: vec![],
            },
            pages.map(|texel| vec![texel; 16]).to_vec(),
        )
        .unwrap(),
    );
    for (x, normal) in [(-1.05, 229), (1.05, 26)] {
        let map = ImageAsset::new(
            ImageExtent::new(2, 2),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            [normal, 128, 204, 255].repeat(4),
        )
        .unwrap();
        let surface = neutral().with_normal_map(TextureRef::from(map)).unwrap();
        let receiver = cuboid(
            &mut scene.world,
            Vec3::new(x, 0.65, 0.0),
            Vec3::new(1.82, 1.85, 0.11),
            surface,
        );
        let mut lightmap = Lightmap3d::new(atlas.clone(), 0);
        lightmap.uv_set = LightmapUvSet::Uv0;
        scene.world.entity_mut(receiver).insert(lightmap);
    }
    let frame = scene.draw();
    let a = frame.at(Vec3::new(-1.05, 0.65, 0.056));
    let b = frame.at(Vec3::new(1.05, 0.65, 0.056));
    assert!(
        a[0].abs_diff(b[0]) > 70 && a[2].abs_diff(b[2]) > 60,
        "{a:?} vs {b:?}"
    );
    assert_eq!(a[0] > b[0], a[2] < b[2]);
    frame.save("l1_lightmap_normal_response");
}

#[test]
#[ignore = "requires a Vulkan WGPU adapter"]
fn mixed_shadowmask_affects_only_the_mapped_light_on_baked_receivers() {
    let mut scene = facade();
    let left = cuboid(
        &mut scene.world,
        Vec3::new(-1.05, 0.65, 0.0),
        Vec3::new(1.8, 1.75, 0.14),
        neutral(),
    );
    let right = cuboid(
        &mut scene.world,
        Vec3::new(1.05, 0.65, 0.0),
        Vec3::new(1.8, 1.75, 0.14),
        neutral(),
    );
    let red = "0193a100-1111-7000-8000-000000000001"
        .parse::<EntityUuid>()
        .unwrap();
    let green = "0193a100-1111-7000-8000-000000000002"
        .parse::<EntityUuid>()
        .unwrap();
    let fill = sun(
        &mut scene.world,
        Vec3::new(-0.1, 0.48, 1.0),
        Color::rgb(0.03, 0.48, 0.34),
        false,
    );
    scene.world.entity_mut(fill).insert(EntityIdentity(green));
    let key = sun(
        &mut scene.world,
        Vec3::new(0.5, 0.65, 1.0),
        Color::rgb(1.0, 0.04, 0.0),
        true,
    );
    scene.world.entity_mut(key).insert(EntityIdentity(red));
    let reference = scene.draw();
    let mut visibility = Vec::new();
    for y in 0..16i32 {
        for x in 0..16i32 {
            let masked = (x - 7).pow(2) + (y - 7).pow(2) < 30;
            visibility.push([if masked { 0.0 } else { 1.0 }, 1.0, 1.0, 1.0]);
        }
    }
    let atlas = LightmapAtlas3d::from_gi_pages(
        ImageExtent::new(16, 16),
        LightmapPageLayout {
            directional: false,
            shadowmask_lights: vec![red],
        },
        vec![vec![[0.0, 0.0, 0.0, 1.0]; 256], visibility],
    )
    .unwrap();
    let mut binding = Lightmap3d::new(atlas, 0);
    binding.uv_set = LightmapUvSet::Uv0;
    scene.world.entity_mut(left).insert(binding);
    // Keep the right receiver unbaked and update its transform through the ordinary mesh path.
    let transform = Transform3d::from_translation(Vec3::new(1.05, 0.65, 0.05));
    scene
        .world
        .entity_mut(right)
        .insert((transform, GlobalTransform3d::from_transform(transform)));
    let mask = scene.draw();
    let baked_center = Vec3::new(-1.05, 0.65, 0.071);
    let dynamic_center = Vec3::new(1.05, 0.65, 0.122);
    let a = reference.at(baked_center);
    let b = mask.at(baked_center);
    let unbaked = mask.at(dynamic_center);
    assert!(
        a[0] > b[0] + 40 && unbaked[0] > b[0] + 40,
        "{a:?} {b:?} {unbaked:?}"
    );
    assert!(
        a[1].abs_diff(b[1]) <= 8,
        "unmatched fill remains on the static receiver"
    );
    let open_baked = Vec3::new(-1.68, 0.2, 0.071);
    assert_eq!(mask.at(open_baked), reference.at(open_baked));
    let blocker = cuboid(
        &mut scene.world,
        Vec3::new(1.45, 1.17, 0.92),
        Vec3::new(0.48, 0.52, 0.28),
        neutral(),
    );
    let live = scene.draw();
    assert!(live.passes().contains(&"3d.csm"));
    let shadow = live.at(dynamic_center);
    assert!(
        unbaked[0] > shadow[0] + 40,
        "live direct {unbaked:?}, CSM {shadow:?}"
    );
    assert!(unbaked[1].abs_diff(shadow[1]) <= 8);
    assert_eq!(live.at(baked_center), b);
    assert!(scene.world.despawn(blocker));
    assert_eq!(scene.draw().at(dynamic_center), unbaked);
    live.save("mixed_shadowmask_dynamic");
}

#[test]
#[ignore = "requires a Vulkan WGPU adapter"]
fn mixed_shadowmask_does_not_shadow_another_instance_of_the_same_scene() {
    let mut scene = facade();
    let receiver_id = "0193a100-1111-7000-8000-000000000011".parse().unwrap();
    let light_id = "0193a100-1111-7000-8000-000000000012".parse().unwrap();
    let mut document = SceneDocument::new("0193a100-1111-7000-8000-000000000013".parse().unwrap());
    let mut key = SceneEntity::new(light_id, "Baked key");
    key.set(&nara_render_3d::DirectionalLight {
        intensity: 2.0,
        ..Default::default()
    })
    .unwrap();
    document
        .entities
        .extend([SceneEntity::new(receiver_id, "Receiver"), key]);
    let bytes = cook_flattened_scene(&document, &Default::default())
        .unwrap()
        .bytes;
    let cooked = CookedScene::parse(&bytes).unwrap();
    let mut registry = CookedRegistry::new();
    registry.register_builtins().unwrap();
    let atlas = LightmapAtlas3d::from_gi_pages(
        ImageExtent::new(4, 4),
        LightmapPageLayout {
            directional: false,
            shadowmask_lights: vec![light_id],
        },
        vec![vec![[0.0, 0.0, 0.0, 1.0]; 16]; 2],
    )
    .unwrap();
    let points = [-1.0, 1.0].map(|x| Vec3::new(x, 0.65, 0.1));
    let receivers = [Color::rgb(1.0, 0.0, 0.0), Color::rgb(0.0, 1.0, 0.0)]
        .into_iter()
        .zip(points)
        .enumerate()
        .map(|(i, (color, point))| {
            let entities = cooked.instantiate(&mut scene.world, &registry).unwrap();
            let member = SceneMember(SceneInstanceId::from_raw(i as u64 + 1));
            for &entity in entities.values() {
                scene.world.entity_mut(entity).insert(member);
            }
            let receiver = entities[&receiver_id];
            let transform = Transform3d::from_translation(point - Vec3::Z * 0.1);
            scene.world.entity_mut(receiver).insert((
                transform,
                GlobalTransform3d::from_transform(transform),
                Mesh3d::from_mesh(geometry::cuboid(Vec3::new(1.6, 1.7, 0.2)).unwrap()),
                neutral(),
            ));
            let light = entities[&light_id];
            scene
                .world
                .get_mut::<nara_render_3d::DirectionalLight>(light)
                .unwrap()
                .color = color;
            scene
                .world
                .entity_mut(light)
                .insert(GlobalTransform3d::IDENTITY);
            receiver
        })
        .collect::<Vec<_>>();
    let reference = scene.draw();
    let unmasked = points.map(|point| reference.at(point));
    for receiver in receivers {
        let mut map = Lightmap3d::new(atlas.clone(), 0);
        map.uv_set = LightmapUvSet::Uv0;
        scene.world.entity_mut(receiver).insert(map);
    }
    let frame = scene.draw();
    for (own, point) in points.into_iter().enumerate() {
        let other = 1 - own;
        let mask = frame.at(point);
        assert!(
            unmasked[own][own] > mask[own].saturating_add(40),
            "{:?} vs {mask:?}",
            unmasked[own]
        );
        assert!(
            unmasked[own][other] > 40 && unmasked[own][other].abs_diff(mask[other]) <= 2,
            "light from the other instance was shadowed: {:?} vs {mask:?}",
            unmasked[own]
        );
    }
    frame.save("mixed_shadowmask_instances");
}

#[test]
#[ignore = "requires a Vulkan WGPU adapter"]
fn ninth_irradiance_probe_lights_a_point_outside_the_first_eight_boxes() {
    let mut scene = facade();
    let point = Vec3::new(0.0, 0.65, 0.1);
    cuboid(
        &mut scene.world,
        point - Vec3::Z * 0.1,
        Vec3::new(2.0, 1.5, 0.2),
        neutral(),
    );
    let dark = scene.draw().at(point);
    let spawn = |scene: &mut RenderTest, probe, position| {
        let transform = Transform3d::from_translation(position);
        scene.world.spawn((
            probe,
            transform,
            GlobalTransform3d::from_transform(transform),
        ));
    };
    let mut covering = IrradianceProbe3d::new(
        Vec3::splat(0.45),
        IrradianceSh3d::from_constant(Color::rgb(0.1, 0.7, 0.2)),
    );
    covering.blend_distance = 0.0;
    spawn(&mut scene, covering, point);
    let expected = scene.draw().at(point);
    assert!(expected[1] > dark[1].saturating_add(40));
    for priority in 1..=8 {
        let mut decoy = IrradianceProbe3d::new(
            Vec3::new(2.0, 1.0, 0.1),
            IrradianceSh3d::from_constant(Color::rgb(1.0, 0.0, 0.0)),
        );
        decoy.priority = priority;
        spawn(&mut scene, decoy, point + Vec3::Z * 0.5);
    }
    assert_eq!(scene.draw().at(point), expected);
}

#[test]
#[ignore = "requires a Vulkan WGPU adapter"]
fn ambient_cube_grids_cover_separate_rooms_and_prefer_the_smallest_overlap() {
    let mut scene = facade();
    cuboid(
        &mut scene.world,
        Vec3::new(0.0, 0.65, 0.0),
        Vec3::new(4.3, 1.4, 0.2),
        neutral(),
    );
    for (left, right, rgb) in [
        (-2.3, -0.1, Vec3::X),
        (0.1, 2.3, Vec3::Z),
        (-0.9, -0.1, Vec3::Y),
    ] {
        let mut grid = AmbientCubeGrid3d {
            min: Vec3::new(left, -1.0, -1.0),
            max: Vec3::new(right, 2.0, 1.0),
            resolution: UVec3::ONE,
            ..Default::default()
        };
        grid.irradiance.0 = vec![AmbientCubeGrid3d::pack_irradiance(rgb * 0.6); 6];
        scene.world.spawn(grid);
    }
    let frame = scene.draw();
    for (x, channel) in [(-1.5, 0), (-0.5, 1), (1.5, 2)] {
        let pixel = frame.at(Vec3::new(x, 0.65, 0.1));
        assert!(
            pixel[channel] > 60 && (0..3).all(|i| i == channel || pixel[i] < 10),
            "{x}: {pixel:?}"
        );
    }
    frame.save("ambient_cube_rooms");
}

#[test]
#[ignore = "requires a Vulkan WGPU adapter"]
fn ambient_cube_interpolates_and_cluster_candidates_match_disjoint_probes() {
    let mut scene = facade();
    let mut grid = AmbientCubeGrid3d {
        min: Vec3::new(-2.2, -1.0, -1.0),
        max: Vec3::new(2.2, 2.0, 1.5),
        resolution: UVec3::new(2, 1, 1),
        ..Default::default()
    };
    grid.irradiance.0 = [Vec3::new(0.75, 0.15, 0.06), Vec3::new(0.045, 0.24, 0.86)]
        .into_iter()
        .flat_map(|color| {
            [0.7, 0.45, 1.0, 0.55, 0.9, 0.4]
                .map(|weight| AmbientCubeGrid3d::pack_irradiance(color * weight))
        })
        .collect();
    scene.world.spawn(grid);
    cuboid(
        &mut scene.world,
        Vec3::new(0.0, 0.45, -0.24),
        Vec3::new(4.25, 1.88, 0.24),
        neutral(),
    );
    let sphere = geometry::icosphere(0.66, 3).unwrap();
    let transform = Transform3d::from_translation(Vec3::new(0.0, 0.68, 0.65));
    scene.world.spawn((
        Mesh3d::from_mesh(sphere),
        neutral(),
        transform,
        GlobalTransform3d::from_transform(transform),
    ));
    let cube = scene.draw();
    let [left, mid, right] = [-1.8, 0.0, 1.8].map(|x| cube.at(Vec3::new(x, -0.27, -0.119)));
    assert!(
        left[0] > mid[0] && mid[0] > right[0] && left[2] < mid[2] && mid[2] < right[2],
        "{left:?} {mid:?} {right:?}"
    );
    cube.save("ambient_cube_grid");

    // Each sample is covered by exactly one probe among twelve entries. Rendering the
    // probes separately gives the same result as evaluating every probe's box weight.
    let mut probes = Vec::new();
    for row in 0..2 {
        for x in 0..6 {
            let center = Vec3::new(-1.87 + 0.74 * x as f32, -0.22 + row as f32 * 1.42, -0.05);
            let transform = Transform3d::from_translation(center);
            let mut probe = IrradianceProbe3d::new(
                Vec3::new(0.21, 0.17, 0.18),
                IrradianceSh3d::from_constant(Color::rgb(0.13, 0.8, 0.2 + x as f32 * 0.08)),
            );
            probe.blend_distance = 0.0;
            probes.push((
                center.with_z(-0.119),
                scene
                    .world
                    .spawn((
                        probe,
                        transform,
                        GlobalTransform3d::from_transform(transform),
                    ))
                    .id(),
            ));
        }
    }
    let clustered = scene.draw();
    for &(_, entity) in &probes {
        scene
            .world
            .get_mut::<IrradianceProbe3d>(entity)
            .unwrap()
            .enabled = false;
    }
    for (point, entity) in probes {
        scene
            .world
            .get_mut::<IrradianceProbe3d>(entity)
            .unwrap()
            .enabled = true;
        let one = scene.draw();
        assert_eq!(clustered.at(point), one.at(point), "probe at {point}");
        scene
            .world
            .get_mut::<IrradianceProbe3d>(entity)
            .unwrap()
            .enabled = false;
    }
}

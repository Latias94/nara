use super::{
    VolumetricFogFeature3d,
    tiles::{TileMask, build_masks, tile_count},
};
use nara_core::{Aabb3d, Mat4, Vec3};
use nara_render_3d::{EffectPsoView3d, RenderFeature3d};

fn recipe_frame(world: &mut nara_ecs::World) -> nara_render_core::RenderFramePacket {
    let camera = world.spawn_empty().id();
    let mapping = nara_render_3d::CameraProjection::Orthographic {
        zoom: 1.0,
        height: 32.0,
        near: 0.1,
        far: 80.0,
    }
    .view_mapping(
        Mat4::from_translation(Vec3::Z * 8.0),
        nara_render_core::ViewportRect::new(0, 0, 32, 32).unwrap(),
    )
    .unwrap();
    crate::gpu::test_frame(world, [(camera, mapping)])
}

#[test]
fn recipes_deduplicate_shared_and_attachment_independent_pipelines() {
    let mut world = nara_ecs::World::new();
    let noise = crate::gpu::volume_noise::WorldVolumeNoise::default();
    let mut fog = VolumetricFogFeature3d::with_noise(noise.clone());
    let mut clouds = crate::VolumetricCloudsFeature3d::with_noise(noise);
    world.spawn(crate::VolumetricFog3d::default());
    world.spawn(crate::VolumetricClouds3d::default());
    let frame = recipe_frame(&mut world);
    fog.extract(&world, &[&frame]);
    clouds.extract(&world, &[&frame]);
    let mut keys = Vec::new();
    for sample_count in [1, 4, 1] {
        let view = EffectPsoView3d {
            color_format: wgpu::TextureFormat::Rgba16Float,
            depth_format: Some(wgpu::TextureFormat::Depth32Float),
            sample_count,
        };
        fog.collect_pso_recipes(&view, &mut keys);
        clouds.collect_pso_recipes(&view, &mut keys);
    }
    assert_eq!(keys.len(), 12);
    let mut independent = crate::VolumetricCloudsFeature3d::default();
    let view = keys.last().unwrap().view;
    independent.extract(&world, &[&frame]);
    independent.collect_pso_recipes(&view, &mut keys);
    assert_eq!(keys.len(), 14); // both independent compute recipes survive
    assert_eq!(
        clouds.pso_shader_fingerprint(),
        independent.pso_shader_fingerprint()
    );
    assert_ne!(fog.pso_shader_fingerprint(), [0; 32]);
    assert_ne!(
        fog.pso_shader_fingerprint(),
        clouds.pso_shader_fingerprint()
    );
    assert_eq!(
        fog.pso_shader_fingerprint(),
        VolumetricFogFeature3d::default().pso_shader_fingerprint()
    );
}

#[test]
fn near_plane_eye_and_degenerate_projections_keep_all_xy_and_clear_unused_bits() {
    let grid = [128, 72, 64];
    assert_eq!(size_of::<TileMask>(), 8);
    assert_eq!(tile_count(grid), 2304);
    let mut masks = vec![TileMask::default(); tile_count(grid)];
    let clip = nara_render_3d::CameraProjection::Perspective {
        fov_y: 1.0,
        near: 0.1,
        far: None,
    }
    .projection_matrix(nara_render_core::ViewportRect::new(0, 0, 128, 72).unwrap())
    .unwrap();
    for (center, extent, projection) in [
        (Vec3::ZERO, 2.0, clip),
        (Vec3::new(0.05, 0.0, -0.11), 0.02, clip),
        (-Vec3::Z, 0.1, Mat4::ZERO),
    ] {
        let bounds = Aabb3d::from_center_half_extents(center, Vec3::splat(extent)).unwrap();
        for count in [64, 33, 32, 0] {
            build_masks(
                &mut masks,
                grid,
                projection,
                Vec3::NEG_Z,
                [0.1, 100.0, 1.0, 1000f32.ln()],
                std::iter::repeat_n(bounds, count),
            );
            let expected = ((1u128 << count) - 1) as u64;
            for mask in &masks[..16 * 9] {
                let [lo, hi]: [u32; 2] = bytemuck::cast(*mask);
                assert_eq!((u64::from(hi) << 32) | u64::from(lo), expected);
            }
        }
    }
}

#[test]
fn jittered_reverse_z_and_non_linear_slices_cover_all_samples() {
    let grid = [33, 19, 27];
    let mut masks = vec![TileMask::default(); tile_count(grid)];
    use nara_render_3d::CameraProjection;
    for camera in [
        CameraProjection::Perspective {
            fov_y: 1.1,
            near: 0.1,
            far: Some(100.0),
        },
        CameraProjection::Perspective {
            fov_y: 1.1,
            near: 0.1,
            far: None,
        },
        CameraProjection::Orthographic {
            zoom: 1.0,
            height: 4.0,
            near: 0.1,
            far: 100.0,
        },
    ] {
        let projection = camera
            .projection_matrix(nara_render_core::ViewportRect::new(0, 0, 140, 100).unwrap())
            .unwrap();
        let clip = Mat4::from_translation(Vec3::new(0.026, -0.048, 0.0)) * projection;
        for exponent in [0.5, 1.0, 2.0] {
            let range = [0.1, 100.0, exponent, 1000f32.ln()];
            for z in 0..grid[2] {
                let x = (z * 7) % grid[0];
                let y = (z * 3) % grid[1];
                let depth = range[0]
                    * (((z as f32 + 0.9) / grid[2] as f32).powf(exponent) * range[3]).exp();
                let p = clip * Vec3::new(0.0, 0.0, -depth).extend(1.0);
                let ndc = Vec3::new(
                    (2 * x + 1) as f32 / grid[0] as f32 - 1.0,
                    1.0 - (2 * y + 1) as f32 / grid[1] as f32,
                    p.z / p.w,
                );
                let point = clip.inverse().project_point3(ndc);
                let bounds = Aabb3d::from_center_half_extents(point, Vec3::splat(0.001)).unwrap();
                build_masks(
                    &mut masks,
                    grid,
                    clip,
                    Vec3::NEG_Z,
                    range,
                    std::iter::once(bounds),
                );
                let index = x / 8 + 5 * (y / 8 + 3 * (z / 4));
                assert_eq!(bytemuck::cast::<_, [u32; 2]>(masks[index as usize]), [1, 0]);
                assert!(
                    masks
                        .iter()
                        .any(|m| bytemuck::cast::<_, [u32; 2]>(*m) == [0, 0])
                );
            }
        }
    }
}

#[test]
fn narrow_depth_range_includes_slice_eleven_before_tile_boundary() {
    let (near, far) = (1000.0_f32, 1000.01_f32);
    let log = ((far - near) / near).ln_1p();
    let sample = near * (11.5 / 128.0 * log).exp();
    let front = near + 15.0 * (near.next_up() - near);
    assert!(sample >= front);
    assert!((front / near).ln() / log * 128.0 > 12.01);
    let grid = [8, 8, 128];
    let bounds = Aabb3d::new(Vec3::new(-1.0, -1.0, -far), Vec3::new(1.0, 1.0, -front)).unwrap();
    let mut masks = vec![TileMask::default(); tile_count(grid)];
    build_masks(
        &mut masks,
        grid,
        Mat4::IDENTITY,
        Vec3::NEG_Z,
        [near, far, 1.0, log],
        std::iter::once(bounds),
    );
    assert_eq!(bytemuck::cast::<_, [u32; 2]>(masks[11 / 4]), [1, 0]);
}

#[test]
fn world_recipes_require_active_media_and_match_linked_sources() {
    use crate::{VolumetricCloudsFeature3d, WaterFeature3d, shader::builtin::*};
    use nara_render_3d::EffectPsoOwnerId;
    use nara_scene::spatial::{GlobalTransform, InheritedVisibility};
    let mut world = nara_ecs::World::new();
    let mut fog = VolumetricFogFeature3d::default();
    let mut clouds = VolumetricCloudsFeature3d::default();
    let mut water = WaterFeature3d::default();
    let view = EffectPsoView3d {
        color_format: wgpu::TextureFormat::Rgba16Float,
        depth_format: Some(wgpu::TextureFormat::Depth32Float),
        sample_count: 1,
    };
    let frame = recipe_frame(&mut world);
    let mut collect = |world: &nara_ecs::World| {
        fog.extract(world, &[&frame]);
        clouds.extract(world, &[&frame]);
        water.extract(world, &[&frame]);
        let mut keys = vec![];
        fog.collect_pso_recipes(&view, &mut keys);
        clouds.collect_pso_recipes(&view, &mut keys);
        water.collect_pso_recipes(&view, &mut keys);
        keys
    };
    assert!(collect(&world).is_empty());
    world.spawn(crate::VolumetricFog3d {
        enabled: false,
        ..Default::default()
    });
    world.spawn((
        crate::VolumetricFog3d::default(),
        nara_render_data::RenderLayers::NONE,
    ));
    world.spawn((
        crate::FogVolume3d {
            half_extents: Vec3::ZERO,
            ..Default::default()
        },
        GlobalTransform::IDENTITY,
        InheritedVisibility::VISIBLE,
    ));
    world.spawn(crate::VolumetricClouds3d {
        coverage: 0.0,
        ..Default::default()
    });
    world.spawn((
        crate::Water3d::default(),
        GlobalTransform::IDENTITY,
        InheritedVisibility::HIDDEN,
    ));
    world.spawn((
        crate::Water3d {
            size: nara_core::Vec2::ZERO,
            ..Default::default()
        },
        GlobalTransform::IDENTITY,
        InheritedVisibility::VISIBLE,
    ));
    world.spawn(crate::River3d {
        hydrology_only: true,
        ..Default::default()
    });
    assert!(collect(&world).is_empty());
    world.spawn((
        crate::FogVolume3d::default(),
        GlobalTransform::IDENTITY,
        InheritedVisibility::VISIBLE,
    ));
    assert_eq!(collect(&world).len(), 5);
    world.spawn((
        crate::Water3d::default(),
        GlobalTransform::IDENTITY,
        InheritedVisibility::VISIBLE,
    ));
    let check_water = |keys: Vec<nara_render_3d::EffectPsoRecipeKey3d>, total, masks| {
        assert_eq!(keys.len(), total);
        let reactive = keys.iter().filter(|key| {
            key.owner == EffectPsoOwnerId("nara.world.water")
                && key.pass == nara_render_3d::EffectPsoPassKind::ReactiveMask
        });
        assert_eq!(reactive.clone().count(), masks);
        for key in reactive {
            assert_eq!(key.view.color_format, wgpu::TextureFormat::R8Unorm);
            assert_eq!(key.view.sample_count, 1);
        }
    };
    check_water(collect(&world), 8, 1);
    world.spawn(crate::River3d::default());
    check_water(collect(&world), 10, 2);
    let hook = crate::WaterSurfaceHook::from_wgsl(
        "fn water_surface(input: WaterSurfaceInput) -> vec3f { return input.base_color * 0.5; }",
    );
    assert!(hook.diagnostic().is_none());
    world.spawn((
        crate::Water3d::default(),
        GlobalTransform::IDENTITY,
        InheritedVisibility::VISIBLE,
        hook,
    ));
    check_water(collect(&world), 11, 2);
    assert_eq!(
        clouds.pso_shader_fingerprint(),
        EffectPsoOwnerId("nara.world.clouds").shader_fingerprint(&[CLOUDS_3D(), CLOUDS_NOISE_3D()])
    );
    assert_eq!(
        water.pso_shader_fingerprint(),
        EffectPsoOwnerId("nara.world.water").shader_fingerprint(&[
            WATER_3D(),
            WATER_CUSTOM(),
            WATER_REACTIVE(),
            FFT_OCEAN_3D()
        ])
    );
}

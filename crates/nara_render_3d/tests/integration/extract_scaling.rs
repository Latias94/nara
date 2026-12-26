use std::{sync::Arc, time::Instant};

use nara_core::{Color, Mat4, Quat, Vec2, Vec3};
use nara_ecs::{Schedule, World};
use nara_render_3d::{
    CameraProjection, Gpu3dPass, Mesh3d, StandardMaterial,
    clusters::{ClusterGrid, ClusterLists},
    geometry,
};
use nara_render_core::{
    Extent2d, ExtractedView, ExtractedViews, RenderFrameSourceGeneration, RenderImage2d,
    RenderImagePacket, RenderTarget, RenderViewId, ViewLoadOp, ViewportRect,
    build_image_render_frame_packet,
    gpu::{RenderViewPass, WgpuRenderError},
};
use nara_render_data_3d::{
    clusters::ClusterLists as SequentialClusterLists,
    view_geometry::{CameraGeometry3d, ViewJitter3d},
};
use nara_scene::spatial::{StaticTransform, Transform, propagate_spatial, register_spatial};

fn test_cluster_grid(projection: CameraProjection) -> ClusterGrid {
    let viewport = ViewportRect::new(0, 0, 1920, 1080).unwrap();
    let mapping = projection.view_mapping(Mat4::IDENTITY, viewport).unwrap();
    ClusterGrid::new(
        CameraGeometry3d::new(mapping).unwrap(),
        viewport,
        ViewJitter3d::default(),
    )
}

#[test]
fn extract_scaling_clusters_parallel_matches_sequential_byte_for_byte_at_scale() {
    for projection in [
        CameraProjection::default(),
        CameraProjection::Orthographic {
            zoom: 1.0,
            height: 24.0,
            near: 0.1,
            far: 200.0,
        },
    ] {
        let grid = test_cluster_grid(projection);
        let mut parallel = ClusterLists::default();
        let mut sequential = SequentialClusterLists::default();

        for (light_count, probe_count, dense) in [
            (32usize, 16usize, false),
            (128, 32, false),
            (256, 48, true),
            (512, 64, false),
            (1_024, 64, true),
        ] {
            let light_spheres: Vec<(Vec3, f32)> = (0..light_count)
                .map(|i| {
                    let x = ((i % 23) as f32 - 11.0) * 1.35;
                    let y = (((i / 23) % 13) as f32 - 6.0) * 1.1;
                    let z = -1.25 - (i as f32) * 0.15;
                    let radius = if dense || i % 9 == 0 { 22.0 } else { 2.25 };
                    (Vec3::new(x, y, z), radius)
                })
                .collect();
            let probe_spheres: Vec<(Vec3, f32)> = (0..probe_count)
                .map(|i| {
                    let x = ((i % 11) as f32 - 5.0) * 2.1;
                    let y = ((i / 11) as f32 - 2.0) * 1.8;
                    let z = -2.0 - (i as f32) * 1.25;
                    let radius = if dense { 16.0 } else { 4.0 };
                    (Vec3::new(x, y, z), radius)
                })
                .collect();

            let t_seq = Instant::now();
            let (seq_words, seq_probe_offset) = sequential
                .pack_view(
                    Some(grid.assign(1, light_spheres.iter().copied())),
                    Some(grid.assign(0, probe_spheres.iter().copied())),
                    128 << 20,
                )
                .unwrap();
            let seq_elapsed = t_seq.elapsed();

            let t_par = Instant::now();
            let (par_words, par_probe_offset) = parallel
                .pack_view(
                    Some(grid.assign(1, light_spheres.iter().copied())),
                    Some(grid.assign(0, probe_spheres.iter().copied())),
                    128 << 20,
                )
                .unwrap();
            let par_elapsed = t_par.elapsed();

            assert_eq!(
                par_probe_offset, seq_probe_offset,
                "probe_offset mismatch at {light_count} lights / {probe_count} probes"
            );
            assert_eq!(
                bytemuck::cast_slice::<u32, u8>(par_words),
                bytemuck::cast_slice::<u32, u8>(seq_words),
                "cluster word bytes mismatch at {light_count} lights / {probe_count} probes"
            );
            let word_count = par_words.len();

            // Exact capacity limit checks for combined light + probe view packing.
            let exact_bytes = std::mem::size_of_val(seq_words) as u64;
            assert!(matches!(
                parallel.pack_view(
                    Some(grid.assign(1, light_spheres.iter().copied())),
                    Some(grid.assign(0, probe_spheres.iter().copied())),
                    exact_bytes - 1,
                ),
                Err(WgpuRenderError::Capacity("3D cluster lists"))
            ));
            let (bound_words, bound_offset) = parallel
                .pack_view(
                    Some(grid.assign(1, light_spheres.iter().copied())),
                    Some(grid.assign(0, probe_spheres.iter().copied())),
                    exact_bytes,
                )
                .unwrap();
            assert_eq!(bound_offset, seq_probe_offset);
            assert_eq!(bound_words, seq_words);

            // Standalone pack() parity as well.
            let seq_only = sequential
                .pack(grid.assign(1, light_spheres.iter().copied()), 128 << 20)
                .unwrap();
            let par_only = parallel
                .pack(grid.assign(1, light_spheres.iter().copied()), 128 << 20)
                .unwrap();
            assert_eq!(par_only, seq_only);

            if light_count >= 512 {
                eprintln!(
                    "extract_scaling clusters(lights={light_count}, probes={probe_count}, dense={dense}): seq={seq_elapsed:?} par={par_elapsed:?} words={word_count}",
                );
            }
        }
    }
}

#[test]
fn extract_scaling_headless_pass_handles_4096_mixed_draws_across_frames() {
    const TOTAL_MESHES: usize = 4_096;
    const STATIC_MESHES: usize = 2_048;

    let mut world = World::new();
    register_spatial(&mut world);
    let mut spatial = Schedule::default();
    spatial.add_systems(propagate_spatial);

    let mesh_quad = geometry::quad(Vec2::splat(1.0)).unwrap();
    let mesh_box = geometry::cuboid(Vec3::splat(0.8)).unwrap();
    let mat_alt = Arc::new(
        nara_render_3d::Material3dAsset::new(nara_render_3d::Material3dDescriptor {
            base_color: Color::rgb(0.2, 0.8, 0.5),
            ..Default::default()
        })
        .unwrap(),
    );

    let mut dynamic_entities = Vec::with_capacity(TOTAL_MESHES - STATIC_MESHES);
    for i in 0..TOTAL_MESHES {
        let x = if i % 6 == 0 {
            300.0 + (i % 16) as f32 // off-screen shadow caster
        } else {
            ((i % 64) as f32 - 32.0) * 1.4
        };
        let y = (((i / 64) % 32) as f32 - 16.0) * 1.1;
        let z = -5.0 - ((i % 32) as f32) * 1.8;
        let t = Transform::from_xyz(x, y, z)
            .with_rotation(Quat::from_rotation_y((i as f32) * 0.02))
            .with_scale(if i % 19 == 0 {
                Vec3::new(-1.0, 1.0, 1.0)
            } else {
                Vec3::ONE
            });
        let mesh = if i % 2 == 0 {
            Arc::clone(&mesh_quad)
        } else {
            Arc::clone(&mesh_box)
        };
        if i < STATIC_MESHES {
            world.spawn((StaticTransform, Mesh3d::from_mesh(mesh), t));
        } else {
            let entity = if i % 4 == 0 {
                world
                    .spawn((
                        Mesh3d::from_mesh(mesh),
                        StandardMaterial::from_asset(Arc::clone(&mat_alt)),
                        t,
                    ))
                    .id()
            } else {
                world.spawn((Mesh3d::from_mesh(mesh), t)).id()
            };
            dynamic_entities.push(entity);
        }
    }
    spatial.run(&mut world);

    let extent = Extent2d::new(1280, 720).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let mut views = ExtractedViews::default();
    views.push(ExtractedView {
        view_layers: nara_render_core::RenderLayerMask::DEFAULT,
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity: world.spawn_empty().id(),
        target: RenderTarget::Image(image.image()),
        order: 0,
        viewport,
        mapping: CameraProjection::default()
            .view_mapping(Mat4::IDENTITY, viewport)
            .unwrap()
            .into(),
        load: ViewLoadOp::Clear(Color::BLACK),
    });

    let mut pass = Gpu3dPass::default();
    let run_extract = |pass: &mut Gpu3dPass, world: &World, frame_idx: u64| {
        let packet = build_image_render_frame_packet(generation, frame_idx, &views, image)
            .unwrap()
            .unwrap();
        let t0 = Instant::now();
        pass.begin_frame_extraction(world, &[&packet], true);
        pass.begin_frame(world, &[&packet]);
        pass.extract(world, &packet, &|_, _| false);
        pass.finish_frame_extraction(true);
        t0.elapsed()
    };

    // Frame 1: Cold extraction + batching of all 4,096 meshes.
    let cold = run_extract(&mut pass, &world, 1);

    // Frame 2: Idle steady state (zero moved transforms).
    let idle = run_extract(&mut pass, &world, 2);

    // Frame 3: Move 1,024 dynamic meshes and despawn 64 meshes.
    for &entity in dynamic_entities.iter().take(1_024) {
        world.get_mut::<Transform>(entity).unwrap().translation.x += 2.25;
    }
    for &entity in dynamic_entities.iter().skip(1_024).take(64) {
        world.despawn(entity);
    }
    spatial.run(&mut world);
    let dirty = run_extract(&mut pass, &world, 3);

    eprintln!(
        "extract_scaling headless Gpu3dPass(4096 meshes): cold={cold:?} idle={idle:?} dirty_1024+despawn_64={dirty:?}"
    );
}

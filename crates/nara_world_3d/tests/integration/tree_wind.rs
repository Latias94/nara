use nara_app::VirtualTime;
use nara_asset::{
    AssetServer, Assets,
    image::ImageAsset,
    model::{Material3dAsset, Material3dDescriptor, MeshAsset, MeshAttributes, ShadingModel3d},
};
use nara_core::{Color, Vec2, Vec3};
use nara_ecs::World;
use nara_render_3d::{
    AmbientLight, Camera, CameraProjection, DirectionalLight, Gpu3dPass, Mesh3d, MsaaSamples,
    NotShadowCaster, ShadowConfig3d, StandardMaterial,
};
use nara_render_core::{
    Extent2d, ExtractedView, ExtractedViews, PostProcessMode, RenderFrameSourceGeneration,
    RenderImage2d, RenderImagePacket, RenderTarget, RenderViewId, ViewportRect,
    build_image_render_frame_packet,
    gpu::{GpuContext, RenderInput, Renderer, readback_rgba8},
};
use nara_render_host::write_rgba8_png;
use nara_scene::WorldWind3d;
use nara_scene::spatial::{GlobalTransform, Transform};
use nara_world_3d::{ProceduralTree3d, TreeParams, TreeSpecies3d};
use std::sync::Arc;
use std::time::Duration;

#[test]
#[ignore = "requires a native WGPU adapter"]
fn procedural_tree_sway_and_cascade_shadow_survive_large_world_coordinates() {
    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .unwrap();
    println!(
        "{} {:?}",
        gpu.adapter().get_info().name,
        gpu.adapter().get_info().backend
    );
    let extent = Extent2d::new(512, 384).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let tree = ProceduralTree3d::generate(&TreeParams {
        height: 6.4,
        branch_levels: 2,
        branch_count: 10,
        ..TreeParams::from_species(TreeSpecies3d::Oak, 42)
    })
    .unwrap();
    let wind_hook = tree.wind_sway_material().unwrap();
    let mut renderer = Renderer::new(gpu.clone());
    renderer
        .passes_mut()
        .register_view_pass(
            nara_render_core::ViewPipelineId::RENDER_3D,
            Gpu3dPass::default(),
        )
        .unwrap();
    let results = [0.0, 50_000_000.0].map(|x| {
        let origin = Vec3::X * x;
        let mut world = World::new();
        world.insert_resource(VirtualTime::default());
        world.spawn(WorldWind3d {
            direction: Vec2::X,
            speed: 4.0,
            gust_frequency: 0.5,
            gust_strength: 0.5,
            noise_scale: 40.0,
            turbulence: 0.2,
        });
        world.insert_resource(ShadowConfig3d {
            shadow_distance: 48.0,
            cascade_resolution: 1024,
            normal_bias: 0.0,
            ..Default::default()
        });
        let mut server = AssetServer::default();
        let mut meshes = Assets::<MeshAsset>::default();
        let mut images = Assets::<ImageAsset>::default();
        tree.register_lod_assets(&mut server, &mut meshes, &mut images)
            .unwrap();
        world.insert_resource(server);
        world.insert_resource(meshes);
        world.insert_resource(images);
        world.spawn(AmbientLight {
            color: Color::WHITE,
            intensity: 0.4,
        });
        world.spawn((
            DirectionalLight {
                intensity: 2.5,
                shadows_enabled: true,
                ..Default::default()
            },
            GlobalTransform::from_transform(
                Transform::from_looking_to(Vec3::ZERO, Vec3::new(0.25, -1.0, 0.5), Vec3::Y)
                    .unwrap(),
            ),
        ));
        let pose = GlobalTransform::from_transform(Transform::from_translation(origin));
        let sway = tree.wind_sway_instance(0.0, 1.45, 0.0);
        let canopy_material = Material3dAsset::new(Material3dDescriptor {
            shading_model: ShadingModel3d::Unlit,
            ..tree.canopy_material_asset().descriptor().clone()
        })
        .unwrap();
        let canopy_material = StandardMaterial::from_asset(Arc::new(canopy_material));
        let entities = [
            world
                .spawn((
                    Mesh3d::from_mesh(tree.bark()[0].clone()),
                    tree.bark_material(),
                    wind_hook.clone(),
                    sway,
                    pose,
                ))
                .id(),
            world
                .spawn((
                    Mesh3d::from_mesh(tree.canopy()[0].clone()),
                    canopy_material,
                    wind_hook.clone(),
                    sway,
                    pose,
                ))
                .id(),
        ];
        let ground = MeshAsset::new(
            vec![
                Vec3::new(-16.0, 0.0, -16.0),
                Vec3::new(-16.0, 0.0, 16.0),
                Vec3::new(16.0, 0.0, 16.0),
                Vec3::new(16.0, 0.0, -16.0),
            ],
            vec![0, 1, 2, 0, 2, 3],
            MeshAttributes {
                normals: Some(vec![Vec3::Y; 4]),
                ..Default::default()
            },
        )
        .unwrap();
        world.spawn((
            Mesh3d::from_mesh(Arc::new(ground)),
            StandardMaterial::from_color(Color::rgb(0.27, 0.27, 0.27)),
            pose,
            NotShadowCaster,
        ));
        let camera = world
            .spawn(Camera {
                pipeline: nara_render_data::CameraPipeline::Pbr3d(
                    nara_render_data::Pbr3dCameraConfig {
                        msaa: MsaaSamples::Off,
                        ..Default::default()
                    },
                ),

                ..Camera::pbr_3d()
            })
            .id();
        let camera_pose = Transform::from_translation(origin + Vec3::new(0.0, 8.0, 16.0))
            .try_looking_at(origin + Vec3::new(0.0, 2.8, 0.0), Vec3::Y)
            .unwrap();
        let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent)
            .unwrap()
            .with_post_process_mode(PostProcessMode::Disabled);
        let view = ExtractedView::from_camera(
            RenderViewId::try_acquire().unwrap(),
            camera,
            nara_render_core::RenderLayerMask::DEFAULT,
            RenderTarget::Image(image.image()),
            viewport,
            CameraProjection::Orthographic {
                zoom: 1.0,
                height: 10.5,
                near: 0.1,
                far: 100.0,
            }
            .view_mapping(camera_pose.affine().into(), viewport)
            .unwrap(),
            0,
            Some(Color::BLACK),
        );
        let mut views = ExtractedViews::default();
        views.push(view);
        let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
        let mut frame = 0;
        let mut render = |world: &World| {
            let packet = build_image_render_frame_packet(generation, frame, &views, image)
                .unwrap()
                .unwrap();
            frame += 1;
            let (output, _) = renderer
                .render_to_image(world, &RenderInput::capture(world, packet))
                .unwrap();
            let bytes = readback_rgba8(&gpu, output.native_texture().unwrap()).unwrap();
            renderer.check_errors().unwrap();
            bytes
        };
        [0.0, 0.10, 0.20, 0.30].map(|time| {
            world.resource_mut::<VirtualTime>().elapsed = Duration::from_secs_f32(time);
            let moved = render(&world);
            for entity in entities {
                world.entity_mut(entity).insert(NotShadowCaster);
            }
            let clear = render(&world);
            for entity in entities {
                world.entity_mut(entity).remove::<NotShadowCaster>();
            }
            let mut canopy_x = 0.0;
            let mut shadow_x = 0.0;
            let mut leaves = 0;
            let mut shadows = 0;
            for (i, (pixel, reference)) in moved
                .as_chunks::<4>()
                .0
                .iter()
                .zip(clear.as_chunks::<4>().0.iter())
                .enumerate()
            {
                let x = (i % extent.width as usize) as f32;
                if pixel[1] > pixel[0].saturating_add(12) && pixel[1] > pixel[2].saturating_add(12)
                {
                    canopy_x += x;
                    leaves += 1;
                }
                if reference[0].abs_diff(reference[1]) <= 2
                    && reference[1].abs_diff(reference[2]) <= 2
                    && reference[0] > 100
                    && reference[0] > pixel[0].saturating_add(32)
                {
                    shadow_x += x;
                    shadows += 1;
                }
            }
            assert!(
                leaves > 1000 && shadows > 500,
                "{x}: {leaves} leaves, {shadows} shadow pixels"
            );
            if let Some(directory) = std::env::var_os("NARA_TEST_READBACK_DIR") {
                let path =
                    std::path::PathBuf::from(directory).join(format!("tree-wind-{x}-{time}.png"));
                write_rgba8_png(path, extent.width, extent.height, &moved).unwrap();
            }
            [canopy_x / leaves as f32, shadow_x / shadows as f32]
        })
    });
    println!("Canopy / CSM shadow center at local and 5e7 m origins: {results:?}");
    for origin in results {
        for pair in origin.windows(2) {
            assert!(pair[1][0] - pair[0][0] > 0.75, "canopy stalled: {origin:?}");
            assert!(
                pair[1][1] - pair[0][1] > 0.25,
                "CSM shadow stalled: {origin:?}"
            );
        }
    }
    for (local, distant) in results[0].into_iter().zip(results[1]) {
        assert!(
            (local[0] - distant[0]).abs() < 1.0,
            "canopy drifted: {results:?}"
        );
        assert!(
            (local[1] - distant[1]).abs() < 3.0,
            "CSM shadow drifted: {results:?}"
        );
    }
}

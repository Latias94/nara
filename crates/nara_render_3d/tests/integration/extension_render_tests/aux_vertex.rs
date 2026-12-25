use nara_asset::model::{AuxVertexStream3d, MeshAuxVertex};
use nara_geometry_gen::MeshBuilder3d;
use nara_render_3d::{Material3dOptions, MaterialLayoutTier, MotionVectors3d, ShaderMaterial3d};
use nara_render_core::gpu::mesh_asset::AuxVertex;

use super::*;

#[test]
#[ignore = "requires a native WGPU adapter"]
fn custom_material_displaces_aux_vertices_and_keeps_plain_meshes_unchanged() {
    let gpu = request_gpu();
    let image = image_target(96, 96).with_post_process_mode(PostProcessMode::Disabled);
    let extent = image.extent();
    let readback = ImageReadback::new(&gpu, extent);
    let mut world = scene_world();
    let camera = world
        .spawn((
            Camera::pbr_3d(),
            HdrSettings::linear(),
            MotionVectors3d::default(),
        ))
        .id();
    let base = quad(Vec2::splat(0.15));
    let mesh = MeshBuilder3d::from_mesh(base.0.inline_asset().unwrap())
        .unwrap()
        .build()
        .unwrap();
    let aux: AuxVertexStream3d = vec![
        MeshAuxVertex {
            geo_normal: [0.0, 0.0, 1.0],
            thickness: 0.5,
            wind_bend_weight: 0.5,
            cluster_id: 0x8000_0001,
            ..Default::default()
        };
        mesh.positions().len()
    ];
    let aux_bytes = aux.len() as u64 * AuxVertex::LAYOUT.array_stride;
    let augmented = mesh.clone().with_aux(Some(aux)).unwrap();
    let entity = world
        .spawn((
            Mesh3d::from_mesh(Arc::new(mesh)),
            Transform::from_translation(Vec3::NEG_Z * 3.0),
            unlit(Color::WHITE, AlphaMode::Opaque),
        ))
        .id();
    propagate_scene(&mut world);
    let packet = single_target(image, [full_view(image, camera, Mat4::IDENTITY)]);
    let render = |world: &World| {
        // Start from an empty mesh cache for every sample and account for the first upload.
        let mut renderer = renderer(&gpu, Gpu3dPass::default());
        let input = RenderInput::capture(world, packet.clone());
        let (output, report) = renderer.render_to_image(world, &input).unwrap();
        assert!(
            report
                .pass_ids(packet.target())
                .contains(&PassId(Render3dShared::VELOCITY_LABEL))
        );
        let pixels = readback.read(&gpu, &output);
        renderer.check_errors().unwrap();
        (pixels, report.work)
    };
    let (stock, _) = render(&world);
    let hook = ShaderMaterial3d::from_wgsl_with_options(
        r"
        fn vertex_displace(input: VertexDisplaceInput) -> VertexDisplacement {
            let enabled = input.aux_cluster_flags.x == 0x80000001u;
            let offset = vec3f(input.aux_motion_accumulation.x,
                input.aux_normal_thickness.w - 1.0, 0.0);
            let default_valid = all(input.aux_normal_thickness.xyz == input.local_normal)
                && all(input.aux_cluster_flags == vec2u(0u));
            return VertexDisplacement(select(vec3f(-2.0, 0.0, 0.0), offset,
                enabled || default_valid), input.world_normal, input.world_tangent);
        }
        ",
        Material3dOptions {
            tier: MaterialLayoutTier::UnlitCustom,
            vertex_bounds_padding: 1.0,
            ..Default::default()
        },
    )
    .unwrap();
    world.entity_mut(entity).insert(hook);
    let (plain, plain_work) = render(&world);
    assert_eq!(plain, stock);
    assert_eq!(raster_pixel(&plain, extent, 48, 48), [255; 4]);

    world
        .entity_mut(entity)
        .insert(Mesh3d::from_mesh(Arc::new(augmented)));
    let (displaced, aux_work) = render(&world);
    assert_eq!(raster_pixel(&displaced, extent, 48, 48), [0, 0, 0, 255]);
    assert_eq!(raster_pixel(&displaced, extent, 72, 72), [255; 4]);
    assert_eq!(
        aux_work.created_buffer_calls,
        plain_work.created_buffer_calls + 1
    );
    assert_eq!(
        aux_work.total_uploaded_bytes,
        plain_work.total_uploaded_bytes + aux_bytes
    );
    common::capture_pixels("custom-aux-vertex", MsaaSamples::Off, extent, &displaced);
}

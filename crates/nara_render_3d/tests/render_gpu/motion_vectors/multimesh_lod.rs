use nara_render_3d::{GpuDrivenConfig, GpuDrivenMode, MultiMeshLod3d, SsrSettings};

use super::*;

#[test]
#[ignore = "requires native Vulkan WGPU"]
fn multimesh_lod_motion_vectors_and_shading_normals_match_depth() {
    let mut fixture = Fixture::new();
    fixture.observations.borrow_mut().capture_normals = true;
    let camera = fixture.camera(MsaaSamples::Off, ORTHO, Transform::IDENTITY);
    let world = fixture.world();
    world.insert_resource(GpuDrivenConfig::new(GpuDrivenMode::Indirect));
    world.entity_mut(camera).insert(SsrSettings::default());
    let mesh = |width, z, normal| {
        let quad = geometry::quad(Vec2::new(width, 0.8)).unwrap();
        Arc::new(
            MeshAsset::from_streams(
                quad.positions()
                    .iter()
                    .map(|position| *position + Vec3::Z * z)
                    .collect(),
                quad.indices().clone(),
                MeshAttributes {
                    normals: Some(vec![normal; 4]),
                    ..quad.attributes().clone()
                },
                quad.topology(),
                Vec::new(),
            )
            .unwrap(),
        )
    };
    let normal_lod1 = Vec3::new(0.6, 0.0, 0.8);
    let normal_lod2 = Vec3::new(-0.8, 0.0, 0.6);
    let positions = [Vec3::new(-1.1, 0.0, -16.0), Vec3::new(0.9, 0.0, -36.0)];
    let instance = |position| MultiMesh3dInstance {
        transform: Affine3A::from_translation(position),
        ..Default::default()
    };
    let mut multi = MultiMesh3d::from_mesh(
        mesh(1.4, 0.0, Vec3::Z),
        MultiMesh3dInstances::new(positions.map(instance).to_vec()).unwrap(),
    );
    multi.lods = [(10.0, 0.9, 0.4, normal_lod1), (25.0, 0.6, 0.8, normal_lod2)]
        .into_iter()
        .map(|(min_distance, width, z, normal)| MultiMeshLod3d {
            material: None,
            mesh: nara_asset::AssetSlot::inline(mesh(width, z, normal)),
            min_distance,
            max_screen_fraction: None,
        })
        .collect();
    let entity = world.spawn((multi, StandardMaterial::default())).id();
    let mut harness = fixture.start();
    harness.frame();
    let shifted = [positions[0] + 0.2 * Vec3::X, positions[1] - 0.3 * Vec3::Y];
    harness.change(|world| {
        world
            .get_mut::<MultiMesh3d>(entity)
            .unwrap()
            .instances
            .set_range(0, &shifted.map(instance))
            .unwrap();
    });
    harness.frame();
    let view = harness.observe(camera).view;
    let mapping = view.mapping_3d().unwrap();
    let target = harness.target();
    let stats = harness
        .runner
        .renderer_mut()
        .passes_mut()
        .view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
        .unwrap()
        .gpu_driven_stats(target.logical_id(), view.id)
        .unwrap();
    assert_eq!(stats.active_mode, GpuDrivenMode::Indirect);
    assert_eq!(stats.eligible_indirect_draws, 3);
    let pixels = harness.readback();
    pixels.capture("multimesh-lod-motion", MsaaSamples::Off);
    let normals = pixels.normal.unwrap();
    let mut coverage = [0; 2];
    for (index, depth) in pixels
        .depth
        .into_iter()
        .enumerate()
        .filter(|(_, depth)| *depth > 0.0)
    {
        let side = usize::from(index % EXTENT.width as usize >= EXTENT.width as usize / 2);
        let position = shifted[side] + Vec3::Z * [0.4, 0.8][side];
        let clip = mapping.world_to_clip_matrix() * position.extend(1.0);
        assert!(
            (depth - clip.z / clip.w).abs() < 1e-5,
            "LOD {side} at {index}"
        );
        assert_velocity(
            pixels.velocity[index],
            projected(mapping, shifted[side]) - projected(mapping, positions[side]),
            view.viewport,
        );
        let delta = projected(mapping, shifted[side]) - projected(mapping, positions[side]);
        assert_half(pixels.velocity[index].x, delta.x);
        assert_half(pixels.velocity[index].y, delta.y);
        let [x, y, z, valid] = normals[index];
        assert_eq!(valid, 1.0);
        let expected = [normal_lod1, normal_lod2][side];
        for (actual, component) in [x, y, z].into_iter().zip(expected.to_array()) {
            assert_half(actual, component);
        }
        coverage[side] += 1;
    }
    assert!(
        coverage.into_iter().all(|count| count > 100),
        "{coverage:?}"
    );
    harness.runner.renderer_mut().check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn octahedral_orbit_keeps_masked_depth_color_normals_and_velocity_in_lockstep() {
    use nara_asset::{
        AssetProductRef, AssetServer, Assets, TextureRef,
        image::SamplerDescriptor,
        model::{
            AlphaMode, CustomShaderBinding3d, CustomShaderTexture3d, Material3dAsset,
            Material3dDescriptor,
        },
    };
    use nara_pbr_shader::{
        OctahedralImpostorParameters, Shader3dAsset, builtin_octahedral_impostor_material,
    };
    use nara_render_data_3d::impostor::{
        ImpostorSubMesh, OctahedralImpostorBakeConfig, OctahedralImpostorFrameMode,
        bake_octahedral_impostor, build_impostor_billboard_mesh,
    };
    let mut fixture = Fixture::new();
    fixture.observations.borrow_mut().capture_color = true;
    fixture.observations.borrow_mut().capture_reflectance = true;
    fixture.observations.borrow_mut().capture_normals = true;
    let pose = |yaw: f32| {
        let rotation = Quat::from_rotation_y(yaw);
        Transform::from_translation(rotation * Vec3::Z * 5.)
            .try_looking_at(Vec3::ZERO, Vec3::Y)
            .unwrap()
    };
    let camera = fixture.camera(MsaaSamples::Off, PERSPECTIVE, pose(0.));
    let world = fixture.world();
    world.insert_resource(GpuDrivenConfig::new(GpuDrivenMode::Indirect));
    world.entity_mut(camera).insert(SsrSettings::default());
    let mesh = geometry::cuboid(Vec3::new(1.8, 1.7, 1.)).unwrap();
    let config = OctahedralImpostorBakeConfig {
        grid_size: 5,
        cell_size: 64,
        gutter_px: 2,
        mode: OctahedralImpostorFrameMode::FullOctahedron,
    };
    let atlas = bake_octahedral_impostor(config, &[ImpostorSubMesh::new(&mesh)]).unwrap();
    let quad = build_impostor_billboard_mesh(&atlas.manifest).unwrap();
    let shader = AssetProductRef::from_bytes([21; 32]).unwrap();
    let handle = world
        .resource_mut::<AssetServer>()
        .reserve_product::<Shader3dAsset>(shader)
        .unwrap();
    world
        .get_resource_or_init::<Assets<Shader3dAsset>>()
        .insert(handle, builtin_octahedral_impostor_material().unwrap());
    let material = Material3dAsset::new(Material3dDescriptor {
        alpha_mode: AlphaMode::Mask { cutoff: 0.5 },
        double_sided: true,
        emissive: nara_core::LinearRgb::new(1., 0., 0.),
        custom_shader: Some(Box::new(CustomShaderBinding3d {
            shader,
            interface_digest: None,
            parameters: OctahedralImpostorParameters {
                grid_size: config.grid_size,
                cell_size: config.cell_size,
                gutter_px: config.gutter_px,
                full_sphere: true,
            }
            .parameters(),
            textures: [atlas.base_color_alpha, atlas.normal_depth_roughness]
                .into_iter()
                .enumerate()
                .map(|(slot, image)| CustomShaderTexture3d {
                    slot: slot as u32,
                    texture: TextureRef::inline(image),
                    sampler: SamplerDescriptor::LINEAR_CLAMP,
                })
                .collect(),
        })),
        ..Default::default()
    })
    .unwrap();
    let multi = MultiMesh3d::from_mesh(
        mesh,
        MultiMesh3dInstances::new(vec![MultiMesh3dInstance::default()]).unwrap(),
    )
    .with_lods([MultiMeshLod3d {
        mesh: quad.0,
        material: Some(Arc::new(material).into()),
        min_distance: 2.,
        max_screen_fraction: None,
    }]);
    world.spawn((multi, StandardMaterial::default()));
    let mut harness = fixture.start();
    for _ in 0..4 {
        harness.frame();
    }
    for yaw in [0.6, 1.3, 2.4] {
        harness.change(|world| {
            *world.get_mut::<Transform>(camera).unwrap() = pose(yaw);
        });
        harness.frame();
        let pixels = harness.readback();
        let color = pixels.color.unwrap();
        let normal = pixels.normal.unwrap();
        let reflectance = pixels.reflectance.unwrap();
        let mut count = 0;
        for (i, depth) in pixels.depth.into_iter().enumerate() {
            let visible = depth > 0.;
            assert_eq!(
                color[i][0] > color[i][1] + 0.25,
                visible,
                "color at {i} yaw {yaw}: {:?} normal {:?} depth {depth}",
                color[i],
                normal[i]
            );
            assert_eq!(normal[i][3] > 0.5, visible, "normal at {i} yaw {yaw}");
            let [x, y, z, _] = reflectance[i];
            assert_eq!(
                x * x + y * y + z * z > 0.5,
                visible,
                "reflectance at {i} yaw {yaw}"
            );
            if visible {
                // Camera and billboard rotate together around the same center.
                assert_velocity(
                    pixels.velocity[i],
                    Vec2::ZERO,
                    harness.observe(camera).view.viewport,
                );
                count += 1;
            }
        }
        assert!(count > 100, "empty impostor at {yaw}");
    }
    harness.runner.renderer_mut().check_errors().unwrap();
}

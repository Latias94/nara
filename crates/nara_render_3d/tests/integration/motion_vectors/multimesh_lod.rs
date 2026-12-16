use nara_render_3d::{GpuDrivenConfig, GpuDrivenMode, MultiMeshLod3d, SsrSettings};

use super::*;

#[test]
#[ignore = "requires native Vulkan WGPU"]
fn multimesh_lod_motion_vectors_and_shading_normals_match_depth() {
    let mut fixture = Fixture::new();
    fixture.observations.borrow_mut().capture_normals = true;
    let camera = fixture.camera(MsaaSamples::Off, ORTHO, Transform3d::IDENTITY);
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
        opaque_mrt::assert_half(pixels.velocity[index].x, delta.x);
        opaque_mrt::assert_half(pixels.velocity[index].y, delta.y);
        let [x, y, z, valid] = normals[index];
        assert_eq!(valid, 1.0);
        let expected = [normal_lod1, normal_lod2][side];
        for (actual, component) in [x, y, z].into_iter().zip(expected.to_array()) {
            opaque_mrt::assert_half(actual, component);
        }
        coverage[side] += 1;
    }
    assert!(
        coverage.into_iter().all(|count| count > 100),
        "{coverage:?}"
    );
    harness.runner.renderer_mut().check_errors().unwrap();
}

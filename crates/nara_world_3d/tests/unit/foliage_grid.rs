use super::super::super::{FoliageFeature3d, FoliageSettings3d, effective_distance};
use super::*;
use nara_core::camera::rh::proj::directx;
use nara_render_3d::RenderFeature3d;

#[test]
fn perspective_grid_covers_the_padded_frustum_with_half_the_threads_or_less() {
    let axes = [Vec3::X, Vec3::Z];
    let distance = 85.0;
    let padding = super::super::super::blade_reach(&FoliageSettings3d::default()) + 0.6;
    let axis =
        |range: [f32; 2]| GridAxis::new(0.0, 0.0, 200.0, 0.30, range.map(f64::from)).unwrap();
    let full = axis([-distance, distance]).count;
    for projection in [
        directx::perspective_infinite_reverse(1.0, 1.6, 0.1),
        directx::perspective(1.0, 1.6, 0.1, 50.0),
        nara_render_3d::CameraProjection::Perspective {
            fov_y: 1.0,
            near: 0.1,
            far: Some(50.0),
        }
        .projection_matrix(nara_core::ViewportRect::new(0, 0, 160, 100).unwrap())
        .unwrap(),
    ] {
        let ranges = footprint(projection, axes, distance, padding, Vec2::ZERO).unwrap();
        let [x, z] = ranges.map(axis);
        assert!(x.count * z.count * 2 <= full * full);
        if projection.z_axis.z != 0.0 {
            assert!((ranges[1][0] + 50.0 + padding).abs() < 0.01);
        }
        assert!(
            x.count.next_power_of_two() * z.count.next_power_of_two() * 2
                <= full.next_power_of_two().pow(2)
        );
        for i in -85..=85 {
            for j in -85..=0 {
                let root = Vec3::new(i as f32, 0.0, j as f32);
                let p = projection * root.extend(1.0);
                if root.length() <= distance && p.x.abs() <= p.w && (0.0..=p.w).contains(&p.z) {
                    for ([min, max], a) in ranges.into_iter().zip(axes) {
                        assert!(
                            min <= (root.dot(a) - padding).max(-distance),
                            "{root:?} outside {ranges:?}"
                        );
                        assert!(
                            max >= (root.dot(a) + padding).min(distance),
                            "{root:?} outside {ranges:?}"
                        );
                    }
                }
            }
        }
    }
    assert!(footprint(Mat4::ZERO, axes, distance, padding, Vec2::ZERO).is_none());
}

#[test]
fn orthographic_grid_keeps_the_offset_cascade_and_rejects_empty_intersections() {
    let clip = directx::orthographic(2.0, 12.0, -4.0, 4.0, 18.0, 1.0);
    let ranges = footprint(clip, [Vec3::X, Vec3::Z], 24.0, 2.0, Vec2::ZERO).unwrap();
    for (v, expected) in ranges.into_iter().flatten().zip([0.0, 14.0, -20.0, 1.0]) {
        assert!((v - expected).abs() < 0.0001);
    }
    assert!(GridAxis::new(30.0, 30.0, 8.0, 0.3, ranges[0].map(f64::from)).is_none());
}

#[test]
fn camera_motion_and_rotation_preserve_world_cell_coordinates() {
    let projection = directx::perspective_infinite_reverse(1.0, 1.6, 0.1);
    for (eye, yaw) in [(0.0, 0.0), (0.01, 0.3), (-1.21, -0.6)] {
        let range = footprint(
            projection * Mat4::from_rotation_y(yaw),
            [Vec3::X, Vec3::Z],
            85.0,
            3.0,
            Vec2::ZERO,
        )
        .unwrap()[0];
        let grid = GridAxis::new(eye, eye, 100.0, 0.3, range.map(f64::from)).unwrap();
        for cell in -12..12 {
            let index = cell - grid.first;
            assert!((0..i64::from(grid.count)).contains(&index));
            let world = eye + f64::from(grid.from_eye) + index as f64 * 0.3;
            assert!((world - cell as f64 * 0.3).abs() < 1e-5);
        }
    }
}

#[test]
fn cascade_and_reflection_filters_also_control_caster_bounds() {
    let mut world = nara_ecs::World::new();
    let camera = world.spawn_empty().id();
    let frame = crate::gpu::test_frame(
        &world,
        [(
            camera,
            nara_core::ViewMapping3d::new(Mat4::IDENTITY).unwrap(),
        )],
    );
    let field = FoliageField3d::new(Arc::new(
        Heightfield3dAsset::flat(4, 4, Vec2::splat(10.0), 0.0).unwrap(),
    ));
    let entity = world
        .spawn((
            field,
            nara_scene::spatial::GlobalTransform::IDENTITY,
            nara_scene::spatial::InheritedVisibility::VISIBLE,
        ))
        .id();
    let mut feature = FoliageFeature3d::default();
    for enabled in [true, false] {
        let mut settings = FoliageSettings3d {
            cast_shadows: enabled,
            ..Default::default()
        };
        world.get_mut::<FoliageField3d>(entity).unwrap().settings = settings;
        feature.extract(&world, &[&frame]);
        let mut count = 0;
        feature.shadow_caster_bounds(&frame.views()[0], &mut |bounds| {
            count += 1;
            assert!(bounds.max().x < 35.0);
        });
        assert_eq!(count, usize::from(enabled));
        for index in 0..3 {
            assert_eq!(
                effective_distance(&settings, false, Some(index)),
                (enabled && index == 0).then_some(24.0)
            );
        }
        assert_eq!(effective_distance(&settings, true, None), Some(85.0 * 0.45));
        settings.reflection_distance_scale = 0.0;
        assert_eq!(effective_distance(&settings, true, None), None);
    }

    let mut settings = FoliageSettings3d {
        shadow_max_cascade: 2,
        shadow_distance: Some(900.0),
        reflection_distance_scale: 0.0,
        ..Default::default()
    };
    assert_eq!(
        effective_distance(&settings, false, Some(2)),
        Some(settings.view_distance)
    );
    settings.shadow_distance = Some(-1.0);
    assert_eq!(effective_distance(&settings, false, Some(2)), Some(0.1));
    world.get_mut::<FoliageField3d>(entity).unwrap().settings = settings;
    feature.extract(&world, &[&frame]);
    assert!(feature.is_active_for_view(&frame.views()[0]));
    world
        .entity_mut(camera)
        .insert(crate::PlanarReflectionGuard);
    feature.extract(&world, &[&frame]);
    assert!(!feature.is_active_for_view(&frame.views()[0]));
}

#[test]
fn quality_tiers_preserve_density_on_the_gpu_lattice() {
    use nara_render_data::RenderQualityTier;
    let heightfield = Heightfield3dAsset::flat(2, 2, Vec2::ONE, 0.).unwrap();
    for (distance, spacing) in [
        (100., 0.2),
        (100., 0.05),
        (85., 0.30),
        (100_000., 0.01),
        (1., 0.001),
    ] {
        let baseline = FoliageField3d::new(Arc::new(heightfield.clone()))
            .with_view_distance(distance)
            .with_spacing(spacing);
        let mut previous = (0., f32::MAX);
        for tier in RenderQualityTier::ALL {
            let settings = baseline.clone().with_quality_tier(tier).settings;
            let radius = effective_distance(&settings, false, None).unwrap();
            let actual = effective_spacing(&settings, radius, FoliageLimits::core());
            assert_eq!(settings.spacing, actual);
            assert!(
                radius >= previous.0 && actual <= previous.1,
                "{tier} {radius} {actual} after {previous:?}"
            );
            assert!(radius / 511. <= actual);
            if tier == RenderQualityTier::High {
                assert_eq!(radius, distance);
                assert_eq!(
                    actual,
                    effective_spacing(&baseline.settings, distance, FoliageLimits::core())
                );
            }
            previous = (radius, actual);
        }
    }
}

#[test]
fn blade_budgets_saturate_and_zero_skips_extraction() {
    let mut world = nara_ecs::World::new();
    let camera = world.spawn_empty().id();
    let frame = crate::gpu::test_frame(
        &world,
        [(
            camera,
            nara_core::ViewMapping3d::new(Mat4::IDENTITY).unwrap(),
        )],
    );
    let baseline = FoliageField3d::new(Arc::new(
        Heightfield3dAsset::flat(2, 2, Vec2::ONE, 0.).unwrap(),
    ));
    let entity = world
        .spawn((
            baseline.clone(),
            nara_scene::spatial::GlobalTransform::IDENTITY,
            nara_scene::spatial::InheritedVisibility::VISIBLE,
        ))
        .id();
    let mut feature = FoliageFeature3d::default();
    for budget in [0, 1, 2, 524_288, 1_000_000, 2_097_153, u32::MAX] {
        for tier in nara_render_data::RenderQualityTier::ALL {
            let field = baseline
                .clone()
                .with_max_blades(budget)
                .with_quality_tier(tier);
            let expected =
                (f64::from(budget) * f64::from(tier.foliage_density_scale())).round() as u32;
            assert_eq!(
                field.settings.max_blades,
                if budget == 0 {
                    0
                } else {
                    expected.clamp(1, 2_097_152)
                }
            );
            world.entity_mut(entity).insert(field);
            feature.extract(&world, &[&frame]);
            assert_eq!(feature.fields.len(), usize::from(budget != 0));
            assert_eq!(feature.is_active_for_view(&frame.views()[0]), budget != 0);
        }
    }
}

#[test]
fn foliage_limits_bound_padded_dispatch_scan_and_both_storage_bindings() {
    let core = device_limits(&wgpu::Limits::default());
    assert_eq!(core.blades, FoliageLimits::core().blades);
    assert_eq!(core.groups, 32_768);
    assert_eq!(core.radius(), 511.);
    for (binding, buffer, dispatch, expected) in [
        (128 << 20, 256 << 20, 65_535, 2_097_152),
        (128 << 20, 256 << 20, 65_536, 2_796_202),
        (256 << 20, 256 << 20, 65_536, 4_194_304),
        (48 * 700_001 + 47, 128 << 20, 65_535, 700_001),
        (128 << 20, 48 * 600_001 + 1, 65_535, 600_001),
        (4096, 4096, 1, 64),
        (47, 4096, 1, 0),
        (4096, 4096, 0, 0),
        (u64::MAX, u64::MAX, u32::MAX, 1 << 24),
    ] {
        let limits = device_limits(&wgpu::Limits {
            max_storage_buffer_binding_size: binding,
            max_buffer_size: buffer,
            max_compute_workgroups_per_dimension: dispatch,
            ..Default::default()
        });
        assert_eq!(limits.blades, expected);
        assert!(limits.groups <= dispatch);
        assert!(u64::from(limits.blades) * BLADE_SIZE <= binding.min(buffer));
        assert!(u64::from(limits.groups) * GROUP_SCAN_SIZE <= binding.min(buffer));
        if limits.blades == 0 {
            continue;
        }
        assert!(limits.groups.is_power_of_two());
        let side = 2 * (limits.radius() as u32 + 1);
        let mut uniform = FoliageUniform::zeroed();
        uniform.cells = [side, side, side.ilog2(), side.ilog2()];
        assert!(uniform.workgroups() <= limits.groups);
        let lanes = FOLIAGE_CULL_3D_CS_SCAN_WORKGROUP_SIZE[0];
        let block = limits.groups.div_ceil(lanes);
        assert!(lanes * block >= limits.groups);
        assert!(limits.blades <= limits.groups * CULL_LANES);
    }
}

#[test]
fn foliage_scan_matches_compiled_shader_strides_and_lane_requirements() {
    for (shader, group, binding, bytes) in [
        (FOLIAGE_CULL_3D(), 0, 3, BLADE_SIZE),
        (FOLIAGE_CULL_3D(), 1, 0, GROUP_SCAN_SIZE),
        (FOLIAGE_3D(), 0, 1, BLADE_SIZE),
    ] {
        let module = naga::front::wgsl::parse_str(shader).unwrap();
        let (_, var) = module
            .global_variables
            .iter()
            .find(|(_, var)| var.binding == Some(naga::ResourceBinding { group, binding }))
            .unwrap();
        let naga::TypeInner::Array { stride, .. } = module.types[var.ty].inner else {
            panic!("expected storage array")
        };
        assert_eq!(u64::from(stride), bytes);
    }
    let scan = FOLIAGE_CULL_3D_CS_SCAN_WORKGROUP_SIZE[0];
    assert!(scan.is_power_of_two());
    for limits in [
        wgpu::Limits {
            max_compute_invocations_per_workgroup: scan - 1,
            ..Default::default()
        },
        wgpu::Limits {
            max_compute_workgroup_size_x: scan - 1,
            ..Default::default()
        },
        wgpu::Limits {
            max_compute_workgroup_storage_size: 4 * scan - 1,
            ..Default::default()
        },
    ] {
        assert_eq!(device_limits(&limits).blades, 0);
    }
    let settings = FoliageSettings3d {
        max_blades: u32::MAX,
        view_distance: 100.,
        spacing: 0.01,
        ..Default::default()
    };
    let core = FoliageLimits::core();
    assert_eq!(
        core.field_capacity(&settings, 100., effective_spacing(&settings, 100., core)),
        1 << 20
    );
}

#[test]
fn edge_patch_capacity_never_exceeds_clipped_cells() {
    assert_eq!(clipped_capacity(1 << 20, 3, 7), Some(21));
    assert_eq!(blade_capacity_tier(21, 1 << 20), 21);
    assert_eq!(blade_capacity_tier(257, 1 << 20), 288);
    assert_eq!(blade_capacity_tier(257, 270), 270);
    assert_eq!(clipped_capacity(10, 3, 7), Some(10));
    assert_eq!(clipped_capacity(10, u32::MAX, 3), None);
}
#[test]
fn two_patches_share_validated_material_until_terrain_publication() {
    use nara_ecs::World;
    use nara_render_data_3d::TerrainSplatTexel3d;
    use nara_scene::spatial::{GlobalTransform, InheritedVisibility};
    let mut world = World::new();
    let hf = Arc::new(crate::Heightfield3dAsset::flat(3, 3, Vec2::ONE, 0.).unwrap());
    let mut terrain = crate::Terrain3d::new(hf.clone());
    terrain.settings.material_splat = Some(
        TerrainMaterialSplat3d::try_new(
            1,
            1,
            [TerrainSplatTexel3d {
                indices: [0; 4],
                weights: [255, 0, 0, 0],
            }],
        )
        .unwrap(),
    );
    let id = world
        .spawn((
            terrain,
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
        ))
        .id();
    for _ in 0..2 {
        let mut field = FoliageField3d::new(hf.clone());
        field.terrain = Some(id);
        world.spawn((
            field,
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
        ));
    }
    let camera = world.spawn_empty().id();
    let frame = crate::gpu::test_frame(
        &world,
        [(
            camera,
            nara_core::ViewMapping3d::new(Mat4::IDENTITY).unwrap(),
        )],
    );
    world.increment_change_tick();
    let mut feature = FoliageFeature3d::default();
    let capture = |f: &mut FoliageFeature3d, w: &World| {
        f.inspect_demand(w, &[&frame]);
        assert_eq!(f.fields.len(), 2);
        let mat = |i: usize| Arc::clone(&f.fields[i].terrain.as_ref().unwrap().material);
        assert!(Arc::ptr_eq(&mat(0), &mat(1)));
        mat(0)
    };
    let first = capture(&mut feature, &world);
    assert!(first.material_splat.is_some());
    assert!(Arc::ptr_eq(&first, &capture(&mut feature, &world)));
    world
        .get_mut::<crate::Terrain3d>(id)
        .unwrap()
        .settings
        .slope_start = 0.35;
    assert!(!Arc::ptr_eq(&first, &capture(&mut feature, &world)));
}

#[test]
fn linked_terrain_resolves_transform_height_and_origin_per_camera() {
    use nara_ecs::World;
    use nara_render_3d::ViewVisibility;
    use nara_render_data::RenderLayers;
    use nara_render_data_3d::CameraEntityExclusions3d;
    use nara_scene::spatial::{GlobalTransform, InheritedVisibility, OriginExempt, Transform};
    let mut world = World::new();
    let local = Arc::new(crate::Heightfield3dAsset::flat(3, 3, Vec2::ONE, 1.).unwrap());
    let linked = Arc::new(crate::Heightfield3dAsset::flat(3, 3, Vec2::ONE, 3.).unwrap());
    let mut terrain = crate::Terrain3d::new(linked.clone());
    terrain.settings.render_layers = RenderLayers::layer(3);
    let terrain = world
        .spawn((
            terrain,
            GlobalTransform::from(Transform::from_xyz(10., 0., 0.)),
            InheritedVisibility::VISIBLE,
            OriginExempt,
        ))
        .id();
    let mut field = FoliageField3d::new(local.clone());
    field.terrain = Some(terrain);
    world.spawn((
        field,
        GlobalTransform::IDENTITY,
        InheritedVisibility::VISIBLE,
    ));
    let visible = world.spawn_empty().id();
    let excluded = world
        .spawn(CameraEntityExclusions3d([terrain].into_iter().collect()))
        .id();
    let frame = crate::gpu::test_frame(
        &world,
        [(
            visible,
            nara_core::ViewMapping3d::new(Mat4::IDENTITY).unwrap(),
        )],
    );
    let mut feature = FoliageFeature3d::default();
    feature.inspect_demand(&world, &[&frame]);
    let field = &feature.fields[0];
    let both = RenderLayers::DEFAULT.with(3);
    for (camera, layers, expected) in [
        (visible, both, true),
        (visible, RenderLayers::DEFAULT, false),
        (excluded, both, false),
    ] {
        let mask = ViewVisibility::with_layers(&world, camera, layers);
        let resolved = field.resolve(&mask);
        assert_eq!(resolved.surface.origin_exempt, expected);
        assert_eq!(resolved.terrain.is_some(), expected);
        let center = resolved.bounds().unwrap().center();
        assert_eq!(
            center,
            if expected {
                Vec3::new(10., 3., 0.)
            } else {
                Vec3::Y
            }
        );
    }
}

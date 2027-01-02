use super::*;

#[test]
fn only_zero_lighting_bands_disables_quantization() {
    for (lighting_bands, expected) in [(0, 0), (1, 2), (2, 2), (5, 5)] {
        let settings = crate::FoliageSettings3d {
            lighting_bands,
            ..Default::default()
        };
        assert_eq!(BladeControls::from(&settings).lighting_bands, expected);
    }
}

#[test]
fn foliage_controls_match_draw_and_cull_uniforms() {
    let offset = std::mem::offset_of!(FoliageUniform, controls) as u32;
    for source in [FOLIAGE_3D(), FOLIAGE_CULL_3D()] {
        let module = naga::front::wgsl::parse_str(source).unwrap();
        let uniform = module
            .global_variables
            .iter()
            .map(|(_, global)| global)
            .find(|global| {
                global
                    .binding
                    .is_some_and(|b| b.group == 0 && b.binding == 0)
            })
            .unwrap();
        let naga::TypeInner::Struct { members, span } = &module.types[uniform.ty].inner else {
            panic!("expected foliage uniform");
        };
        assert_eq!(*span as usize, size_of::<FoliageUniform>());
        assert_eq!(size_of::<FoliageUniform>(), 2320);
        // The color pass patches this prefix without touching the cached blade grid.
        assert_eq!(members[0].offset, 0);
        assert_eq!(members[1].offset as usize, size_of::<ViewUniform>());
        assert_eq!(
            std::mem::offset_of!(FoliageUniform, grid_axes),
            size_of::<ViewUniform>()
        );
        let tail = &members[members.len() - 14..];
        assert!(
            tail.iter()
                .map(|field| field.offset - offset)
                .eq([0, 4, 8, 12, 16, 32, 96, 160, 176, 272, 288, 304, 320, 336])
        );
    }
}

#[test]
fn pixel_card_preset_packs_motion_and_lighting_beside_interactor_count() {
    let mut uniform = FoliageUniform::zeroed();
    let mut settings = crate::FoliageSettings3d::pixel_card_preset();
    uniform.controls = BladeControls::from(&settings);
    uniform.set_interactor_count(7);
    assert_eq!(
        bytemuck::cast::<_, [u32; 4]>(uniform.controls),
        [7, 1, 3, 6.0_f32.to_bits()]
    );
    settings.sway_quantize_steps = f32::INFINITY;
    assert_eq!(BladeControls::from(&settings).sway_quantize_steps, 0.0);
    assert_eq!(
        bytemuck::cast::<_, [u32; 4]>(BladeControls::from(&crate::FoliageSettings3d::default())),
        [0; 4]
    );
}

#[test]
fn shadow_density_fades_without_shortening_the_geometry_lod() {
    let mut settings = crate::FoliageSettings3d::default();
    let shadow = super::super::super::effective_distance(&settings, false, Some(0)).unwrap();
    assert_eq!(shadow, 24.);
    assert_eq!(lod_distances(&settings, shadow), (35., 24. * 0.99));
    assert_eq!(lod_distances(&settings, settings.view_distance), (35., 35.));
    settings.view_distance = 100.;
    for bad in [f32::NAN, f32::INFINITY, -1.] {
        settings.lod_distance = bad;
        assert_eq!(lod_distances(&settings, shadow), (35., 24. * 0.99));
    }
    settings.lod_distance = 0.;
    assert_eq!(lod_distances(&settings, 80.), (0., 0.));
    settings.lod_distance = 150.;
    assert_eq!(lod_distances(&settings, 100.), (150., 99.));
}

#[test]
fn quality_tiers_scale_the_default_for_invalid_lod_but_preserve_zero() {
    let field = FoliageField3d::new(
        Heightfield3dAsset::flat(2, 2, Vec2::ONE, 0.)
            .unwrap()
            .into(),
    );
    for tier in nara_render_data::RenderQualityTier::ALL {
        let scaled = |lod| {
            field
                .clone()
                .with_lod_distance(lod)
                .with_quality_tier(tier)
                .settings
                .lod_distance
        };
        for bad in [-1., f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            assert_eq!(scaled(bad), 35. * tier.foliage_distance_scale());
        }
        assert_eq!(scaled(0.), 0.);
    }
}

#[test]
fn linked_grass_tracks_scaled_unplanted_neighbors_and_canonical_hole_revisions() {
    use crate::{FoliageFeature3d, Terrain3d};
    use nara_ecs::World;
    use nara_render_3d::RenderFeature3d;
    use nara_scene::spatial::{GlobalTransform, InheritedVisibility, Transform};

    let mut world = World::new();
    let left = Arc::new(
        Heightfield3dAsset::from_fn(6, 8, Vec2::new(7., 5.), 2., |x, _| (x + 3.5) * 0.5).unwrap(),
    );
    let mut terrain = Terrain3d::new(left.clone());
    // 35 cells. Only the low three bits of the fifth byte are canonical.
    terrain.settings.holes = vec![0, 0, 0, 128, 255];
    let id = world
        .spawn((
            terrain,
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
        ))
        .id();
    let neighbor = world
        .spawn((
            Terrain3d::new(
                Heightfield3dAsset::from_fn(6, 8, Vec2::new(7., 5.), 4., |x, _| (x + 7.5) * 0.25)
                    .unwrap(),
            ),
            GlobalTransform::from(Transform::from_xyz(7., 3., 0.)),
            InheritedVisibility::VISIBLE,
        ))
        .id();
    world.spawn((
        FoliageField3d::new(left.clone()).with_terrain(id),
        GlobalTransform::IDENTITY,
        InheritedVisibility::VISIBLE,
    ));
    let camera = world.spawn_empty().id();
    let frame = crate::gpu::test_frame(
        &world,
        [(
            camera,
            nara_core::ViewMapping3d::new(Mat4::IDENTITY).unwrap(),
        )],
    );
    let mut feature = FoliageFeature3d::default();
    let mut capture = |world: &World| {
        feature.inspect_demand(world, &[&frame]);
        let tile = feature.fields[0].terrain.as_ref().unwrap();
        (tile.samples.clone(), tile.pad, tile.holes)
    };
    let (samples, pad, offset) = capture(&world);
    assert_eq!((pad, offset), (1, 80));
    assert_eq!([samples[17], samples[18], samples[19]], [6., 7., 8.]);
    assert_eq!([samples[80].to_bits(), samples[81].to_bits()], [1 << 31, 7]);
    assert!(Arc::ptr_eq(&samples, &capture(&world).0));
    world.get_mut::<Terrain3d>(id).unwrap().settings.holes = vec![0, 0, 0, 0, 248];
    let (uncarved, pad, offset) = capture(&world);
    assert_eq!((uncarved.len(), pad, offset), (80, 1, 0));
    world.despawn(neighbor);
    let (raw, pad, offset) = capture(&world);
    assert_eq!((pad, offset), (0, 0));
    assert!(Arc::ptr_eq(&raw, left.heights()));
}

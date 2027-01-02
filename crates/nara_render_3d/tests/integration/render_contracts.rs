use nara_ecs::{CachedQuery, World};
use nara_render_core::{
    Extent2d, ViewportRect,
    gpu::{WgpuRenderError, validate_viewport},
};
use nara_render_data_3d::surface_packing::MaterialImages;

#[test]
fn cached_query_matches_new_archetypes_and_switches_worlds() {
    #[derive(nara_ecs::Component)]
    struct Value(u32);
    #[derive(nara_ecs::Component)]
    struct Marker;

    let mut query = CachedQuery::<&Value>::default();
    let mut first = World::new();
    assert!(query.iter(&first).next().is_none());
    first.spawn(Value(3));
    assert_eq!(
        query.iter(&first).map(|value| value.0).collect::<Vec<_>>(),
        [3]
    );
    first.spawn((Value(5), Marker));
    let mut values: Vec<_> = query.iter(&first).map(|value| value.0).collect();
    values.sort_unstable();
    assert_eq!(values, [3, 5]);

    let mut second = World::new();
    second.spawn(Marker);
    assert!(query.iter(&second).next().is_none());
    second.spawn(Value(8));
    assert_eq!(
        query.iter(&second).map(|value| value.0).collect::<Vec<_>>(),
        [8]
    );
    assert_eq!(query.iter(&first).count(), 2);
}

#[test]
fn viewport_must_be_nonempty_and_fit_its_attachment() {
    let extent = Extent2d {
        width: 128,
        height: 64,
    };
    assert!(validate_viewport(ViewportRect::new(32, 16, 96, 48).unwrap(), extent).is_ok());

    for (x, y, width, height) in [
        (0, 0, 0, 1),
        (0, 0, 1, 0),
        (32, 16, 97, 48),
        (32, 16, 96, 49),
        (u32::MAX, 0, 2, 1),
        (0, u32::MAX, 1, 2),
    ] {
        let viewport = ViewportRect {
            physical_x: x,
            physical_y: y,
            physical_width: width,
            physical_height: height,
        };
        assert!(matches!(
            validate_viewport(viewport, extent),
            Err(WgpuRenderError::InvalidTarget(_))
        ));
    }
}

#[test]
fn stock_material_controls_only_use_reserved_lanes_and_flags() {
    use nara_asset::model::Material3dDescriptor;
    use nara_render_data_3d::{DetailLayer3d, surface_packing::pack_surface};

    let stock = MaterialImages::default().surface_data(&Material3dDescriptor::default());
    let defaults = DetailLayer3d::default();
    let unchanged = pack_surface(stock, defaults.procedural_key());
    assert_eq!(bytemuck::bytes_of(&stock), bytemuck::bytes_of(&unchanged));
    assert_eq!(
        DetailLayer3d {
            detail_uv_scale: 8.0,
            triplanar_sharpness: 4.0,
            ..Default::default()
        }
        .procedural_key(),
        defaults.procedural_key()
    );
    let controls = DetailLayer3d {
        detail_uv_scale: 8.0,
        detail_albedo_strength: 0.25,
        detail_roughness_strength: 0.5,
        detail_normal_strength: 0.75,
        triplanar_scale: 2.0,
        triplanar_sharpness: 6.0,
        ..Default::default()
    };
    let packed = pack_surface(stock, controls.procedural_key());
    let before: &[[u32; 4]] = bytemuck::cast_slice(std::slice::from_ref(&stock));
    let after: &[[u32; 4]] = bytemuck::cast_slice(std::slice::from_ref(&packed));
    assert_eq!(after[5][3], before[5][3] | 48);
    for (index, row) in after.iter().enumerate() {
        assert_eq!(&row[..3], &before[index][..3]);
        if !(10..16).contains(&index) && index != 5 {
            assert_eq!(row, &before[index]);
        }
    }
    assert_eq!(
        after[10..16]
            .iter()
            .map(|r| f32::from_bits(r[3]))
            .collect::<Vec<_>>(),
        [8.0, 0.25, 0.5, 0.75, 2.0, 6.0]
    );
    let invalid = DetailLayer3d {
        detail_uv_scale: f32::NAN,
        triplanar_scale: -1.0,
        ..controls.clone()
    };
    assert_eq!(invalid.procedural_key(), defaults.procedural_key());
    for (detail_uv_scale, triplanar_scale, flags) in [(0.0, 1.0, 32), (1.0, 0.0, 16)] {
        let key = DetailLayer3d {
            detail_uv_scale,
            triplanar_scale,
            ..controls.clone()
        }
        .procedural_key();
        let data = pack_surface(stock, key);
        let words: &[u32] = bytemuck::cast_slice(std::slice::from_ref(&data));
        assert_eq!(words[23] & 48, flags);
    }
}

use nara_core::Aabb3d;

const TILE_SIDE: u32 = 512;

use super::*;

#[test]
fn atlas_packs_point_faces_and_spots_without_overlapping_tiles() {
    let count = POINT_FACE_COUNT * 2 + 1;
    let atlas = AtlasLayout::new(count, TILE_SIDE).unwrap();
    let descriptor = descriptor(atlas);
    assert_eq!(descriptor.size.width, 4 * TILE_SIDE);
    assert_eq!(descriptor.size.height, 4 * TILE_SIDE);
    assert_eq!(descriptor.size.depth_or_array_layers, 1);
    assert_eq!(
        descriptor.view_dimension,
        Some(wgpu::TextureViewDimension::D2)
    );
    for index in 0..count {
        let tile = atlas.tile(index);
        assert_eq!(tile.physical_x, index % 4 * TILE_SIDE);
        assert_eq!(tile.physical_y, index / 4 * TILE_SIDE);
        assert_eq!(tile.extent().width, TILE_SIDE);
        assert_eq!(tile.extent().height, TILE_SIDE);
    }

    assert!(AtlasLayout::new(0, TILE_SIDE).is_none());
    assert_eq!(AtlasLayout::capacity(TILE_SIDE, 4096), MAX_TILES);
    assert_eq!(AtlasLayout::capacity(TILE_SIDE, 2048), 16);
    assert_eq!(AtlasLayout::capacity(1024, 2048), 4);
}

#[test]
fn point_faces_have_finite_reverse_depth_and_room_for_filtering_at_seams() {
    let light = LocalShadowLight {
        position: Vec3::new(1.0, 2.0, 3.0),
        range: 16.0,
        spot: None,
    };
    let faces: Vec<_> = light.projections(TILE_SIDE, 3.0).unwrap().collect();
    assert_eq!(faces.len(), POINT_DIRECTIONS.len());
    for (projection, direction) in faces.into_iter().zip(POINT_DIRECTIONS) {
        let matrix = projection.relative_to(Vec3::ZERO);
        let project = |delta: Vec3| {
            let clip = matrix * (light.position + delta).extend(1.0);
            clip.truncate() / clip.w
        };
        assert!((project(direction * (light.range * NEAR_FRACTION)).z - 1.0).abs() < 1e-4);
        assert!(project(direction * light.range).z.abs() < 1e-6);
        let orthogonal = if direction.x == 0.0 { Vec3::X } else { Vec3::Y };
        let seam = project(direction + orthogonal);
        let margin = (1.0 - seam.x.abs().max(seam.y.abs())) * TILE_SIDE as f32 * 0.5;
        assert!((margin - 3.0).abs() < 1e-4);

        let frustum = Frustum::from_clip_matrix(matrix).unwrap();
        let bounds =
            |delta: Vec3| Aabb3d::new(light.position + delta, light.position + delta).unwrap();
        assert!(frustum.intersects_aabb(bounds(direction)));
        assert!(!frustum.intersects_aabb(bounds(-direction)));
        assert!(!frustum.intersects_aabb(bounds(direction * (2.0 * light.range))));
    }
}

#[test]
fn spot_projection_follows_the_axis_and_rejects_degenerate_cones() {
    let axis = Vec3::new(1.0, -2.0, 1.0).normalize();
    let mut light = LocalShadowLight {
        position: Vec3::ZERO,
        range: 10.0,
        spot: Some((axis, FRAC_PI_4 * 0.5)),
    };
    let mut projections = light.projections(TILE_SIDE, 3.0).unwrap();
    let clip = projections.next().unwrap().relative_to(Vec3::ZERO) * axis.extend(1.0);
    assert!(clip.truncate().truncate().length() < 1e-6);
    assert!(clip.z > 0.0 && clip.z < clip.w);
    assert!(projections.next().is_none());
    drop(projections);
    for angle in [0.0, FRAC_PI_2] {
        light.spot = Some((axis, angle));
        assert!(matches!(
            light.projections(TILE_SIDE, 3.0),
            Err(WgpuRenderError::InvalidTarget(_))
        ));
    }
}

#[test]
fn wide_spot_cones_reserve_three_texels_at_the_outer_edge() {
    for half_angle in [65.0_f32, 75.0, 85.0].map(f32::to_radians) {
        let light = LocalShadowLight {
            position: Vec3::ZERO,
            range: 30.0,
            spot: Some((Vec3::NEG_Z, half_angle)),
        };
        let matrix = light
            .projections(TILE_SIDE, 3.0)
            .unwrap()
            .next()
            .unwrap()
            .relative_to(Vec3::ZERO);
        let cone_edge = Vec3::new(half_angle.tan(), 0.0, -1.0);
        let clip = matrix * cone_edge.extend(1.0);
        let margin = (1.0 - clip.x / clip.w) * TILE_SIDE as f32 * 0.5;
        assert!((margin - 3.0).abs() < 1e-4, "{half_angle}: {margin}");
    }
}

use nara_render_data_3d::local_shadows::POINT_FACE_COUNT;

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

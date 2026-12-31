use nara_render_host::OffscreenRunner;

use super::*;

#[test]
#[ignore = "requires a native WGPU adapter"]
fn shared_heightfield_clear_retires_all_buffers_and_is_idempotent() {
    let gpu = OffscreenRunner::request_gpu(None, None).unwrap();
    let buffer = gpu.device().create_buffer(&wgpu::BufferDescriptor {
        label: Some("test shared heightfield"),
        size: 4,
        usage: wgpu::BufferUsages::STORAGE,
        mapped_at_creation: false,
    });
    let heights: Arc<[f32]> = Arc::from([1.0]);
    let splats: Arc<[[u8; 4]]> = Arc::from([[255, 0, 0, 0]]);
    let shared = SharedHeightfieldBuffers::default();
    *shared.0.checkout() = HeightfieldBuffers {
        epoch: Some(gpu.epoch()),
        heights: HashMap::from([((0, 1), (Arc::downgrade(&heights), buffer.clone()))]),
        splats: HashMap::from([((0, 1), (Arc::downgrade(&splats), buffer.clone()))]),
        indexed: HashMap::new(),
        default_splat: Some(buffer),
    };
    let other_feature = shared.clone();
    shared.clear();
    assert_cleared(&other_feature);
    other_feature.clear();
    assert_cleared(&shared);
    assert_eq!(Arc::weak_count(&heights), 0);
    assert_eq!(Arc::weak_count(&splats), 0);
}

fn assert_cleared(buffers: &SharedHeightfieldBuffers) {
    let cleared = buffers.0.checkout();
    assert!(cleared.epoch.is_none());
    assert!(cleared.indexed.is_empty());
    assert!(cleared.heights.is_empty());
    assert!(cleared.splats.is_empty());
    assert!(cleared.default_splat.is_none());
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn hidden_foliage_rejoins_terrain_after_alternating_splat_versions() {
    use nara_render_data_3d::{TerrainMaterialSplat3d, TerrainSplatTexel3d};
    let gpu = OffscreenRunner::request_gpu(None, None).unwrap();
    let mut cache = HeightfieldBuffers::default();
    let mut resolve = |index| {
        let splat = TerrainMaterialSplat3d::try_new(
            1,
            1,
            [TerrainSplatTexel3d {
                indices: [index, 0, 0, 0],
                weights: [255, 0, 0, 0],
            }],
        )
        .unwrap();
        cache
            .resolve_indexed(nara_ecs::Entity::PLACEHOLDER, &Arc::new(splat), || {
                Ok(gpu.device().create_buffer(&wgpu::BufferDescriptor {
                    label: None,
                    size: 8,
                    usage: wgpu::BufferUsages::STORAGE,
                    mapped_at_creation: false,
                }))
            })
            .unwrap()
    };
    let foliage = resolve(1);
    let terrain = resolve(1);
    assert!(Arc::ptr_eq(&foliage, &terrain));
    let changed = resolve(2);
    let restored = resolve(1);
    assert_ne!(changed.buffer, restored.buffer);
    assert_ne!(foliage.residency.id(), restored.residency.id());
    let visible = resolve(1);
    assert_eq!(visible.buffer, restored.buffer);
    assert!(Arc::ptr_eq(&visible, &restored));
}

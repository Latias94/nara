use super::{CUSTOM_PIPELINE_LIMIT, WaterPipelines};

#[test]
fn hot_reload_evicts_cold_custom_pipelines_but_keeps_stock_and_recent_hits() {
    let mut cache = WaterPipelines::new();
    cache.get_or_create(false, None, || 42);
    cache.get_or_create(true, None, || 43);
    cache.get_or_create(false, Some([0; 32]), || 0);
    for i in 1..=100 {
        cache.get_or_create(false, Some([i; 32]), || i);
        assert_eq!(
            *cache.get_or_create(false, Some([0; 32]), || panic!("hot entry evicted")),
            0
        );
        assert!(cache.custom.len() <= CUSTOM_PIPELINE_LIMIT);
    }
    assert_eq!(cache.custom.len(), CUSTOM_PIPELINE_LIMIT);
    assert_eq!(*cache.get_or_create(false, Some([1; 32]), || 101), 101);
    assert_eq!(*cache.get_or_create(true, Some([1; 32]), || 102), 102);
    assert_eq!(*cache.get_or_create(false, None, || panic!()), 42);
    assert_eq!(*cache.get_or_create(true, None, || panic!()), 43);
}

#[test]
fn reactive_mask_preserves_the_strongest_contribution() {
    let target = super::water_target(wgpu::TextureFormat::R8Unorm, true);
    assert_eq!(target.write_mask, wgpu::ColorWrites::RED);
    assert_eq!(
        target.blend.unwrap().color.operation,
        wgpu::BlendOperation::Max
    );
}

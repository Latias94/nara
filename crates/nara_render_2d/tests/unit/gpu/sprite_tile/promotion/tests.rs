use super::*;
use crate::{
    material::{AlphaMode, SamplerDescriptor},
    sprite_render::batching::{NormalMapState, SpriteInstance, SpriteMaterialKey},
};
use nara_core::{Color, Vec2};

#[test]
fn fallback_large_split_copies_only_each_selected_instance() {
    const COUNT: usize = 32768;
    let batch = SpriteBatch {
        view_index: 0,
        view_order: 0,
        target: RenderTarget::PrimaryWindow,
        kind: SpriteBatchKind::Sprite,
        unlit: false,
        layer: 0,
        sort_key: 0,
        material: SpriteMaterialKey {
            glyph: None,
            sampler: SamplerDescriptor::NEAREST_CLAMP,
            alpha_mode: AlphaMode::Blend(nara_asset::BlendMode::Straight),
        },
        image: None,
        normal_map: NormalMapState::Absent,
        material_extension: None,
        tile_chunk: None,
        instances: (0..COUNT)
            .map(|index| {
                SpriteInstance::axis_aligned(Vec2::new(index as f32, 0.0), Vec2::ONE, Color::WHITE)
            })
            .collect(),
    };
    let split: Vec<_> = (0..COUNT)
        .map(|index| fallback_batch(0, 0, &batch, index..index + 1, None))
        .collect();
    for (segment, original) in split.iter().zip(&batch.instances) {
        assert_eq!(
            segment.batch.instances.as_slice(),
            std::slice::from_ref(original)
        );
    }
}

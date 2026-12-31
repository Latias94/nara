use super::*;
use crate::{Material3dBinding, Material3dBindingKind::*};

fn layout(entries: &[(u32, Material3dBindingKind)]) -> Material3dResourceLayout {
    Material3dResourceLayout::from_builtin(
        &entries
            .iter()
            .map(|&(binding, kind)| Material3dBinding { binding, kind })
            .collect::<Vec<_>>(),
    )
}

#[test]
fn sampler_pairing_follows_binding_order_independent_of_slot_order() {
    for (entries, slots, expected) in [
        (
            vec![(4, Texture2d), (5, Texture2d), (8, Texture2d)],
            vec![0, 1, 4],
            vec![None, None, None],
        ),
        (
            vec![(4, Texture2d), (5, Texture2d), (6, Sampler)],
            vec![1, 0],
            vec![Some(6), Some(6)],
        ),
        (
            vec![(4, Texture2d), (5, Sampler), (6, Texture2d), (7, Sampler)],
            vec![2, 0],
            vec![Some(7), Some(5)],
        ),
        (
            vec![(7, Sampler), (5, Texture2d), (6, Sampler), (4, Texture2d)],
            vec![0, 1],
            vec![Some(6), Some(7)],
        ),
    ] {
        let layout = layout(&entries);
        let resolved = resolve_custom_material_textures(&layout, &slots).unwrap();
        assert_eq!(resolved.len(), slots.len());
        for ((actual, slot), sampler_binding) in resolved.into_iter().zip(slots).zip(expected) {
            assert_eq!(
                actual,
                CustomMaterialTextureBinding {
                    slot,
                    texture_binding: slot + 4,
                    sampler_binding
                }
            );
            assert_eq!(
                layout.sampler_binding_for_texture(slot + 4),
                sampler_binding
            );
        }
        assert_eq!(layout.sampler_binding_for_texture(99), None);
    }
}

#[test]
fn rejects_ambiguous_or_incomplete_bindings() {
    let pair = layout(&[(4, Texture2d), (5, Texture2d)]);
    for slots in [&[0][..], &[0, 0], &[0, 4], &[0, u32::MAX]] {
        assert!(resolve_custom_material_textures(&pair, slots).is_err());
    }
    for kind in [Storage { min_size: 16 }, Texture2dArray] {
        assert!(resolve_custom_material_textures(&layout(&[(4, kind)]), &[]).is_err());
    }
    let invalid = layout(&[(4, Texture2d), (5, Sampler), (6, Sampler)]);
    let error = resolve_custom_material_textures(&invalid, &[0]).unwrap_err();
    assert_eq!(error, TextureLayoutError::SamplerLayout);
    assert_eq!(
        error.to_string(),
        "incompatible custom shader sampler layout"
    );
    assert_eq!(invalid.sampler_binding_for_texture(4), None);

    // P2-03: mixed Group 3 layouts with Storage/Texture2dArray still reject high-level slot
    // resolution while preserving sampler pairing for Texture2d BaseOnly residency pinning.
    let mixed = layout(&[(1, Storage { min_size: 16 }), (4, Texture2d), (5, Sampler)]);
    assert_eq!(
        resolve_custom_material_textures(&mixed, &[0]).unwrap_err(),
        TextureLayoutError::UnsupportedResource
    );
    assert_eq!(mixed.sampler_binding_for_texture(4), Some(5));
}

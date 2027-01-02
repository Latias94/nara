use nara_core::{Aabb3d, Affine3A, RenderLayerMask, Vec3, Vec4};
use nara_reflect::Schema;
use nara_render_data_3d::{
    MultiMesh3d, MultiMesh3dInstance, MultiMesh3dInstances, MultiMesh3dInstancesError,
    builtin_render_data_3d_schemas,
};

#[test]
fn instance_edits_validate_atomically_and_keep_the_changed_range() {
    let mut instances = MultiMesh3dInstances::new(vec![MultiMesh3dInstance::default(); 5]).unwrap();
    let original = instances.clone();
    let red = MultiMesh3dInstance {
        color: Vec4::X,
        ..Default::default()
    };
    instances.set_range(3, &[red]).unwrap();
    let revision = instances.revision();
    assert_eq!(instances.dirty_range_since(original.revision()), 3..4);
    assert_eq!(instances.dirty_range_since(revision), 0..0);
    assert_eq!(original.as_slice()[3].color, Vec4::ONE);
    let singular = MultiMesh3dInstance {
        transform: Affine3A::from_scale(Vec3::ZERO),
        ..red
    };
    assert_eq!(
        instances.set_range(1, &[red, singular]),
        Err(MultiMesh3dInstancesError::InvalidInstance(2))
    );
    assert_eq!(
        instances.set_range(5, &[red]),
        Err(MultiMesh3dInstancesError::OutOfRange)
    );
    assert_eq!(instances.revision(), revision);
    assert_eq!(instances.as_slice()[1].color, Vec4::ONE);
    instances.set_range(0, &[red]).unwrap();
    assert_eq!(instances.dirty_range_since(original.revision()), 0..4);
    assert_eq!(
        instances.dirty_spans_since(original.revision()),
        [0..1, 3..4]
    );
}

#[test]
fn signed_zero_custom_edits_change_the_revision_and_preserve_bits() {
    let record = MultiMesh3dInstance::default();
    let mut instances = MultiMesh3dInstances::new(vec![record; 2]).unwrap();
    let original = instances.clone();
    let updated = MultiMesh3dInstance {
        custom: Vec4::new(-0.0, 0.0, 0.0, -0.0),
        ..record
    };
    instances.set_range(1, &[updated]).unwrap();
    assert_ne!(instances, original);
    assert_eq!(instances.dirty_range_since(original.revision()), 1..2);
    assert_eq!(instances.as_slice(), &[record, updated]);
    assert_eq!(
        instances.as_slice()[1].custom.to_array().map(f32::to_bits),
        [0x8000_0000, 0, 0, 0x8000_0000]
    );

    let revision = instances.revision();
    instances.set_range(1, &[updated]).unwrap();
    assert_eq!(instances.revision(), revision);
}

#[test]
fn schema_preserves_bounds_tints_and_layer_masks() {
    let product = "7eccb479-9efa-4285-a831-b0e980e6bac8".parse().unwrap();
    let mut multi = MultiMesh3d::new(
        nara_asset::AssetProductRef::primary(product),
        Default::default(),
    );
    let instance = MultiMesh3dInstance {
        transform: Affine3A::from_translation(Vec3::X * 2.0),
        color: Vec4::new(0.8, 0.55, 0.2, 1.0),
        custom: Vec4::new(-0.0, 1.0, 0.0, -0.5),
        bounds: Aabb3d::new(-Vec3::ONE, Vec3::ONE),
    };
    multi.instances = MultiMesh3dInstances::new(vec![instance; 2]).unwrap();
    multi.layers = RenderLayerMask::layer(42);
    multi.cast_shadows = false;
    multi.visible_count = Some(1);

    let schemas = builtin_render_data_3d_schemas().unwrap();
    assert!(
        schemas
            .iter()
            .any(|schema| schema.id.as_str() == MultiMesh3d::COMPONENT_ID)
    );
    let value = multi.encode_component().unwrap();
    assert_eq!(
        MultiMesh3d::decode_component((&value).into()).unwrap(),
        multi
    );
    assert_eq!(multi.visible_instances(), &[instance]);
    #[cfg(feature = "cooked")]
    assert_eq!(
        MultiMesh3d::decode_postcard(&multi.encode_postcard().unwrap()).unwrap(),
        multi
    );
}

#[test]
fn instance_equality_preserves_float_bits_while_schema_omits_motion_history() {
    let instance = MultiMesh3dInstance {
        color: Vec4::ZERO,
        ..Default::default()
    };
    let mut changed = instance;
    changed.transform.translation.x = -0.0;
    assert_ne!(instance, changed);
    changed = instance;
    changed.color.x = -0.0;
    assert_ne!(instance, changed);
    changed = instance;
    changed.custom.x = -0.0;
    assert_ne!(instance, changed);
    let mut batch = MultiMesh3d::new(
        nara_asset::AssetProductRef::from_bytes([3; 32]).unwrap(),
        MultiMesh3dInstances::new([changed]).unwrap(),
    );
    let authored = batch.encode_component().unwrap();
    batch.reset_motion_history();
    assert_eq!(authored, batch.encode_component().unwrap());
    let decoded = MultiMesh3d::decode_component((&authored).into()).unwrap();
    assert_ne!(batch.motion_revision(), decoded.motion_revision());
    assert_eq!(batch.instances, decoded.instances);
    assert_eq!(authored, decoded.encode_component().unwrap());
}

mod skin_palettes {
    use super::*;
    use nara_core::Mat4;
    use nara_render_data_3d::{
        SkinnedPaletteBuffer3d,
        skinning::{animation_palette_bounds, skinned_bounds},
    };
    #[test]
    fn alternating_slots_keep_exact_latest_spans_across_history_budget_and_clones() {
        let mut buf = SkinnedPaletteBuffer3d::default();
        let mut matrices = vec![Mat4::IDENTITY; 1000];
        buf.set_unique_palettes(1, matrices.clone(), Vec::new())
            .unwrap();
        let original = buf.clone();
        for m in matrices.iter_mut().step_by(2) {
            *m = Mat4::from_translation(nara_core::Vec3::Y);
        }
        buf.set_unique_palettes(1, matrices, Vec::new()).unwrap();
        let spans = buf.palette_spans_since(original.palette_revision());
        assert_eq!(spans.len(), 500);
        assert!(
            spans
                .iter()
                .enumerate()
                .all(|(i, span)| *span == (2 * i..2 * i + 1))
        );
        assert_eq!(buf.mapping_revision(), original.mapping_revision());
        assert_eq!(original.matrices()[0], Mat4::IDENTITY);
        assert_eq!(
            original.palette_spans_since(buf.palette_revision()),
            vec![0..1000]
        );
    }

    #[test]
    fn animation_envelope_contains_exact_sheared_bounds_or_falls_back() {
        let bind = Aabb3d::new(Vec3::splat(-1.), Vec3::splat(2.)).unwrap();
        let envelope = Aabb3d::new(Vec3::splat(-6.), Vec3::splat(6.)).unwrap();
        for translation in [0., 0.5, 1., 2., 50., -100.] {
            let mut pose = Mat4::from_scale(Vec3::new(-0.5, 2., 1.));
            pose.z_axis.y = 0.75;
            pose.w_axis.y = translation;
            let exact = skinned_bounds(bind, Affine3A::IDENTITY, &[pose]).unwrap();
            let tested = animation_palette_bounds(bind, &[pose], Some(envelope)).unwrap();
            assert!(tested.contains(exact.min()) && tested.contains(exact.max()));
            if translation == 0. {
                assert_eq!(tested, envelope);
            }
            if translation.abs() > 2. {
                assert_eq!(tested, exact);
            }
        }
        let overflow = Mat4::from_scale(Vec3::splat(f32::MAX));
        assert_eq!(
            animation_palette_bounds(bind, &[overflow], Some(envelope)),
            None
        );
    }

    #[test]
    fn palette_resize_preserves_the_unchanged_prefix_only_for_direct_readers() {
        let mut buf = SkinnedPaletteBuffer3d::default();
        let publish = |buf: &mut SkinnedPaletteBuffer3d, n| {
            buf.set_shared_palettes(1, vec![Mat4::IDENTITY; n], [0], [])
                .unwrap();
            buf.palette_revision()
        };
        let first = publish(&mut buf, 2);
        let grown = publish(&mut buf, 5);
        assert_eq!(buf.palette_spans_since(first), vec![2..5]);
        publish(&mut buf, 3);
        assert!(buf.palette_spans_since(grown).is_empty());
        assert_eq!(buf.palette_spans_since(first), vec![0..3]);
    }
}

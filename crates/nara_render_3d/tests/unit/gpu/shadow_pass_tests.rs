use super::*;
use nara_core::Vec3;
#[test]
fn host_variants_share_commands_across_gaps_and_merge_only_visible_adjacent_slots() {
    let mut host = HostCommands::default();
    let mut count = 0;
    let mut spans = Vec::new();
    for (start, visible_in, base_lod) in [(0, 5, 0), (1, 6, 1), (2, 7, 2), (5, 4, 1)] {
        let command = *host
            .slot(nara_ecs::Entity::PLACEHOLDER, false, false)
            .get_or_insert_with(|| {
                count += 1;
                count - 1
            });
        spans.push(ShadowCommand {
            command,
            visible_in,
            base_lod,
            slots: start..start + 1,
        });
    }
    assert_eq!(count, 1);
    assert!(
        host.slot(nara_ecs::Entity::PLACEHOLDER, true, false)
            .is_none()
    );
    assert_eq!(
        layer_spans(&spans, 2, true, |_, l| l).collect::<Vec<_>>(),
        [(0, 2, 0..3), (0, 2, 5..6)]
    );
    assert_eq!(layer_spans(&spans, 2, false, |_, l| l).count(), 4);
    assert_eq!(
        layer_spans(&spans, 0, false, |_, _| 0).collect::<Vec<_>>(),
        [(0, 0, 0..1), (0, 0, 2..3)]
    );
}
#[test]
fn shadow_distance_and_cascade_bias() {
    let level = |x: f32, scale| {
        distance_lod(
            Aabb3d::new(Vec3::X * (x - 1.0), Vec3::X * (x + 1.0)),
            Vec3::ZERO,
            scale,
            [10., 20.].into_iter(),
        )
    };
    for (x, base) in [(1., 0), (10., 0), (11., 1), (21., 2)] {
        assert_eq!(level(x, 1.), base);
        assert_eq!(cascade_lod(base, 0, true), usize::from(base));
        assert_eq!(cascade_lod(base, 1, true), usize::from(base.max(1)));
        assert_eq!(cascade_lod(base, 2, true), 2);
        assert_eq!(cascade_lod(level(x, 0.), 2, false), 0);
    }
    assert_eq!(level(11., 2.), 2);
    assert_eq!(
        crate::ShadowConfig3d {
            lod_distance_scale: f32::NAN,
            ..Default::default()
        }
        .resolved()
        .lod_distance_scale,
        1.
    );
}

#[test]
fn shadow_cull_compacts_only_dirty_cascades_and_preserves_atlas_indices() {
    assert_eq!(dirty_mask([1, 1, 0]), 0b011);
    assert_eq!(dirty_mask([1, 1, 1]), 0b111);
    for mask in 0..8 {
        let flags = std::array::from_fn(|i| u8::from(mask & (1 << i) != 0));
        let dirty = dirty_mask(flags);
        assert_eq!(dirty, mask);
        let layers: Vec<_> = (0..3)
            .filter(|i| dirty & (1 << i) != 0)
            .map(|i| compact_layer(dirty, i))
            .collect();
        assert_eq!(layers, (0..mask.count_ones()).collect::<Vec<_>>());
    }
    assert_eq!(compact_layer(u64::MAX, 63), 63);
}

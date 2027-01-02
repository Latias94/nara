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

#[test]
fn static_direct_lod_splits_staggered_reanchored_cascades_per_layer() {
    // Static MultiMesh instance at world Z = -5.0 with radius 1.0 and thresholds [10.0, 30.0].
    let bounds = Aabb3d::new(Vec3::new(-0.5, -0.5, -5.5), Vec3::new(0.5, 0.5, -4.5));
    let thresholds = [10.0f32, 30.0];
    // C0 re-anchored nearby (dist ~ 4.1 -> LOD 0), C1 still at older anchor (dist ~ 18.1 -> LOD 1),
    // C2 still at oldest anchor (dist ~ 44.1 -> LOD 2).
    let anchors = [
        Vec3::new(0.0, 0.0, 0.0),
        Vec3::new(0.0, 0.0, 14.0),
        Vec3::new(0.0, 0.0, 40.0),
    ];
    let lod_for = |layer: usize| distance_lod(bounds, anchors[layer], 1.0, thresholds.into_iter());

    let (buckets, len) = split_static_lod_masks(0b111, lod_for);
    assert_eq!(len, 3);
    assert_eq!(&buckets[..len], &[(0b001, 0), (0b010, 1), (0b100, 2)]);

    // Invariance to dirty-layer subset: layer 1 gets LOD 1 whether layer 0 is dirty or not!
    let (sub_buckets, sub_len) = split_static_lod_masks(0b011, lod_for);
    assert_eq!(sub_len, 2);
    assert_eq!(&sub_buckets[..sub_len], &[(0b001, 0), (0b010, 1)]);
    let (only_c1, only_c1_len) = split_static_lod_masks(0b010, lod_for);
    assert_eq!(only_c1_len, 1);
    assert_eq!(&only_c1[..only_c1_len], &[(0b010, 1)]);

    // Layers whose computed LOD matches coalesce into one mask!
    let coalesced_anchors = [
        Vec3::new(0.0, 0.0, 0.0),
        Vec3::new(0.0, 0.0, 2.0),
        Vec3::new(0.0, 0.0, 40.0),
    ];
    let (merged, merged_len) = split_static_lod_masks(0b111, |layer| {
        distance_lod(
            bounds,
            coalesced_anchors[layer],
            1.0,
            thresholds.into_iter(),
        )
    });
    assert_eq!(merged_len, 2);
    assert_eq!(&merged[..merged_len], &[(0b011, 0), (0b100, 2)]);

    // Emitting per-layer buckets for adjacent slots merges cleanly per layer in layer_spans_filtered.
    let mut spans = Vec::new();
    for slot in 0u32..2 {
        for &(mask, lod) in &buckets[..len] {
            spans.push(ShadowCommand {
                command: 0,
                visible_in: mask,
                base_lod: pack_span_lod(lod, StaticCascadeMask::ALL),
                slots: slot..slot + 1,
            });
        }
    }
    for (layer, expected_lod) in [(0, 0), (1, 1), (2, 2)] {
        let collected: Vec<_> =
            layer_spans_filtered(&spans, layer, false, Some(true), |_, l, _| l).collect();
        assert_eq!(collected, vec![(0, expected_lod, 0..2)]);
    }
}

#[test]
fn replacement_hold_caps_cascade_bias_below_terminal_lod() {
    let spans = [
        ShadowCommand {
            command: 0,
            visible_in: 0b111,
            // Near instance: companion still casts, so hold_replacement keeps cascade bias
            // below the terminal impostor LOD (level 2).
            base_lod: pack_span_lod_with_hold(0, StaticCascadeMask(0), true),
            slots: 0..1,
        },
        ShadowCommand {
            command: 0,
            visible_in: 0b111,
            // Far instance: companion stopped casting, so terminal impostor LOD (level 2) casts.
            base_lod: pack_span_lod_with_hold(2, StaticCascadeMask(0), false),
            slots: 1..2,
        },
    ];
    let effective = |_, lod: usize, hold: bool| {
        let max = 2usize;
        lod.min(if hold { max - 1 } else { max })
    };
    let cascade2: Vec<_> = layer_spans_filtered(&spans, 2, true, None, effective).collect();
    assert_eq!(cascade2, vec![(0, 1, 0..1), (0, 2, 1..2)]);
}

#[test]
fn projected_anchored_displacement_freezes_only_far_and_zero_opts_out() {
    let mask = StaticCascadeMask::anchored(0.28, 0.1, 3.);
    assert_eq!(mask, StaticCascadeMask(4));
    assert_eq!(
        StaticCascadeMask::anchored(0.31, 0.1, 3.),
        StaticCascadeMask(0)
    );
    assert_eq!(
        StaticCascadeMask::anchored(0., 0.1, 0.),
        StaticCascadeMask(0)
    );
    for base in 0..8 {
        for overlay in 0..8 {
            for source in 0..3 {
                let selected = if source == 2 { base } else { overlay };
                assert_eq!(
                    mask.active(base, overlay) & (1 << source),
                    selected & (1 << source)
                );
            }
        }
    }
}

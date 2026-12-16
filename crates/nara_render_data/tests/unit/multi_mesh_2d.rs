use super::*;
use nara_core::DeterministicRng;

thread_local! {
    pub(super) static EVALUATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[test]
fn multimesh_50k_appearance_reuses_chunks_and_geometry_only_rescans_touched_chunks() {
    let base = MultiMesh2dInstance::default();
    let mut data = MultiMesh2dInstances::new(vec![base; 50_000]).unwrap();
    assert_eq!(data.chunks.len(), 196);
    let original = data.clone();
    let tinted = MultiMesh2dInstance {
        color: Color::BLACK,
        uv_rect: TextureRegion::new(Vec2::ZERO, Vec2::splat(0.5)),
        custom_data: Vec4::ONE,
        ..base
    };
    EVALUATIONS.set(0);
    data.set_range(0, &[tinted]).unwrap();
    data.set_ranges(&[(49_999, &[tinted]), (255, &[tinted; 2])])
        .unwrap();
    assert_eq!(EVALUATIONS.get(), 0);
    assert!(Arc::ptr_eq(&original.chunks, &data.chunks));
    assert_eq!(data.bounds, original.bounds);
    let moved = MultiMesh2dInstance {
        translation: Vec2::splat(1000.0),
        ..base
    };
    data.set_range(256, &[moved]).unwrap();
    assert_eq!(EVALUATIONS.replace(0), 1 + 256);
    assert_eq!(
        data.local_bounds(Vec2::ONE).unwrap().max,
        Vec2::splat(1000.5)
    );
    data.set_ranges(&[
        (49_999, &[moved]),
        (256, &[base]),
        (300, &[moved]),
        (0, &[base]),
    ])
    .unwrap();
    assert_eq!(EVALUATIONS.replace(0), 3 + 256 + 80);
    data.set_ranges(&[(300, &[base]), (49_999, &[base])])
        .unwrap();
    assert_eq!(data.bounds, original.bounds);
    assert_eq!(
        original.local_bounds(Vec2::ONE).unwrap().max,
        Vec2::splat(0.5)
    );
}

#[test]
fn multimesh_invalid_edits_preserve_all_cached_state() {
    let base = MultiMesh2dInstance::default();
    let mut data = MultiMesh2dInstances::new(vec![base; 257]).unwrap();
    let original = data.clone();
    let moved = MultiMesh2dInstance {
        translation: Vec2::ONE,
        ..base
    };
    for bad in [
        MultiMesh2dInstance {
            translation: Vec2::NAN,
            ..base
        },
        MultiMesh2dInstance {
            rotation: f32::INFINITY,
            ..base
        },
        MultiMesh2dInstance {
            scale: Vec2::splat(f32::INFINITY),
            ..base
        },
        MultiMesh2dInstance {
            translation: Vec2::splat(f32::MAX),
            scale: Vec2::splat(f32::MAX),
            ..base
        },
        MultiMesh2dInstance {
            color: Color::rgb(1.0, f32::NAN, 0.0),
            ..base
        },
        MultiMesh2dInstance {
            uv_rect: TextureRegion::new(Vec2::ZERO, -Vec2::ONE),
            ..base
        },
        MultiMesh2dInstance {
            uv_rect: TextureRegion::new(Vec2::NAN, Vec2::ONE),
            ..base
        },
        MultiMesh2dInstance {
            custom_data: Vec4::splat(f32::NEG_INFINITY),
            ..base
        },
    ] {
        assert_eq!(
            data.set_ranges(&[(0, &[moved]), (255, &[base, bad])]),
            Err(MultiMesh2dInstancesError::InvalidInstance(256))
        );
        assert!(Arc::ptr_eq(&data.instances, &original.instances));
        assert!(Arc::ptr_eq(&data.chunks, &original.chunks));
        assert_eq!(data.bounds, original.bounds);
        assert_eq!(data.revision(), original.revision());
    }
}

#[test]
fn multimesh_chunk_reduction_matches_flat_rebuild_bit_for_bit() {
    let mut rng = DeterministicRng::from_seed(33);
    let bits = |v: Vec2| v.to_array().map(f32::to_bits);
    let bounds_bits = |b: InstanceBounds| {
        [
            b.unit.min,
            b.unit.max,
            b.centers.min,
            b.centers.max,
            b.max_x_axis,
            b.max_y_axis,
        ]
        .map(bits)
    };
    for len in [0, 1, 255, 256, 257, 1027] {
        let mut data =
            MultiMesh2dInstances::new(vec![MultiMesh2dInstance::default(); len]).unwrap();
        for iteration in 0..128 {
            let first = rng.next_u32_bounded(len as u32 + 1) as usize;
            let count = (len - first).min(rng.next_u32_bounded(32) as usize);
            let mut values = data.as_slice()[first..first + count].to_vec();
            for instance in &mut values {
                instance.color.r = rng.next_f32_unit();
                if iteration % 3 != 0 {
                    instance.translation =
                        Vec2::new(rng.range_f32(-20., 20.), rng.range_f32(-20., 20.));
                    instance.rotation = rng.range_f32(-7., 7.);
                    instance.scale = Vec2::new(rng.range_f32(-5., 5.), rng.range_f32(-5., 5.));
                }
            }
            data.set_ranges(&[(first, &values), (len, &[])]).unwrap();
            let flat = data
                .as_slice()
                .iter()
                .map(InstanceBounds::of)
                .reduce(InstanceBounds::union);
            assert_eq!(data.bounds.map(bounds_bits), flat.map(bounds_bits));
            let rebuilt = MultiMesh2dInstances::new(data.as_slice()).unwrap();
            for size in [Vec2::ZERO, Vec2::ONE, Vec2::new(0.25, -12.)] {
                let project = |mesh: &MultiMesh2dInstances| {
                    mesh.local_bounds(size).map(|b| [bits(b.min), bits(b.max)])
                };
                assert_eq!(project(&data), project(&rebuilt));
            }
        }
    }
}

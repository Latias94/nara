use nara_core::Vec4;
use nara_render_data::{
    MultiMesh2dInstance, MultiMesh2dInstances, MultiMesh2dInstancesError, MultiMesh3dInstance,
    MultiMesh3dInstances, MultiMesh3dInstancesError,
};

macro_rules! history_contract {
    ($name:ident, $storage:ident, $record:ident, $error:ident, $custom:ident) => {
        #[test]
        fn $name() {
            let base = $record::default();
            let changed = $record {
                $custom: Vec4::ONE,
                ..base
            };
            let mut data = $storage::new(vec![base; 50_000]).unwrap();
            let original = data.clone();
            let start = original.revision();
            data.set_range(200, &[changed]).unwrap();
            let second_reader = data.revision();
            data.set_range(201, &[changed]).unwrap();
            assert_eq!(data.dirty_range_since(start), 200..202);
            assert_eq!(
                data.dirty_spans_since(start).as_slice(),
                std::slice::from_ref(&(200..202))
            );
            assert_eq!(data.dirty_range_since(second_reader), 201..202);
            for index in 202..216 {
                data.set_range(index, &[changed]).unwrap();
            }
            assert_eq!(data.dirty_range_since(start), 200..216);
            assert_eq!(
                data.dirty_spans_since(start).as_slice(),
                std::slice::from_ref(&(200..216))
            );
            assert_eq!(original.as_slice()[200..216], [base; 16]);

            let mut fork = data.clone();
            let before_batch = fork.revision();
            fork.set_ranges(&[(49_999, &[changed]), (0, &[changed])])
                .unwrap();
            assert_eq!(fork.dirty_spans_since(before_batch), [0..1, 49_999..50_000]);
            assert_eq!(
                fork.dirty_spans_since(start),
                [0..1, 200..216, 49_999..50_000]
            );
            assert_eq!(fork.dirty_range_since(before_batch), 0..50_000);
            let after_batch = fork.revision();
            assert!(fork.dirty_spans_since(after_batch).is_empty());
            assert_eq!(fork.dirty_range_since(after_batch), 0..0);
            assert_eq!(data.dirty_range_since(after_batch), 0..50_000);
            assert_eq!(data.as_slice()[0], base);

            // Even a multi-span batch consumes just one slot in the 32-edit window.
            for index in 216..231 {
                fork.set_range(index, &[changed]).unwrap();
            }
            assert_eq!(
                fork.dirty_spans_since(start),
                [0..1, 200..231, 49_999..50_000]
            );
            fork.set_range(231, &[changed]).unwrap();
            assert_eq!(
                fork.dirty_spans_since(start).as_slice(),
                std::slice::from_ref(&(0..50_000))
            );
            assert_eq!(
                fork.dirty_spans_since(second_reader),
                [0..1, 201..232, 49_999..50_000]
            );
            assert_eq!(data.dirty_range_since(start), 200..216);
            assert_eq!(
                $storage::new(vec![base; 7])
                    .unwrap()
                    .dirty_range_since(start),
                0..7
            );

            let invalid = $record {
                $custom: Vec4::splat(f32::NAN),
                ..base
            };
            let saved = data.clone();
            assert_eq!(
                data.set_ranges(&[(3, &[changed]), (4, &[base, invalid]), (5, &[base])]),
                Err($error::InvalidInstance(5))
            );
            assert_eq!(
                data.set_ranges(&[(3, &[changed]), (usize::MAX, &[changed])]),
                Err($error::OutOfRange)
            );
            assert_eq!(data.set_range(50_001, &[]), Err($error::OutOfRange));
            data.set_ranges(&[]).unwrap();
            data.set_ranges(&[(50_000, &[]), (3, &[changed]), (3, &[base])])
                .unwrap();
            assert_eq!(saved.revision(), data.revision());
            assert!(std::ptr::eq(saved.as_slice(), data.as_slice()));
            data.set_ranges(&[
                (5, &[changed]),
                (1, &[changed; 3]),
                (2, &[base]),
                (4, &[changed]),
            ])
            .unwrap();
            assert_eq!(data.dirty_spans_since(saved.revision()), [1..2, 3..6]);
            assert_eq!(
                data.as_slice()[1..6],
                [changed, base, changed, changed, changed]
            );
            assert_eq!(saved.as_slice()[1..6], [base; 5]);
        }
    };
}

history_contract!(
    multimesh_2d_50k_transactions_and_snapshot_history,
    MultiMesh2dInstances,
    MultiMesh2dInstance,
    MultiMesh2dInstancesError,
    custom_data
);
history_contract!(
    multimesh_3d_50k_transactions_and_snapshot_history,
    MultiMesh3dInstances,
    MultiMesh3dInstance,
    MultiMesh3dInstancesError,
    custom
);

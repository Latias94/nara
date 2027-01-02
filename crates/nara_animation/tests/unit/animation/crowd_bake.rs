use super::*;

#[test]
fn build_uncompressed_skeletal_clip_round_trips_non_unit_non_uniform_and_negative_scales() {
    use prepose::{format, types::LocalPose};

    let unit_frames = vec![
        vec![
            nara_scene_data::spatial::Transform::from_translation(Vec3::new(1.0, 2.0, 3.0)),
            nara_scene_data::spatial::Transform::from_translation(Vec3::Y),
        ],
        vec![
            nara_scene_data::spatial::Transform::from_translation(Vec3::new(4.0, 5.0, 6.0)),
            nara_scene_data::spatial::Transform::from_translation(Vec3::Y * 2.0),
        ],
    ];
    let unit_clip = build_uncompressed_skeletal_clip(&unit_frames, 30, false).unwrap();
    let unit_view = prepose::ClipView::parse(unit_clip.as_bytes()).unwrap();
    assert_ne!(
        unit_view.header().optional_flags & format::optional_flags::ALL_STORED_SCALES_UNIT,
        0
    );
    assert_eq!(
        unit_view.header().required_features & format::required_features::HAS_ANIMATED_SCALE,
        0
    );

    let scaled_frames = vec![
        vec![
            nara_scene_data::spatial::Transform {
                translation: Vec3::new(0.25, -0.5, 1.0),
                rotation: Quat::from_rotation_y(0.3).normalize(),
                scale: Vec3::splat(2.0),
            },
            nara_scene_data::spatial::Transform {
                translation: Vec3::Y,
                rotation: Quat::IDENTITY,
                scale: Vec3::new(0.5, 2.5, 1.25),
            },
            nara_scene_data::spatial::Transform {
                translation: Vec3::Y,
                rotation: Quat::from_rotation_x(-0.4).normalize(),
                scale: Vec3::new(-1.0, 1.5, 1.0),
            },
        ],
        vec![
            nara_scene_data::spatial::Transform {
                translation: Vec3::new(1.0, 0.0, -2.0),
                rotation: Quat::from_rotation_z(0.6).normalize(),
                scale: Vec3::new(-2.0, 0.75, 1.5),
            },
            nara_scene_data::spatial::Transform {
                translation: Vec3::Y * 1.5,
                rotation: Quat::from_rotation_y(-0.2).normalize(),
                scale: Vec3::ONE,
            },
            nara_scene_data::spatial::Transform {
                translation: Vec3::Y,
                rotation: Quat::IDENTITY,
                scale: Vec3::new(3.0, -0.5, 2.0),
            },
        ],
    ];
    let scaled_clip =
        Arc::new(build_uncompressed_skeletal_clip(&scaled_frames, 10, false).unwrap());
    let view = prepose::ClipView::parse(scaled_clip.as_bytes()).unwrap();
    assert_eq!(
        view.header().optional_flags & format::optional_flags::ALL_STORED_SCALES_UNIT,
        0,
        "non-unit scale clip must NOT declare ALL_STORED_SCALES_UNIT"
    );
    assert_ne!(
        view.header().required_features & format::required_features::HAS_ANIMATED_SCALE,
        0
    );
    assert_ne!(
        view.header().optional_flags & format::optional_flags::HAS_NEGATIVE_SCALE,
        0
    );
    assert_eq!(
        view.header().optional_flags & format::optional_flags::UNIFORM_SCALE_ONLY,
        0
    );

    let binding = ClipBindingRef::Identity { joint_count: 3 };
    let mut pose = LocalPose::identity(3, true);
    for (frame_idx, expected_frame) in scaled_frames.iter().enumerate() {
        let t = frame_idx as f64 / 10.0;
        let sample_time = scaled_clip.sample_time(t).unwrap();
        view.sample_pose(sample_time, binding, None, &mut pose.as_mut())
            .unwrap();
        let pose_ref = pose.as_ref();
        for (j, expected) in expected_frame.iter().enumerate() {
            let sampled = pose_ref.transform(j);
            assert!(
                (sampled.translation - expected.translation).length() < 1e-6,
                "frame {frame_idx} joint {j} translation mismatch"
            );
            assert!(
                (sampled.scale - expected.scale).length() < 1e-6,
                "frame {frame_idx} joint {j} scale mismatch: got {:?}, expected {:?}",
                sampled.scale,
                expected.scale
            );
            assert!(
                sampled
                    .rotation
                    .abs_diff_eq(expected.orientation().normalize(), 1e-5)
                    || sampled
                        .rotation
                        .abs_diff_eq(-expected.orientation().normalize(), 1e-5),
                "frame {frame_idx} joint {j} rotation mismatch"
            );
        }
    }

    // Verify negative scale survives full SkinnedCrowdEvaluator FK and reflects determinant.
    let layout = build_chain_skeleton(3);
    let mut eval = SkinnedCrowdEvaluator::new(layout, CrowdLodPolicy::default()).unwrap();
    let clip_idx = eval.register_clip(scaled_clip).unwrap();
    let out = eval
        .evaluate(
            &[CrowdAgentAnimState {
                clip_index: clip_idx,
                time_seconds: 0.1,
                world_position: Vec3::ZERO,
                min_tier: Some(CrowdLodTier::Full),
                agent_id: Some(1),
            }],
            &[Vec3::ZERO],
        )
        .unwrap();
    // Frame 1 joint 0 has scale (-2.0, 0.75, 1.5) -> determinant = -2.25.
    assert!(
        (out.matrices[0].determinant() - (-2.25)).abs() < 1e-4,
        "expected reflected determinant -2.25, got {}",
        out.matrices[0].determinant()
    );
}

#[test]
fn malformed_frame_dimensions_and_nonfinite_transforms_are_rejected_before_packing() {
    use nara_scene_data::spatial::Transform;
    let rest = Transform::IDENTITY;
    for frames in [
        vec![],
        vec![vec![rest; 1 + usize::from(u16::MAX)]],
        vec![vec![rest], vec![]],
        vec![vec![rest]; 17],
        vec![vec![Transform {
            translation: Vec3::splat(f32::NAN),
            ..rest
        }]],
        vec![vec![Transform {
            rotation: Quat::from_xyzw(0., 0., 0., f32::INFINITY),
            ..rest
        }]],
        vec![vec![Transform {
            scale: Vec3::splat(f32::NEG_INFINITY),
            ..rest
        }]],
    ] {
        assert_eq!(
            build_uncompressed_skeletal_clip(&frames, 30, false),
            Err(CrowdEvalError::InvalidClipInput)
        );
    }
    assert_eq!(
        build_uncompressed_skeletal_clip(&[vec![rest]], 0, false),
        Err(CrowdEvalError::InvalidClipInput)
    );
}

#[test]
fn extreme_quantization_never_aliases_the_last_pose() {
    let clip = build_test_pclip(&rest_chain_frames(20), 10, false);
    let mut evaluator = SkinnedCrowdEvaluator::new(
        build_chain_skeleton(20),
        CrowdLodPolicy {
            lod2_quantized_fps: f32::MAX,
            ..Default::default()
        },
    )
    .unwrap();
    let end = clip.duration_secs_f64();
    let index = evaluator.register_clip(clip).unwrap();
    let (a, t) = evaluator.shared_cache_key(index, end * 0.5).unwrap();
    let (b, u) = evaluator.shared_cache_key(index, end).unwrap();
    assert_ne!(a, b);
    assert_eq!(t, end * 0.5);
    assert_eq!(u, end);
}

#[test]
fn overflow_in_fk_does_not_commit_history_or_cache() {
    let mut frames = rest_chain_frames(20);
    for frame in &mut frames {
        for t in frame {
            t.scale = Vec3::splat(1e12);
        }
    }
    let mut evaluator =
        SkinnedCrowdEvaluator::new(build_chain_skeleton(20), CrowdLodPolicy::default()).unwrap();
    let clip_index = evaluator
        .register_clip(build_test_pclip(&frames, 10, true))
        .unwrap();
    for distance in [0., 30., 90.] {
        let agent = CrowdAgentAnimState {
            clip_index,
            world_position: Vec3::X * distance,
            time_seconds: 0.,
            min_tier: None,
            agent_id: Some(0),
        };
        assert_eq!(
            evaluator.evaluate(&[agent], &[Vec3::ZERO]),
            Err(CrowdEvalError::Lod(SkeletalLodError::NonFiniteMatrix))
        );
        assert_eq!(evaluator.tick, 0);
        assert_eq!(evaluator.shared_cache_len(), 0);
        assert!(evaluator.prev_agent_palettes.is_none());
    }
}

#[test]
#[cfg(all(feature = "runtime", not(target_arch = "wasm32")))]
fn parallel_chunks_match_serial_bits_across_history_and_cache_gaps() {
    use nara_app::tasks::{ComputeTaskPool, TaskPoolBuilder};

    ComputeTaskPool::get_or_init(|| TaskPoolBuilder::new().num_threads(2).build());
    let (mut parallel, fast, far) = mixed_tier_fixture();
    let (mut serial, _, _) = mixed_tier_fixture();
    for tick in 0..4 {
        // 96 distinct Full jobs alone cross the chunk boundary every frame.
        // Interleave staggered FastLane slots and two resident SharedCache slots.
        let agents: Vec<_> = (0..192)
            .map(|i| {
                let time_seconds = f64::from(i + tick * 2) / 2048.;
                match i % 4 {
                    1 => CrowdAgentAnimState {
                        time_seconds,
                        agent_id: Some((i / 4) as u64),
                        ..fast
                    },
                    3 => CrowdAgentAnimState {
                        time_seconds: f64::from(i % 8) / 32.,
                        ..far
                    },
                    _ => CrowdAgentAnimState {
                        world_position: Vec3::ZERO,
                        time_seconds,
                        ..fast
                    },
                }
            })
            .collect();
        let actual = parallel.evaluate(&agents, &[Vec3::ZERO]).unwrap();
        let expected = serial.evaluate_sequential(&agents, &[Vec3::ZERO]).unwrap();
        assert!(parallel.scratch.job_count() >= 96);
        assert_eq!(parallel.scratch.job_count(), serial.scratch.job_count());
        assert!(parallel.workers.len() >= 2);
        assert_eq!(serial.workers.len(), 1);
        assert_eq!(
            actual.staggered_reused_count,
            if tick == 0 { 0 } else { 24 }
        );
        assert_eq!(actual.cache_misses, if tick == 0 { 2 } else { 0 });
        assert_eq!(actual, expected);
        for (index, (a, b)) in actual
            .matrices
            .iter()
            .zip(expected.matrices.iter())
            .enumerate()
        {
            assert_eq!(
                a.to_cols_array().map(f32::to_bits),
                b.to_cols_array().map(f32::to_bits),
                "tick {tick}, matrix {index}"
            );
        }
    }
}

#[test]
fn simultaneous_cache_evictions_replay_the_same_slots_and_hits() {
    let layout = build_chain_skeleton(20);
    let clip = build_test_pclip(&rest_chain_frames(20), 10, true);
    let policy = CrowdLodPolicy {
        max_shared_cache_entries: 2,
        lod2_quantized_fps: 30.,
        ..Default::default()
    };
    let mut a = SkinnedCrowdEvaluator::new(layout.clone(), policy).unwrap();
    let mut b = SkinnedCrowdEvaluator::new(layout, policy).unwrap();
    a.register_clip(clip.clone()).unwrap();
    b.register_clip(clip).unwrap();
    let mut agents: Vec<_> = (0..320)
        .map(|i| CrowdAgentAnimState {
            clip_index: 0,
            world_position: Vec3::X * if i % 2 == 0 { 100. } else { 30. },
            min_tier: None,
            agent_id: Some(i),
            time_seconds: (i % 7) as f64 / 30. + 0.001,
        })
        .collect();
    for tick in 0..8 {
        let actual = a.evaluate(&agents, &[Vec3::ZERO]).unwrap();
        let expected = b.evaluate_sequential(&agents, &[Vec3::ZERO]).unwrap();
        assert_eq!(actual, expected);
        // A hit includes reuse within this batch as well as retained entries from earlier ticks.
        let misses = if tick == 0 { 7 } else { 5 };
        assert_eq!(actual.cache_misses, misses);
        assert_eq!(actual.cache_hits, 160 - misses);
        assert_eq!(a.shared_cache_len(), 2);
        for frame in [5, 6] {
            let key = a.shared_cache_key(0, frame as f64 / 30. + 0.001).unwrap().0;
            assert!(a.shared_cache.contains_key(&key));
        }
        agents.rotate_left(2);
    }
}

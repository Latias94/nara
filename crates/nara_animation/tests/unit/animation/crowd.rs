use super::runtime::{matrix_len, matrix_storage};
use super::*;
use nara_asset::model::{SkeletonAsset, SkeletonJoint};
use nara_core::Quat;
use prepose::{ClipBinding, MissingJointPolicy};

fn build_chain_skeleton(joint_count: usize) -> Arc<CompiledSkinLayout> {
    let mut joints = Vec::with_capacity(joint_count);
    for i in 0..joint_count {
        let local = if i == 0 {
            Affine3A::IDENTITY
        } else {
            Affine3A::from_translation(Vec3::Y)
        };
        let world_bind = Affine3A::from_translation(Vec3::Y * i as f32);
        joints.push(SkeletonJoint {
            name: format!("joint_{i}"),
            parent: i.checked_sub(1).map(|p| p as u32),
            local_transform: local,
            inverse_bind: world_bind.inverse(),
        });
    }
    let skeleton = SkeletonAsset::new(joints).unwrap();
    Arc::new(CompiledSkinLayout::try_from_skeleton(&skeleton).unwrap())
}

fn build_test_pclip(
    frames: &[Vec<prepose::Transform>],
    fps: u32,
    looping: bool,
) -> Arc<SkeletalClipAsset> {
    let frames: Vec<_> = frames
        .iter()
        .map(|frame| {
            frame
                .iter()
                .copied()
                .map(crate::skeletal_clip::prepose_to_nara_transform)
                .collect()
        })
        .collect();
    Arc::new(build_uncompressed_skeletal_clip(&frames, fps, looping).unwrap())
}

fn rest_chain_frames(joint_count: usize) -> Vec<Vec<prepose::Transform>> {
    let rest: Vec<prepose::Transform> = (0..joint_count)
        .map(|i| {
            prepose::Transform::new(
                if i == 0 { Vec3::ZERO } else { Vec3::Y },
                Quat::IDENTITY,
                Vec3::ONE,
            )
        })
        .collect();
    let mut f1 = rest.clone();
    f1[0].rotation = Quat::from_rotation_z(0.5);
    f1[10].rotation = Quat::from_rotation_x(0.4);
    if joint_count > 18 {
        f1[18].translation = Vec3::new(9.0, 1.0, 0.0);
    }
    let mut f2 = rest.clone();
    f2[0].rotation = Quat::from_rotation_z(-0.35);
    f2[5].rotation = Quat::from_rotation_y(0.6);
    vec![rest, f1, f2]
}

#[test]
fn lod_tiers_preserve_full_palette_length_and_stagger_and_dedup_cache() {
    let joint_count = 20;
    let layout = build_chain_skeleton(joint_count);
    let frames = rest_chain_frames(joint_count);
    let clip = build_test_pclip(&frames, 10, true);

    let policy = CrowdLodPolicy {
        lod1_distance: 20.0,
        lod2_distance: 50.0,
        lod1_active_bones: 16,
        lod1_stagger_divisor: 2,
        lod2_quantized_fps: 10.0,
        ..Default::default()
    };
    let mut eval = SkinnedCrowdEvaluator::new(layout, policy).unwrap();
    let clip_idx = eval.register_clip(clip).unwrap();
    assert_eq!(eval.fast_lane_active_joints().len(), 16);

    // Agent 0: LOD0 (near), Agent 1 & 2: LOD1 (mid), Agents 3..103: LOD2 (far, sharing frames).
    let mut agents = vec![
        CrowdAgentAnimState {
            clip_index: clip_idx,
            time_seconds: 0.1,
            world_position: Vec3::new(0.0, 0.0, 5.0),
            min_tier: None,
            agent_id: Some(0),
        },
        CrowdAgentAnimState {
            clip_index: clip_idx,
            time_seconds: 0.1,
            world_position: Vec3::new(0.0, 0.0, 30.0),
            min_tier: None,
            agent_id: Some(1),
        },
        CrowdAgentAnimState {
            clip_index: clip_idx,
            time_seconds: 0.1,
            world_position: Vec3::new(0.0, 0.0, 35.0),
            min_tier: None,
            agent_id: Some(2),
        },
    ];
    for i in 0..100 {
        agents.push(CrowdAgentAnimState {
            clip_index: clip_idx,
            time_seconds: (i % 3) as f64 * 0.1,
            world_position: Vec3::new(0.0, 0.0, 90.0),
            min_tier: None,
            agent_id: Some(3 + i as u64),
        });
    }

    let out0 = eval.evaluate(&agents, &[Vec3::ZERO]).unwrap();
    assert_eq!(out0.joints_per_instance, joint_count as u32);
    assert_eq!(out0.tier_counts, [1, 2, 100]);
    assert_eq!(out0.shared_palette_count, 3);
    assert_eq!(out0.unique_palette_count, 1);
    assert_eq!(out0.matrices.len(), 4 * joint_count);
    assert_eq!(out0.instance_palette_slots.len(), 103);

    // LOD0 includes joint 18's animated offset (+9 X); LOD1 keeps joint 18 rigidly attached
    // to ancestor while STILL writing all 20 matrices!
    let lod0_slot = out0.instance_palette_slots[0] as usize;
    let lod1_slot = out0.instance_palette_slots[1] as usize;
    let lod0_j18 = out0.matrices[lod0_slot * joint_count + 18];
    let lod1_j18 = out0.matrices[lod1_slot * joint_count + 18];
    assert!(
        (lod0_j18.w_axis - lod1_j18.w_axis).length() > 5.0,
        "LOD0 must animate bone 18 while LOD1 holds it at rest relative to active parent"
    );
    assert!(lod1_j18.is_finite());

    // Advance time on tick 1: half of LOD1 agents reuse previous palette via stagger; LOD2
    // shared frames hit resident cache with 0 misses.
    agents[1].time_seconds = 0.2;
    agents[2].time_seconds = 0.2;
    let out1 = eval.evaluate(&agents, &[Vec3::ZERO]).unwrap();
    assert_eq!(out1.staggered_reused_count, 1);
    assert_eq!(out1.cache_misses, 0);
    assert_eq!(out1.cache_hits, 100);
}

#[test]
fn multi_view_precision_picks_highest_tier_across_views() {
    let layout = build_chain_skeleton(20);
    let clip = build_test_pclip(&rest_chain_frames(20), 10, true);
    let policy = CrowdLodPolicy {
        lod1_distance: 20.0,
        lod2_distance: 50.0,
        ..Default::default()
    };
    let mut eval = SkinnedCrowdEvaluator::new(layout, policy).unwrap();
    let clip_idx = eval.register_clip(clip).unwrap();
    let agent = CrowdAgentAnimState {
        clip_index: clip_idx,
        time_seconds: 0.1,
        world_position: Vec3::new(100.0, 0.0, 0.0),
        min_tier: None,
        agent_id: Some(0),
    };
    // Far from view 0 (100m -> LOD2), near view 1 (4m -> LOD0) => must evaluate at LOD0.
    let out = eval
        .evaluate(&[agent], &[Vec3::ZERO, Vec3::new(96.0, 0.0, 0.0)])
        .unwrap();
    assert_eq!(out.tier_counts, [1, 0, 0]);
}

#[test]
fn shared_cache_key_distinguishes_all_six_dimensions() {
    let layout_a = build_chain_skeleton(20);
    let mut mapped_tracks: Vec<u16> = (0..20).collect();
    mapped_tracks.swap(1, 2);
    let layout_mapped = Arc::new(
        CompiledSkinLayout::try_from_skeleton(
            &SkeletonAsset::new(
                (0usize..20)
                    .map(|i| SkeletonJoint {
                        name: format!("joint_{i}"),
                        parent: i.checked_sub(1).map(|p| p as u32),
                        local_transform: if i == 0 {
                            Affine3A::IDENTITY
                        } else {
                            Affine3A::from_translation(Vec3::Y)
                        },
                        inverse_bind: Affine3A::from_translation(Vec3::Y * i as f32).inverse(),
                    })
                    .collect(),
            )
            .unwrap(),
        )
        .unwrap()
        .with_clip_binding(ClipBinding::Mapped {
            target_joint_count: 20,
            track_to_joint: mapped_tracks.into_boxed_slice(),
            missing_policy: MissingJointPolicy::FillRest,
            coverage_mask: Box::from([]),
        })
        .unwrap(),
    );
    let clip_a = build_test_pclip(&rest_chain_frames(20), 10, true);
    let mut frames_b = rest_chain_frames(20);
    frames_b[1][0].rotation = Quat::from_rotation_y(0.9);
    let clip_b = build_test_pclip(&frames_b, 10, true);

    let base_policy = CrowdLodPolicy::default();
    let mut eval_a = SkinnedCrowdEvaluator::new(layout_a.clone(), base_policy).unwrap();
    let c_a = eval_a.register_clip(clip_a.clone()).unwrap();
    let c_b = eval_a.register_clip(clip_b).unwrap();
    let (k_base, _) = eval_a.shared_cache_key(c_a, 0.0).unwrap();
    let (k_frame, _) = eval_a.shared_cache_key(c_a, 0.1).unwrap();
    let (k_clip, _) = eval_a.shared_cache_key(c_b, 0.0).unwrap();

    let mut eval_mapped = SkinnedCrowdEvaluator::new(layout_mapped, base_policy).unwrap();
    let c_m = eval_mapped.register_clip(clip_a.clone()).unwrap();
    let (k_binding, _) = eval_mapped.shared_cache_key(c_m, 0.0).unwrap();

    let mut eval_active = SkinnedCrowdEvaluator::new(
        layout_a.clone(),
        CrowdLodPolicy {
            lod1_active_bones: 12,
            ..base_policy
        },
    )
    .unwrap();
    let c_act = eval_active.register_clip(clip_a.clone()).unwrap();
    let (k_active, _) = eval_active.shared_cache_key(c_act, 0.0).unwrap();

    let mut eval_scale = SkinnedCrowdEvaluator::new(
        layout_a,
        CrowdLodPolicy {
            scale_inheritance: ScaleInheritance::IgnoreParentScale,
            ..base_policy
        },
    )
    .unwrap();
    let c_sc = eval_scale.register_clip(clip_a).unwrap();
    let (k_scale, _) = eval_scale.shared_cache_key(c_sc, 0.0).unwrap();

    assert_ne!(k_base.quantized_frame, k_frame.quantized_frame);
    assert_ne!(k_base.clip_id, k_clip.clip_id);
    assert_ne!(k_base.clip_binding_id, k_binding.clip_binding_id);
    assert_ne!(k_base.active_set_id, k_active.active_set_id);
    assert_ne!(k_base.scale_inheritance, k_scale.scale_inheritance);
    assert_ne!(k_base, k_frame);
    assert_ne!(k_base, k_clip);
    assert_ne!(k_base, k_binding);
    assert_ne!(k_base, k_active);
    assert_ne!(k_base, k_scale);
}

#[test]
fn parallel_evaluation_matches_sequential_bit_for_bit() {
    let layout = build_chain_skeleton(20);
    let clip = build_test_pclip(&rest_chain_frames(20), 15, true);
    let policy = CrowdLodPolicy {
        lod1_distance: 15.0,
        lod2_distance: 40.0,
        lod1_stagger_divisor: 1,
        lod2_quantized_fps: 15.0,
        ..Default::default()
    };
    let mut eval_par = SkinnedCrowdEvaluator::new(layout.clone(), policy).unwrap();
    let mut eval_seq = SkinnedCrowdEvaluator::new(layout, policy).unwrap();
    let c_par = eval_par.register_clip(clip.clone()).unwrap();
    let c_seq = eval_seq.register_clip(clip).unwrap();

    let agents: Vec<CrowdAgentAnimState> = (0..320)
        .map(|i| CrowdAgentAnimState {
            clip_index: c_par,
            time_seconds: (i as f64) * 0.0073,
            world_position: Vec3::new(0.0, 0.0, (i % 60) as f32),
            min_tier: None,
            agent_id: Some(i as u64),
        })
        .collect();
    let _ = c_seq;

    let out_par = eval_par.evaluate(&agents, &[Vec3::ZERO]).unwrap();
    let out_seq = eval_seq
        .evaluate_sequential(&agents, &[Vec3::ZERO])
        .unwrap();
    assert_eq!(out_par.joints_per_instance, out_seq.joints_per_instance);
    assert_eq!(
        out_par.instance_palette_slots,
        out_seq.instance_palette_slots
    );
    assert_eq!(out_par.tier_counts, out_seq.tier_counts);
    assert_eq!(out_par.matrices.len(), out_seq.matrices.len());
    for (idx, (a, b)) in out_par
        .matrices
        .iter()
        .zip(out_seq.matrices.iter())
        .enumerate()
    {
        assert_eq!(
            a.to_cols_array().map(f32::to_bits),
            b.to_cols_array().map(f32::to_bits),
            "matrix mismatch at index {idx}"
        );
    }
}

#[test]
fn shared_cache_key_and_evaluation_distinguish_quantized_fps() {
    let joint_count = 8;
    let layout = build_chain_skeleton(joint_count);
    // 5-frame clip at 20 fps (0.00, 0.05, 0.10, 0.15, 0.20s) with distinct poses at 0.05 vs 0.10s.
    let mut frames = Vec::new();
    for f in 0..5 {
        let mut frame: Vec<nara_scene_data::spatial::Transform> = (0..joint_count)
            .map(|i| nara_scene_data::spatial::Transform {
                translation: if i == 0 { Vec3::ZERO } else { Vec3::Y },
                rotation: Quat::IDENTITY,
                scale: Vec3::ONE,
            })
            .collect();
        frame[0].translation = Vec3::new(f as f32 * 3.0, 0.0, 0.0);
        frame[1].rotation = Quat::from_rotation_z(f as f32 * 0.25);
        frames.push(frame);
    }
    let clip = Arc::new(build_uncompressed_skeletal_clip(&frames, 20, true).unwrap());
    let mut policy = CrowdLodPolicy {
        lod1_distance: 10.0,
        lod2_distance: 20.0,
        lod1_active_bones: joint_count,
        lod2_quantized_fps: 10.0,
        ..Default::default()
    };
    let mut eval = SkinnedCrowdEvaluator::new(layout, policy).unwrap();
    let clip_idx = eval.register_clip(clip).unwrap();

    let (key_10, t_10) = eval.shared_cache_key(clip_idx, 0.10).unwrap();
    assert_eq!(key_10.quantized_frame, 1);
    assert!((t_10 - 0.10).abs() < 1e-9);

    let agent_10 = CrowdAgentAnimState {
        clip_index: clip_idx,
        time_seconds: 0.10,
        world_position: Vec3::new(0.0, 0.0, 50.0),
        min_tier: None,
        agent_id: Some(1),
    };
    let out_10 = eval.evaluate(&[agent_10], &[Vec3::ZERO]).unwrap();
    assert_eq!(out_10.cache_misses, 1);
    assert_eq!(out_10.cache_hits, 0);
    // Frame 2 of 20fps clip (t=0.10s) translates root by +6.0 X.
    assert!((out_10.matrices[0].w_axis.x - 6.0).abs() < 1e-4);

    // Switch policy to 20fps and sample t=0.05s: quantized_frame is ALSO 1,
    // but quantized_fps_bits differs so it must NOT hit the stale 10fps pose!
    policy.lod2_quantized_fps = 20.0;
    eval.set_policy(policy).unwrap();
    let (key_20, t_20) = eval.shared_cache_key(clip_idx, 0.05).unwrap();
    assert_eq!(key_20.quantized_frame, 1);
    assert!((t_20 - 0.05).abs() < 1e-9);
    assert_ne!(key_10, key_20);

    let agent_20 = CrowdAgentAnimState {
        time_seconds: 0.05,
        ..agent_10
    };
    let out_20 = eval.evaluate(&[agent_20], &[Vec3::ZERO]).unwrap();
    assert_eq!(out_20.cache_misses, 1);
    assert_eq!(out_20.cache_hits, 0);
    // Frame 1 of 20fps clip (t=0.05s) translates root by +3.0 X (NOT +6.0!).
    assert!(
        (out_20.matrices[0].w_axis.x - 3.0).abs() < 1e-4,
        "expected t=0.05s root X=3.0, got {}",
        out_20.matrices[0].w_axis.x
    );
}

#[path = "crowd_bake.rs"]
mod bake;

#[test]
fn lod1_stagger_invalidates_on_agent_swap_clip_change_and_policy_change() {
    let joint_count = 20;
    let layout = build_chain_skeleton(joint_count);

    let make_clip = |x_offset: f32| {
        let mut frames = Vec::new();
        for f in 0..3 {
            let mut frame: Vec<nara_scene_data::spatial::Transform> = (0..joint_count)
                .map(|i| nara_scene_data::spatial::Transform {
                    translation: if i == 0 { Vec3::ZERO } else { Vec3::Y },
                    rotation: Quat::IDENTITY,
                    scale: Vec3::ONE,
                })
                .collect();
            frame[0].translation = Vec3::new(x_offset + f as f32, 0.0, 0.0);
            frames.push(frame);
        }
        Arc::new(build_uncompressed_skeletal_clip(&frames, 10, true).unwrap())
    };
    let clip_a = make_clip(0.0);
    let clip_b = make_clip(100.0);

    let mut policy = CrowdLodPolicy {
        lod1_distance: 10.0,
        lod2_distance: 80.0,
        lod1_active_bones: 16,
        lod1_stagger_divisor: 2,
        ..Default::default()
    };
    let mut eval = SkinnedCrowdEvaluator::new(layout, policy).unwrap();
    let c_a = eval.register_clip(clip_a).unwrap();
    let c_b = eval.register_clip(clip_b).unwrap();

    let agent_a = CrowdAgentAnimState {
        clip_index: c_a,
        time_seconds: 0.0,
        world_position: Vec3::new(0.0, 0.0, 30.0),
        min_tier: None,
        agent_id: Some(100),
    };
    let agent_b = CrowdAgentAnimState {
        clip_index: c_b,
        time_seconds: 0.0,
        world_position: Vec3::new(0.0, 0.0, 30.0),
        min_tier: None,
        agent_id: Some(201),
    };

    // Tick 0: cold evaluation of both LOD1 agents.
    let out0 = eval.evaluate(&[agent_a, agent_b], &[Vec3::ZERO]).unwrap();
    assert_eq!(out0.staggered_reused_count, 0);
    assert!((out0.matrices[0].w_axis.x - 0.0).abs() < 1e-4);
    assert!((out0.matrices[joint_count].w_axis.x - 100.0).abs() < 1e-4);

    // Tick 1: swap agents keeping total count == 2 -> neither may reuse the other's history!
    let out1 = eval.evaluate(&[agent_b, agent_a], &[Vec3::ZERO]).unwrap();
    assert_eq!(
        out1.staggered_reused_count, 0,
        "swapped agents must force immediate re-evaluation"
    );
    assert!((out1.matrices[0].w_axis.x - 100.0).abs() < 1e-4);
    assert!((out1.matrices[joint_count].w_axis.x - 0.0).abs() < 1e-4);

    // Tick 2: steady order advances time -> exactly one agent (100 vs 201 parity) staggers.
    let mut stable = [
        CrowdAgentAnimState {
            time_seconds: 0.1,
            ..agent_b
        },
        CrowdAgentAnimState {
            time_seconds: 0.1,
            ..agent_a
        },
    ];
    let out2 = eval.evaluate(&stable, &[Vec3::ZERO]).unwrap();
    assert_eq!(out2.staggered_reused_count, 1);

    // Tick 3: switch clips on both agents -> must force immediate re-evaluation (0 reused).
    stable[0].clip_index = c_a;
    stable[1].clip_index = c_b;
    let out3 = eval.evaluate(&stable, &[Vec3::ZERO]).unwrap();
    assert_eq!(
        out3.staggered_reused_count, 0,
        "changing clip_index must invalidate staggered history immediately"
    );
    assert!((out3.matrices[0].w_axis.x - 1.0).abs() < 1e-4);
    assert!((out3.matrices[joint_count].w_axis.x - 101.0).abs() < 1e-4);

    // Policy active-bone change invalidates staggered history.
    policy.lod1_active_bones = 12;
    eval.set_policy(policy).unwrap();
    assert_eq!(eval.prev_agent_count, 0);
    let out4 = eval.evaluate(&stable, &[Vec3::ZERO]).unwrap();
    assert_eq!(out4.staggered_reused_count, 0);

    // Policy scale-inheritance change invalidates staggered history.
    policy.scale_inheritance = ScaleInheritance::IgnoreParentScale;
    eval.set_policy(policy).unwrap();
    let out5 = eval.evaluate(&stable, &[Vec3::ZERO]).unwrap();
    assert_eq!(out5.staggered_reused_count, 0);
}

#[test]
fn non_looping_short_clip_reaches_exact_final_pose_at_duration() {
    let joint_count = 6;
    let layout = build_chain_skeleton(joint_count);
    let rest: Vec<nara_scene_data::spatial::Transform> = (0..joint_count)
        .map(|i| nara_scene_data::spatial::Transform {
            translation: if i == 0 { Vec3::ZERO } else { Vec3::Y },
            rotation: Quat::IDENTITY,
            scale: Vec3::ONE,
        })
        .collect();
    let mut final_frame = rest.clone();
    final_frame[0].translation = Vec3::new(7.5, 0.0, 0.0);
    // 2-frame non-looping 60fps clip: duration = 1/60s (~0.01667s) < 0.5 / 15fps (~0.0333s)!
    let short_clip =
        Arc::new(build_uncompressed_skeletal_clip(&[rest, final_frame], 60, false).unwrap());
    let duration = short_clip.duration_secs_f64();
    assert!(duration < 0.5 / 15.0);

    let policy = CrowdLodPolicy {
        lod1_distance: 10.0,
        lod2_distance: 20.0,
        lod1_active_bones: joint_count,
        lod2_quantized_fps: 15.0,
        ..Default::default()
    };
    let mut eval = SkinnedCrowdEvaluator::new(layout, policy).unwrap();
    let clip_idx = eval.register_clip(short_clip).unwrap();

    let (key_start, t_start) = eval.shared_cache_key(clip_idx, 0.0).unwrap();
    let (key_end, t_end) = eval.shared_cache_key(clip_idx, duration).unwrap();
    let (key_past, t_past) = eval.shared_cache_key(clip_idx, duration + 2.0).unwrap();
    assert_ne!(key_start, key_end);
    assert_eq!(key_end, key_past);
    assert_eq!(key_end.quantized_frame, NON_LOOPING_END_FRAME);
    assert_eq!(t_start, 0.0);
    assert_eq!(t_end, duration);
    assert_eq!(t_past, duration);

    let out = eval
        .evaluate(
            &[
                CrowdAgentAnimState {
                    clip_index: clip_idx,
                    time_seconds: 0.0,
                    world_position: Vec3::new(0.0, 0.0, 50.0),
                    min_tier: None,
                    agent_id: Some(0),
                },
                CrowdAgentAnimState {
                    clip_index: clip_idx,
                    time_seconds: duration,
                    world_position: Vec3::new(0.0, 0.0, 50.0),
                    min_tier: None,
                    agent_id: Some(1),
                },
                CrowdAgentAnimState {
                    clip_index: clip_idx,
                    time_seconds: duration + 5.0,
                    world_position: Vec3::new(0.0, 0.0, 50.0),
                    min_tier: None,
                    agent_id: Some(2),
                },
            ],
            &[Vec3::ZERO],
        )
        .unwrap();
    assert_eq!(out.shared_palette_count, 2);
    let s0 = out.instance_palette_slots[0] as usize;
    let s1 = out.instance_palette_slots[1] as usize;
    let s2 = out.instance_palette_slots[2] as usize;
    assert_ne!(s0, s1);
    assert_eq!(s1, s2);
    assert!((out.matrices[s0 * joint_count].w_axis.x - 0.0).abs() < 1e-4);
    assert!((out.matrices[s1 * joint_count].w_axis.x - 7.5).abs() < 1e-4);
}

#[test]
fn shared_cache_strictly_enforces_max_entries_including_zero() {
    let joint_count = 12;
    let layout = build_chain_skeleton(joint_count);
    let clip = build_test_pclip(&rest_chain_frames(joint_count), 10, true);

    // Case 1: max_shared_cache_entries == 0 retains ZERO cross-frame entries while still
    // deduplicating within the current frame.
    let mut policy = CrowdLodPolicy {
        lod1_distance: 10.0,
        lod2_distance: 20.0,
        lod2_quantized_fps: 10.0,
        max_shared_cache_entries: 0,
        ..Default::default()
    };
    let mut eval = SkinnedCrowdEvaluator::new(layout.clone(), policy).unwrap();
    let clip_idx = eval.register_clip(clip.clone()).unwrap();
    let agents: Vec<CrowdAgentAnimState> = (0..6)
        .map(|i| CrowdAgentAnimState {
            clip_index: clip_idx,
            time_seconds: (i % 3) as f64 * 0.1,
            world_position: Vec3::new(0.0, 0.0, 50.0),
            min_tier: None,
            agent_id: Some(i as u64),
        })
        .collect();
    let out0 = eval.evaluate(&agents, &[Vec3::ZERO]).unwrap();
    assert_eq!(out0.shared_palette_count, 3);
    assert_eq!(out0.cache_misses, 3);
    assert_eq!(out0.cache_hits, 3);
    assert_eq!(eval.shared_cache_len(), 0);

    let out1 = eval.evaluate(&agents, &[Vec3::ZERO]).unwrap();
    assert_eq!(out1.cache_misses, 3);
    assert_eq!(eval.shared_cache_len(), 0);

    // Case 2: max_shared_cache_entries == 2 with 3 unique LOD2 frames in one tick returns
    // all 3 palettes for the frame, then evicts down to 2 cross-frame!
    policy.max_shared_cache_entries = 2;
    eval.set_policy(policy).unwrap();
    let out2 = eval.evaluate(&agents, &[Vec3::ZERO]).unwrap();
    assert_eq!(out2.shared_palette_count, 3);
    assert_eq!(out2.matrices.len(), 3 * joint_count);
    assert_eq!(eval.shared_cache_len(), 2);

    // Lowering max_shared_cache_entries via set_policy evicts immediately.
    policy.max_shared_cache_entries = 1;
    eval.set_policy(policy).unwrap();
    assert_eq!(eval.shared_cache_len(), 1);
}

#[test]
fn evaluator_enforces_max_256_skin_joints() {
    let layout_256 = build_chain_skeleton(256);
    let eval_256 = SkinnedCrowdEvaluator::new(layout_256, CrowdLodPolicy::default());
    assert!(eval_256.is_ok(), "256 joints must be accepted");

    let layout_257 = build_chain_skeleton(257);
    let err_257 = SkinnedCrowdEvaluator::new(layout_257, CrowdLodPolicy::default());
    assert!(
        matches!(err_257, Err(CrowdEvalError::InvalidPaletteLength)),
        "257 joints must be rejected with InvalidPaletteLength"
    );
}

#[test]
fn failed_evaluate_leaves_tick_and_stagger_history_unchanged() {
    let joint_count = 16;
    let layout = build_chain_skeleton(joint_count);
    let clip = build_test_pclip(&rest_chain_frames(joint_count), 10, true);
    let policy = CrowdLodPolicy {
        lod1_distance: 10.0,
        lod2_distance: 80.0,
        lod1_stagger_divisor: 2,
        ..Default::default()
    };
    let mut eval_err = SkinnedCrowdEvaluator::new(layout.clone(), policy).unwrap();
    let mut eval_ref = SkinnedCrowdEvaluator::new(layout, policy).unwrap();
    let c_err = eval_err.register_clip(clip.clone()).unwrap();
    let c_ref = eval_ref.register_clip(clip).unwrap();
    assert_eq!(c_err, c_ref);

    let tick0 = [
        CrowdAgentAnimState {
            clip_index: c_err,
            time_seconds: 0.0,
            world_position: Vec3::new(0.0, 0.0, 30.0),
            min_tier: None,
            agent_id: Some(0),
        },
        CrowdAgentAnimState {
            clip_index: c_err,
            time_seconds: 0.0,
            world_position: Vec3::new(0.0, 0.0, 35.0),
            min_tier: None,
            agent_id: Some(1),
        },
    ];
    let _ = eval_err.evaluate(&tick0, &[Vec3::ZERO]).unwrap();
    let _ = eval_ref.evaluate(&tick0, &[Vec3::ZERO]).unwrap();

    // Failed call 1 (same length, out-of-range clip on agent 1).
    let mut bad_same_len = tick0;
    bad_same_len[1].clip_index = 99;
    assert!(matches!(
        eval_err.evaluate(&bad_same_len, &[Vec3::ZERO]),
        Err(CrowdEvalError::ClipIndexOutOfRange {
            agent: 1,
            clip_index: 99,
            clip_count: 1
        })
    ));

    // Failed call 2 (different length, out-of-range clip on agent 3 -> must NOT wipe prev history!).
    let bad_diff_len = [
        tick0[0],
        tick0[1],
        tick0[0],
        CrowdAgentAnimState {
            clip_index: 42,
            ..tick0[1]
        },
    ];
    assert!(matches!(
        eval_err.evaluate(&bad_diff_len, &[Vec3::ZERO]),
        Err(CrowdEvalError::ClipIndexOutOfRange {
            agent: 3,
            clip_index: 42,
            clip_count: 1
        })
    ));

    // Corrected retry on tick 1 must match clean reference evaluator bit-for-bit!
    let tick1 = [
        CrowdAgentAnimState {
            time_seconds: 0.1,
            ..tick0[0]
        },
        CrowdAgentAnimState {
            time_seconds: 0.1,
            ..tick0[1]
        },
    ];
    let out_err = eval_err.evaluate(&tick1, &[Vec3::ZERO]).unwrap();
    let out_ref = eval_ref.evaluate(&tick1, &[Vec3::ZERO]).unwrap();
    assert_eq!(out_err.staggered_reused_count, 1);
    assert_eq!(out_err, out_ref);
}
#[test]
fn t10_stagger_tier_identity_and_shared_crowd_memory() {
    let mut eval = SkinnedCrowdEvaluator::new(
        build_chain_skeleton(20),
        CrowdLodPolicy {
            lod1_distance: 20.,
            lod2_distance: 50.,
            lod1_stagger_divisor: 2,
            lod1_active_bones: 16,
            ..Default::default()
        },
    )
    .unwrap();
    let clip_index = eval
        .register_clip(build_test_pclip(&rest_chain_frames(20), 10, true))
        .unwrap();
    let mut agent = CrowdAgentAnimState {
        agent_id: Some(0),
        clip_index,
        time_seconds: 0.1,
        world_position: Vec3::ZERO,
        min_tier: None,
    };
    let view = &[Vec3::ZERO];
    let full = eval.evaluate(&[agent], view).unwrap();
    assert!(eval.prev_agent_palettes.is_none());
    agent.world_position = 30. * Vec3::X;
    let fast = eval.evaluate(&[agent], view).unwrap();
    assert_eq!(fast.staggered_reused_count, 0);
    assert_ne!(fast.matrices[18], full.matrices[18]);
    assert_eq!(fast.matrices[17], full.matrices[17]);
    agent.agent_id = None;
    for _ in 0..3 {
        assert_eq!(
            eval.evaluate(&[agent], view)
                .unwrap()
                .staggered_reused_count,
            0
        );
    }
    for dist in [0., 30., 100.] {
        for time_seconds in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(matches!(
                eval.evaluate(
                    &[CrowdAgentAnimState {
                        time_seconds,
                        world_position: dist * Vec3::X,
                        ..agent
                    }],
                    view
                ),
                Err(CrowdEvalError::Sample(SampleError::InvalidTime))
            ));
        }
    }
    agent.world_position = 100. * Vec3::X;
    let output = eval.evaluate(&vec![agent; 50000], view).unwrap();
    assert_eq!(output.shared_palette_count, 1);
    assert!(eval.prev_agent_palettes.is_none());
    assert_eq!(
        matrix_len(usize::MAX, 2),
        Err(CrowdEvalError::MatrixCapacity)
    );
}

fn mixed_tier_fixture() -> (
    SkinnedCrowdEvaluator,
    CrowdAgentAnimState,
    CrowdAgentAnimState,
) {
    let mut eval = SkinnedCrowdEvaluator::new(
        build_chain_skeleton(20),
        CrowdLodPolicy {
            lod2_quantized_fps: 8.,
            ..Default::default()
        },
    )
    .unwrap();
    let frames = rest_chain_frames(20);
    let clip_index = eval
        .register_clip(build_test_pclip(&frames, 8, true))
        .unwrap();
    let fast = CrowdAgentAnimState {
        clip_index,
        time_seconds: 0.125,
        world_position: Vec3::X * 35.,
        min_tier: None,
        agent_id: None,
    };
    let far = CrowdAgentAnimState {
        world_position: Vec3::X * 90.,
        ..fast
    };
    (eval, fast, far)
}

#[test]
fn aliases_share_one_cold_job_and_no_warm_jobs_in_every_tier_order() {
    let (mut eval, fast, far) = mixed_tier_fixture();
    let alias = CrowdAgentAnimState {
        clip_index: eval
            .register_clip(build_test_pclip(&rest_chain_frames(20), 8, true))
            .unwrap(),
        ..far
    };
    assert_ne!(fast.clip_index, alias.clip_index);
    let views = &[Vec3::ZERO];
    let expected = eval.evaluate(&[fast], views).unwrap();
    for mut agents in [[fast, far, alias], [fast, alias, far]] {
        for _ in 0..3 {
            eval.reset();
            for misses in [1, 0] {
                let out = eval.evaluate(&agents, views).unwrap();
                assert_eq!(&*out.instance_palette_slots, &[0, 0, 0]);
                assert_eq!((out.unique_palette_count, out.shared_palette_count), (0, 1));
                assert_eq!(out.matrices, expected.matrices);
                assert_eq!((out.cache_hits, out.cache_misses), (2 - misses, misses));
                assert_eq!(eval.scratch.job_count(), misses);
                assert_eq!(eval.shared_cache_len(), 1);
            }
            agents.rotate_left(1);
        }
    }
}

#[test]
fn different_quantized_keys_for_one_sample_count_only_fresh_fk() {
    let (mut eval, fast, far) = mixed_tier_fixture();
    // One cache step is smaller than half of a 16-bit subframe at 8 fps.
    let fps = 4_194_304.;
    eval.set_policy(CrowdLodPolicy {
        lod2_quantized_fps: fps,
        ..eval.policy()
    })
    .unwrap();
    let adjacent = CrowdAgentAnimState {
        time_seconds: far.time_seconds + 1. / f64::from(fps),
        ..far
    };
    let views = &[Vec3::ZERO];
    for warm in [false, true] {
        eval.reset();
        if warm {
            eval.evaluate(&[far], views).unwrap();
        }
        let out = eval.evaluate(&[fast, adjacent, far], views).unwrap();
        let misses = usize::from(!warm);
        assert_eq!(eval.shared_cache_len(), 2);
        assert_eq!(out.total_palette_count(), 1);
        assert_eq!((out.cache_hits, out.cache_misses), (2 - misses, misses));
        assert_eq!(eval.scratch.job_count(), misses);
    }
}

#[test]
fn stagger_history_fills_cold_shared_key_without_a_miss_in_either_order() {
    let (mut eval, fast, far) = mixed_tier_fixture();
    let views = &[Vec3::ZERO];
    for index in 0..3 {
        eval.reset();
        let mut agents = [fast; 3];
        agents[index].agent_id = Some(0);
        let first = eval.evaluate(&agents, views).unwrap();
        assert_eq!(eval.shared_cache_len(), 0);
        agents[index].time_seconds = 0.25;
        agents[(index + 1) % 3] = far;
        let out = eval.evaluate(&agents, views).unwrap();
        assert_eq!(out.staggered_reused_count, 1);
        assert_eq!(out.matrices, first.matrices);
        assert_eq!((out.cache_hits, out.cache_misses), (1, 0));
        assert_eq!(eval.scratch.job_count(), 0);
        assert_eq!(eval.shared_cache_len(), 1);
        let warm = eval.evaluate(&[far], views).unwrap();
        assert_eq!(warm.matrices, first.matrices);
        assert_eq!(eval.scratch.job_count(), 0);
    }
}

#[test]
fn primary_reservation_failure_preserves_stagger_history_and_resident_cache() {
    let (mut eval, mut fast, far) = mixed_tier_fixture();
    fast.agent_id = Some(0);
    let views = &[Vec3::ZERO];
    let first = eval.evaluate(&[fast, far, far], views).unwrap();
    let meta = eval.prev_agent_meta.clone();
    let key = eval
        .shared_cache_key(far.clip_index, far.time_seconds)
        .unwrap()
        .0;
    let cached = eval.shared_cache[&key].matrices.clone();
    fast.time_seconds = 0.25;
    let agents = [
        fast,
        far,
        CrowdAgentAnimState {
            time_seconds: 0.25,
            ..far
        },
    ];
    let result = eval.evaluate_frame(&agents, views, false, &mut Default::default(), |len| {
        assert_eq!(len, 40);
        // Force try_reserve_exact to fail deterministically without exhausting memory.
        matrix_storage(usize::MAX)
    });
    assert_eq!(result, Err(CrowdEvalError::MatrixCapacity));
    assert_eq!((eval.tick, eval.prev_agent_count), (1, 3));
    assert!(eval.prev_agent_meta == meta);
    assert!(Arc::ptr_eq(
        eval.prev_agent_palettes.as_ref().unwrap(),
        &first.matrices
    ));
    assert!(Arc::ptr_eq(
        &eval.previous_slots,
        &first.instance_palette_slots
    ));
    assert_eq!(eval.shared_cache_len(), 1);
    assert_eq!(eval.shared_cache[&key].last_used_tick, 0);
    assert_eq!(eval.shared_cache[&key].matrices, cached);
    let retry = eval.evaluate(&agents, views).unwrap();
    assert_eq!(retry.staggered_reused_count, 1);
    assert_eq!((retry.cache_hits, retry.cache_misses), (1, 1));
    assert_eq!(&*retry.instance_palette_slots, &[0, 0, 1]);
}

#[test]
fn exact_pose_groups_cover_shared_and_shuffled_crowds_at_every_tier() {
    let layout = build_chain_skeleton(20);
    let clip = build_test_pclip(&rest_chain_frames(20), 3, true);
    for count in [1000, 5000, 10000] {
        let mut phases: Vec<_> = (0..count).collect();
        let mut seed = 0x3a15_b219_u32;
        for n in (1..count).rev() {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            phases.swap(n, seed as usize % (n + 1));
        }
        for (tier, distance) in [0., 35., 90.].into_iter().enumerate() {
            for unique in [false, true] {
                let mut eval = SkinnedCrowdEvaluator::new(
                    layout.clone(),
                    CrowdLodPolicy {
                        lod2_quantized_fps: 65536.,
                        lod1_active_bones: 12,
                        ..Default::default()
                    },
                )
                .unwrap();
                eval.register_clip(clip.clone()).unwrap();
                let agents: Vec<_> = phases
                    .iter()
                    .enumerate()
                    .map(|(i, &phase)| CrowdAgentAnimState {
                        clip_index: 0,
                        time_seconds: if unique {
                            phase as f64 / 16384.
                        } else {
                            (i % 4) as f64 / 8.
                        },
                        world_position: Vec3::X * distance,
                        min_tier: None,
                        agent_id: Some(i as u64),
                    })
                    .collect();
                let output = eval.evaluate(&agents, &[Vec3::ZERO]).unwrap();
                assert_eq!(output.tier_counts[tier], count);
                assert_eq!(output.total_palette_count(), if unique { count } else { 4 });

                for (i, &slot) in output.instance_palette_slots.iter().enumerate() {
                    assert_eq!(slot as usize, if unique { i } else { i % 4 });
                }
                let repeated = eval.evaluate(&agents, &[Vec3::ZERO]).unwrap();
                assert!(Arc::ptr_eq(
                    &output.instance_palette_slots,
                    &repeated.instance_palette_slots
                ));
                assert_eq!(repeated.matrices, output.matrices);
                assert_eq!(
                    repeated.staggered_reused_count,
                    if tier == 1 { count / 2 } else { 0 }
                );
                // Compare representative group members with independent singleton evaluations.
                for i in [0, count / 3, count - 1] {
                    let slot = output.instance_palette_slots[i] as usize;
                    eval.reset();
                    let one = eval
                        .evaluate_sequential(&agents[i..=i], &[Vec3::ZERO])
                        .unwrap();
                    assert_eq!(&output.matrices[slot * 20..(slot + 1) * 20], &*one.matrices);
                }
            }
        }
    }
}

#[test]
fn overrides_and_staggered_history_split_then_rejoin_exact_groups() {
    let mut eval =
        SkinnedCrowdEvaluator::new(build_chain_skeleton(20), CrowdLodPolicy::default()).unwrap();
    let clip = build_test_pclip(&rest_chain_frames(20), 10, true);
    eval.register_clip(clip).unwrap();
    let mut agents = [CrowdAgentAnimState {
        clip_index: 0,
        time_seconds: 0.,
        world_position: Vec3::X * 40.,
        min_tier: None,
        agent_id: Some(0),
    }; 4];
    agents[1].agent_id = Some(1);
    agents[2].min_tier = Some(CrowdLodTier::Full);
    agents[3].min_tier = Some(CrowdLodTier::Full);
    let views = &[Vec3::ZERO];
    let a = eval.evaluate(&agents, views).unwrap();
    assert_eq!(&*a.instance_palette_slots, &[0, 0, 1, 1]);
    for agent in &mut agents {
        agent.time_seconds = 0.1;
    }
    agents[3].time_seconds += 1. / 655360.;
    let b = eval.evaluate(&agents, views).unwrap();
    assert_eq!(b.staggered_reused_count, 1);
    // Splitting the first group leaves the second group's old slot in place.
    assert_eq!(&*b.instance_palette_slots, &[0, 2, 1, 3]);
    assert_eq!(&b.matrices[..20], &a.matrices[..20]);
    assert_ne!(b.matrices[0], b.matrices[40]);
    agents[3].time_seconds = 0.1;
    let c = eval.evaluate(&agents, views).unwrap();
    assert_eq!(&*c.instance_palette_slots, &[0, 0, 1, 1]);
}

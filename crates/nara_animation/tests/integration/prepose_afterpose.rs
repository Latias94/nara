use std::{collections::BTreeSet, f32::consts::FRAC_PI_2, sync::Arc, time::Duration};

use nara_animation::{
    AnimationPlugin, AnimationRetarget3d, AnimationRetargetClock, AnimationRetargetMap,
    AnimationRetargetPlugin, AnimationTargetEntities, BoneRetargetRule, BoneSocket,
    BoneSocketTarget, BulkChunkAsset, DEFAULT_LOD_FAST_LANE_BONES, Easing, FabrikIk3d,
    HitReaction3d, HumanoidBone, IkPole3d, KeyframeValue, LookAtIk3d, MeshSkin3d, MotionWarp3d,
    MountedChunkProvider, NodeConstraint3d, PoseDatabaseAsset, PoseEntity3d, PosePostProcessPlugin,
    PropertyAnimationClip, PropertyKeyframe, PropertyPlaybackMode, PropertyTrack,
    RetargetRootMotion, SimClock, SkeletalAnimationClip, SkeletalClipAsset, SkeletalLodFastLane,
    SkinPoseBuffer3d, SpringBone3d, SpringCollider3d, TwoBoneIk3d,
    graph::{
        AddLayerNode, AnimNotifyStateEvent, AnimNotifyStatePhase, AnimNotifyStateWindow, AnimParam,
        AnimParameter, AnimationGraph, AnimationGraphPlayer, AnimationNode, AnimationState,
        AnimationUpdateCadence, Blend1DNode, BlendTimeSync, BoneMask, ClipNode, LayerMode,
        LayerWeight, RootMotion3d, RootMotionDelta, RootMotionMode, StateMachineNode,
        StateTransition, SyncGroupRole, TransitionBlendMode, TransitionSource,
    },
};
use nara_app::{App, FixedBytes, FixedEventLog, FixedMessage};
use nara_asset::{
    AssetPlugin, add_asset,
    model::{SkeletonAsset, SkeletonJoint},
};
use nara_core::{Affine3A, EntityUuid, Mat4, Quat, Vec3};
use nara_ecs::{Entity, World};
use nara_reflect::{ComponentRegistryPlugin, ComponentTypeId, Schema};
use nara_scene::{
    ScenePlugin,
    spatial::{ChildOf, GlobalTransform, SpatialPlugin, Transform},
};

const STEP: Duration = Duration::from_millis(25); // 40 Hz exact fixed step

fn push_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn write_u32_at(buf: &mut [u8], word_index: usize, value: u32) {
    let start = word_index * 4;
    buf[start..start + 4].copy_from_slice(&value.to_le_bytes());
}

fn pack_bytes_as_words(bytes: &[u8]) -> Vec<u32> {
    let mut words = Vec::with_capacity(bytes.len().div_ceil(4));
    for chunk in bytes.chunks(4) {
        let mut word = 0u32;
        for (i, &b) in chunk.iter().enumerate() {
            word |= u32::from(b) << (8 * i);
        }
        words.push(word);
    }
    words
}

type RootMotionFixture = ((Vec3, Quat), Vec<(Vec3, Quat)>);

/// Builds a spec-valid single-segment `PCLIP` v0.1 binary fixture (with optional sparse hot
/// `resident_mask`, Section `[5]` Root Motion, and Section `[6]` Scalar Curves) using lossless
/// raw `f32` encodings (`WIDTH_QUAT_F32` / `WIDTH_RAW`).
fn build_pclip_bytes(
    frames: &[Vec<prepose::Transform>],
    fps: u32,
    looping: bool,
    resident_mask_override: Option<u32>,
    root_motion: Option<RootMotionFixture>,
    scalars: &[Vec<f32>],
) -> Vec<u8> {
    use prepose::format;

    let logical_frames = frames.len() as u32;
    assert!((1..=16).contains(&logical_frames));
    let joint_count = frames[0].len();
    assert!(joint_count > 0);
    for frame in frames {
        assert_eq!(frame.len(), joint_count);
    }

    let full_mask = format::full_resident_mask(logical_frames as u8);
    let resident_mask = resident_mask_override.unwrap_or(full_mask);
    let stripped = resident_mask != full_mask;

    let mut req_features = 0u32;
    if looping {
        req_features |= format::required_features::LOOP_WRAP;
    }
    if root_motion.is_some() {
        req_features |= format::required_features::HAS_ROOT_MOTION;
    }
    if !scalars.is_empty() {
        req_features |= format::required_features::HAS_SCALAR_CURVES;
    }
    if stripped {
        req_features |= format::required_features::HAS_STRIPPED_FRAMES;
    }

    let mut words: Vec<u32> = vec![0u32; format::FRONT_MATTER_WORDS];
    let mut sections = [(0u32, 0u32); format::SECTION_COUNT];

    // Section [0]: Classification (rot=Animated, trans=Animated, scale=Default).
    let sec0_off = words.len() as u32;
    let cw = joint_count.div_ceil(16);
    let groups = joint_count.div_ceil(32);
    for _ch in 0..2 {
        for w_idx in 0..cw {
            let mut w = 0u32;
            for j in 0..16 {
                if w_idx * 16 + j < joint_count {
                    w |= 2u32 << (2 * j);
                }
            }
            words.push(w);
        }
    }
    words.extend(std::iter::repeat_n(0u32, cw));
    words.extend(std::iter::repeat_n(0u32, 3 * groups));
    for ch in 0..3 {
        for g in 0..groups {
            let animated = if ch < 2 { (g * 32) as u32 } else { 0 };
            words.push(animated << 16);
        }
    }
    sections[0] = (sec0_off, words.len() as u32 - sec0_off);

    // Section [1]: Constants (empty).
    sections[1] = (0, 0);

    // Section [2]: Clip Ranges (2*4*joint_count for rot + 2*3*joint_count for trans).
    let sec2_off = words.len() as u32;
    let range_words = 2 * joint_count * 4 + 2 * joint_count * 3;
    words.extend(std::iter::repeat_n(0u32, range_words));
    sections[2] = (sec2_off, range_words as u32);

    // Section [3]: Segment Directory (1 segment = 8 words).
    let sec3_off = words.len() as u32;
    words.extend(std::iter::repeat_n(0u32, format::SEGMENT_DESC_WORDS));
    sections[3] = (sec3_off, format::SEGMENT_DESC_WORDS as u32);

    // Section [4]: Transform Segment Payload.
    let sec4_off = words.len() as u32;
    let fmt_off = words.len() as u32;
    let mut fmt_bytes = Vec::with_capacity(joint_count * 2);
    fmt_bytes.extend(std::iter::repeat_n(format::WIDTH_QUAT_F32, joint_count));
    fmt_bytes.extend(std::iter::repeat_n(format::WIDTH_RAW, joint_count));
    words.extend(pack_bytes_as_words(&fmt_bytes));

    let prefix_off = words.len() as u32;
    for g in 0..joint_count.div_ceil(8) {
        words.push((g * 8 * 128) as u32);
    }
    let rot_bits = joint_count * 128;
    for g in 0..joint_count.div_ceil(8) {
        words.push((rot_bits + g * 8 * 96) as u32);
    }

    let anim_off = words.len() as u32;
    let bits_per_frame = (joint_count as u32) * (128 + 96);
    for (f_idx, frame) in frames.iter().enumerate() {
        if (resident_mask & (1u32 << f_idx)) == 0 {
            continue;
        }
        for tr in frame {
            let q = tr.rotation.normalize();
            for c in q.to_array() {
                words.push(c.to_bits());
            }
        }
        for tr in frame {
            for c in tr.translation.to_array() {
                words.push(c.to_bits());
            }
        }
    }
    sections[4] = (sec4_off, words.len() as u32 - sec4_off);

    // Fill Section [3] descriptor.
    let s3 = sec3_off as usize;
    words[s3] = logical_frames;
    words[s3 + 1] = resident_mask;
    words[s3 + 2] = bits_per_frame;
    words[s3 + 3] = fmt_off;
    words[s3 + 4] = 0; // single segment
    words[s3 + 5] = prefix_off;
    words[s3 + 6] = anim_off;
    words[s3 + 7] = bits_per_frame * resident_mask.count_ones();

    // Section [5]: Root Motion.
    if let Some(((cycle_t, cycle_q), rm_frames)) = root_motion {
        assert_eq!(rm_frames.len(), frames.len());
        let sec5_off = words.len() as u32;
        words.push(0); // flags
        for c in cycle_t.to_array() {
            words.push(c.to_bits());
        }
        for c in cycle_q.normalize().to_array() {
            words.push(c.to_bits());
        }
        words.extend([0u32; 4]); // reserved
        for (t, q) in rm_frames {
            for c in t.to_array() {
                words.push(c.to_bits());
            }
            for c in q.normalize().to_array() {
                words.push(c.to_bits());
            }
        }
        sections[5] = (sec5_off, words.len() as u32 - sec5_off);
    }

    // Section [6]: Scalar Curves.
    if !scalars.is_empty() {
        let n = scalars.len();
        for track in scalars {
            assert_eq!(track.len(), frames.len());
        }
        let sec6_off = words.len() as u32;
        let header_idx = words.len();
        words.extend([0u32; 8]);
        let meta_off = words.len() as u32;
        let meta_bytes = vec![2u8; n]; // Animated + Linear
        words.extend(pack_bytes_as_words(&meta_bytes));
        let s_groups = n.div_ceil(32);
        for g in 0..s_groups {
            words.push(((g * 32) as u32) << 16);
        }
        words.extend(std::iter::repeat_n(0u32, s_groups)); // mixed = 0

        let ranges_off = words.len() as u32;
        words.extend(std::iter::repeat_n(0u32, 2 * n));
        let dir_off = words.len() as u32;
        let dir_idx = words.len();
        words.extend([0u32; format::SEGMENT_DESC_WORDS]);

        let s_fmt_off = words.len() as u32;
        words.extend(pack_bytes_as_words(&vec![format::WIDTH_RAW; n]));
        let s_anim_off = words.len() as u32;
        for f_idx in 0..frames.len() {
            for track in scalars {
                words.push(track[f_idx].to_bits());
            }
        }

        let s_bits_per_frame = (n as u32) * 32;
        words[dir_idx] = logical_frames;
        words[dir_idx + 1] = full_mask;
        words[dir_idx + 2] = s_bits_per_frame;
        words[dir_idx + 3] = s_fmt_off;
        words[dir_idx + 4] = 0;
        words[dir_idx + 5] = 0; // mixed == 0 -> prefix table empty (offset 0)
        words[dir_idx + 6] = s_anim_off;
        words[dir_idx + 7] = s_bits_per_frame * logical_frames;

        words[header_idx] = n as u32;
        words[header_idx + 1] = n as u32;
        words[header_idx + 2] = meta_off;
        words[header_idx + 3] = 0;
        words[header_idx + 4] = ranges_off;
        words[header_idx + 5] = dir_off;
        sections[6] = (sec6_off, words.len() as u32 - sec6_off);
    }

    // Pad container to 16-byte boundary (4 words).
    while !words.len().is_multiple_of(4) {
        words.push(0);
    }
    let total_words = words.len() as u32;

    // Common header (words 0..16).
    words[0] = format::MAGIC;
    words[1] = u32::from(format::VERSION_MAJOR) | (u32::from(format::VERSION_MINOR) << 16);
    words[2] = total_words;
    words[3] = req_features;
    words[4] = format::optional_flags::ALL_STORED_SCALES_UNIT;
    words[5] = (joint_count as u32) | ((scalars.len() as u32) << 16);
    words[6] = logical_frames;
    words[7] = fps;
    words[8] = 1;
    words[9] = 1; // segment_count
    words[10] = u32::from(format::SEGMENT_SHIFT_16)
        | (u32::from(format::DefaultPoseSource::Identity as u8) << 8)
        | (u32::from(format::AdditiveMode::None as u8) << 16);
    words[11] = 0x1234_5678;
    words[12] = 0x9ABC_DEF0;
    words[13] = (joint_count as u32) | ((joint_count as u32) << 16);
    words[14] = 0;
    words[15] = 0;

    // Section directory (words 16..32).
    for (i, (off, len)) in sections.into_iter().enumerate() {
        words[format::COMMON_HEADER_WORDS + i * 2] = off;
        words[format::COMMON_HEADER_WORDS + i * 2 + 1] = len;
    }

    let mut bytes = Vec::with_capacity(words.len() * 4);
    for w in words {
        push_u32(&mut bytes, w);
    }
    let hash = format::compute_content_hash(&bytes);
    write_u32_at(&mut bytes, 15, hash);
    bytes
}

/// Builds a matching `PDB0` directory and `PBCK` full-resolution bulk chunk for a single-segment
/// sparse hot clip.
fn build_pdb0_and_pbck(
    hot_clip: &SkeletalClipAsset,
    full_frames: &[Vec<prepose::Transform>],
) -> (Vec<u8>, Vec<u8>) {
    use prepose::{database, format};

    let logical_frames = full_frames.len() as u32;
    let joint_count = full_frames[0].len();
    let full_mask = format::full_resident_mask(logical_frames as u8);
    let bits_per_frame = (joint_count as u32) * (128 + 96);

    // Build PBCK payload (words relative to payload start).
    let mut payload_words: Vec<u32> = Vec::new();
    payload_words.push(0); // first_global_segment
    payload_words.push(1); // record_count
    // Record 0 (4 words): base=6, r | t<<16, s | frame_count<<18, bits_per_frame.
    let base = 6u32;
    payload_words.push(base);
    payload_words.push((joint_count as u32) | ((joint_count as u32) << 16));
    payload_words.push(logical_frames << 18);
    payload_words.push(bits_per_frame);

    let fmt_off = payload_words.len() as u32;
    assert_eq!(fmt_off, base);
    let mut fmt_bytes = Vec::with_capacity(joint_count * 2);
    fmt_bytes.extend(std::iter::repeat_n(format::WIDTH_QUAT_F32, joint_count));
    fmt_bytes.extend(std::iter::repeat_n(format::WIDTH_RAW, joint_count));
    payload_words.extend(pack_bytes_as_words(&fmt_bytes));

    let prefix_off = payload_words.len() as u32;
    for g in 0..joint_count.div_ceil(8) {
        payload_words.push((g * 8 * 128) as u32);
    }
    let rot_bits = joint_count * 128;
    for g in 0..joint_count.div_ceil(8) {
        payload_words.push((rot_bits + g * 8 * 96) as u32);
    }

    let anim_off = payload_words.len() as u32;
    for frame in full_frames {
        for tr in frame {
            for c in tr.rotation.normalize().to_array() {
                payload_words.push(c.to_bits());
            }
        }
        for tr in frame {
            for c in tr.translation.to_array() {
                payload_words.push(c.to_bits());
            }
        }
    }
    let anim_logical_bits = bits_per_frame * logical_frames;
    let payload_word_count = payload_words.len() as u32;

    let mut payload_bytes = Vec::with_capacity(payload_words.len() * 4);
    for &w in &payload_words {
        push_u32(&mut payload_bytes, w);
    }
    let pbck_payload_hash = database::payload_hash(&payload_bytes);
    let pbck_total_words = (8 + payload_word_count).next_multiple_of(4);

    // Build PDB0 (16 header + 4 clip + 4 chunk + 12 segment = 36 words, divisible by 4).
    let mut db_words = vec![0u32; 36];
    db_words[0] = u32::from_le_bytes(*b"PDB0");
    db_words[1] = 1 << 16;
    db_words[2] = 36;
    db_words[3] = 0;
    db_words[4] = 1; // clips
    db_words[5] = 1; // chunks
    db_words[6] = 1; // segments
    db_words[7] = 16; // clip_table
    db_words[8] = 20; // chunk_table
    db_words[9] = 24; // segment_table
    // Clip 0 (words 16..20)
    db_words[16] = hot_clip.header().content_hash;
    db_words[17] = 0; // first global segment
    db_words[18] = 1; // segment_count
    db_words[19] = 0;
    // Chunk 0 (words 20..24)
    db_words[20] = 0; // chunk_id
    db_words[21] = prepose::BulkTier::Medium as u32;
    db_words[22] = pbck_total_words;
    db_words[23] = pbck_payload_hash;
    // Segment 0 (words 24..36)
    db_words[24] = 0; // chunk_id
    db_words[25] = logical_frames;
    db_words[26] = full_mask;
    db_words[27] = bits_per_frame;
    db_words[28] = fmt_off;
    db_words[29] = 0; // range_words_offset (single segment)
    db_words[30] = prefix_off;
    db_words[31] = anim_off;
    db_words[32] = anim_logical_bits;

    let mut db_bytes = Vec::with_capacity(db_words.len() * 4);
    for w in db_words {
        push_u32(&mut db_bytes, w);
    }
    let db_hash = format::compute_content_hash(&db_bytes);
    write_u32_at(&mut db_bytes, 15, db_hash);

    // Finalize PBCK with database_hash and chunk_checksum.
    let mut pbck_bytes = Vec::with_capacity(pbck_total_words as usize * 4);
    push_u32(&mut pbck_bytes, u32::from_le_bytes(*b"PBCK"));
    push_u32(&mut pbck_bytes, 1 << 16);
    push_u32(&mut pbck_bytes, pbck_total_words);
    push_u32(&mut pbck_bytes, 0); // chunk_id
    push_u32(&mut pbck_bytes, prepose::BulkTier::Medium as u32);
    push_u32(&mut pbck_bytes, db_hash);
    push_u32(&mut pbck_bytes, payload_word_count);
    push_u32(&mut pbck_bytes, 0); // checksum placeholder
    pbck_bytes.extend_from_slice(&payload_bytes);
    pbck_bytes.resize(pbck_total_words as usize * 4, 0);
    let csum = database::chunk_checksum(&pbck_bytes);
    write_u32_at(&mut pbck_bytes, 7, csum);

    (db_bytes, pbck_bytes)
}

fn build_app() -> App {
    let mut app = App::new();
    app.add_plugins((
        ComponentRegistryPlugin,
        AssetPlugin,
        ScenePlugin,
        SpatialPlugin,
        AnimationPlugin,
        PosePostProcessPlugin,
        AnimationRetargetPlugin,
    ))
    .unwrap();
    app
}

fn fixed_checkpoint_bytes(app: &App) -> Vec<u8> {
    let mut entities = Vec::new();
    app.fixed_checkpoint_entities(&mut entities);
    entities.sort_unstable();
    let mut out = FixedBytes::new(&|e| Some(e.to_bits()));
    app.encode_fixed_checkpoints(&entities, &mut out);
    out.finish()
}

fn joint(name: &str, parent: Option<u32>, local: Transform) -> SkeletonJoint {
    SkeletonJoint {
        name: name.into(),
        parent,
        local_transform: local.affine(),
        inverse_bind: Affine3A::IDENTITY,
    }
}

fn linear_vec3_clip(
    duration: Duration,
    mode: PropertyPlaybackMode,
    start: Vec3,
    end: Vec3,
) -> PropertyAnimationClip {
    let track = PropertyTrack::new(
        None,
        ComponentTypeId::new(Transform::COMPONENT_ID),
        "translation".parse().unwrap(),
        vec![
            PropertyKeyframe::new(Duration::ZERO, KeyframeValue::Vec3(start), Easing::Linear),
            PropertyKeyframe::new(duration, KeyframeValue::Vec3(end), Easing::Linear),
        ],
    )
    .unwrap();
    PropertyAnimationClip::new(duration, mode, vec![track], Vec::new()).unwrap()
}

#[test]
fn pclip_sampling_scalars_root_motion_wrap_and_pdb0_streaming() {
    // 5 frames at 10 Hz (looping => duration = 0.5s). Joint 0 translates smoothly from X=0..4;
    // Joint 1 rotates around Y. Frame 2 has a distinct middle peak so hot fallback vs bulk hit is obvious.
    let full_frames: Vec<Vec<prepose::Transform>> = (0..5)
        .map(|f| {
            let x = if f == 2 { 5.0 } else { f as f32 };
            let yaw = (f as f32) * 0.25;
            vec![
                prepose::Transform::new(Vec3::new(x, 0.0, 0.0), Quat::IDENTITY, Vec3::ONE),
                prepose::Transform::new(
                    Vec3::new(0.0, 1.0, 0.0),
                    Quat::from_rotation_y(yaw),
                    Vec3::ONE,
                ),
                prepose::Transform::new(Vec3::new(0.0, 0.5, 0.0), Quat::IDENTITY, Vec3::ONE),
            ]
        })
        .collect();

    // Looping Root Motion: +2m X per 0.5s cycle (0.4m per frame), zero yaw.
    let rm_frames: Vec<(Vec3, Quat)> = (0..5)
        .map(|f| (Vec3::new(f as f32 * 0.4, 0.0, 0.0), Quat::IDENTITY))
        .collect();
    let cycle_se3 = (Vec3::new(2.0, 0.0, 0.0), Quat::IDENTITY);
    let scalars = vec![
        vec![0.0, 0.25, 0.5, 0.75, 1.0],
        vec![1.0, 0.5, 0.0, 0.5, 1.0],
    ];

    let full_bytes = build_pclip_bytes(
        &full_frames,
        10,
        true,
        None,
        Some((cycle_se3, rm_frames.clone())),
        &scalars,
    );
    let clip = SkeletalClipAsset::from_bytes(full_bytes)
        .unwrap()
        .with_scalar_names(["jaw_open".to_owned(), "brow_raise".to_owned()]);

    assert_eq!(clip.joint_count(), 3);
    assert_eq!(clip.scalar_count(), 2);
    assert_eq!(clip.scalar_index("brow_raise"), Some(1));
    assert!((clip.duration_secs_f64() - 0.5).abs() < 1e-6);

    // Sample directly into 48-byte afterpose::Transform slice at frame 2 (t = 0.2s).
    let mut locals = [afterpose::Transform::IDENTITY; 3];
    clip.sample_into_afterpose(
        0.2,
        prepose::ClipBindingRef::Identity { joint_count: 3 },
        None,
        &mut locals,
    )
    .unwrap();
    assert!((locals[0].translation.x - 5.0).abs() < 1e-5);
    assert!(locals[1].rotation.angle_between(Quat::from_rotation_y(0.5)) < 1e-4);

    // Sample scalar / morph curves at midpoint between frame 1 and 2 (t = 0.15s).
    let mut out_scalars = [0.0f32; 2];
    clip.sample_scalars(0.15, &mut out_scalars).unwrap();
    assert!((out_scalars[0] - 0.375).abs() < 1e-5);
    assert!((out_scalars[1] - 0.25).abs() < 1e-5);

    // Multi-cycle Root Motion wrap-around across 2 cycle seams: t=0.4s -> t=1.1s (delta = +0.7s => +2.8m X).
    let rm_delta = clip.sample_root_delta(0.4, 1.1).unwrap();
    assert!(
        (rm_delta.translation.x - 2.8).abs() < 1e-4,
        "expected +2.8m across wrap seam, got {:?}",
        rm_delta.translation
    );

    // Streaming PDB0 + PBCK: hot clip retains only endpoints (frames 0 and 4: mask = 0b10001).
    let sparse_mask = 1u32 | (1u32 << 4);
    let hot_bytes = build_pclip_bytes(
        &full_frames,
        10,
        true,
        Some(sparse_mask),
        Some((cycle_se3, rm_frames)),
        &scalars,
    );
    let hot_clip = SkeletalClipAsset::from_bytes(hot_bytes).unwrap();
    let (db_bytes, pbck_bytes) = build_pdb0_and_pbck(&hot_clip, &full_frames);
    let db = PoseDatabaseAsset::from_bytes(db_bytes).unwrap();
    let chunk = BulkChunkAsset::from_bytes(pbck_bytes).unwrap();
    assert_eq!(db.clip_count(), 1);
    assert_eq!(db.chunk_count(), 1);

    let mut provider = MountedChunkProvider::new();
    let mut cold_pose = [afterpose::Transform::IDENTITY; 3];
    let cold_tier = db
        .sample_into_afterpose(
            0,
            &hot_clip,
            0.2,
            prepose::ClipBindingRef::Identity { joint_count: 3 },
            None,
            &provider,
            &mut cold_pose,
        )
        .unwrap();
    assert_eq!(cold_tier, prepose::SampleTier::HotFallback);
    // Hot fallback interpolates linearly between frame 0 (x=0) and frame 4 (x=4) -> x=2.0.
    assert!((cold_pose[0].translation.x - 2.0).abs() < 1e-4);

    // Mount chunk 0 -> FullResident returns the true frame-2 peak x=5.0!
    provider.mount(chunk);
    let mut resident_pose = [afterpose::Transform::IDENTITY; 3];
    let resident_tier = db
        .sample_into_afterpose(
            0,
            &hot_clip,
            0.2,
            prepose::ClipBindingRef::Identity { joint_count: 3 },
            None,
            &provider,
            &mut resident_pose,
        )
        .unwrap();
    assert_eq!(resident_tier, prepose::SampleTier::FullResident);
    assert!((resident_pose[0].translation.x - 5.0).abs() < 1e-4);
}

#[test]
fn skeletal_lod_fast_lane_16_bone_matches_active_and_inherits_inactive_ancestors() {
    let joint_count = 20usize;
    let parents: Vec<u16> = (0..joint_count)
        .map(|i| {
            if i == 0 {
                prepose::NO_PARENT
            } else {
                (i - 1) as u16
            }
        })
        .collect();
    let rest_transforms: Vec<prepose::Transform> = (0..joint_count)
        .map(|i| {
            prepose::Transform::new(
                if i == 0 { Vec3::ZERO } else { Vec3::Y },
                Quat::IDENTITY,
                Vec3::ONE,
            )
        })
        .collect();
    let frame0 = rest_transforms.clone();
    let mut frame1 = rest_transforms.clone();
    frame1[0].rotation = Quat::from_rotation_z(0.5);
    frame1[10].rotation = Quat::from_rotation_x(0.4);
    frame1[18].translation = Vec3::new(9.0, 1.0, 0.0); // inactive beyond 16 bones

    let clip_bytes = build_pclip_bytes(&[frame0, frame1], 10, false, None, None, &[]);
    let clip = SkeletalClipAsset::from_bytes(clip_bytes).unwrap();
    let palette_bones: Vec<u16> = (0..joint_count as u16).collect();
    let inverse_bind = vec![Affine3A::IDENTITY; joint_count];

    let mut lod = SkeletalLodFastLane::compile_prefix(
        &parents,
        &rest_transforms,
        DEFAULT_LOD_FAST_LANE_BONES,
        &palette_bones,
        &inverse_bind,
        0x1234_5678_9ABC_DEF0,
    )
    .unwrap();
    assert_eq!(lod.active_joints().len(), DEFAULT_LOD_FAST_LANE_BONES);

    let mut out = vec![Mat4::IDENTITY; joint_count];
    lod.evaluate_skinning_matrices(
        &clip,
        0.1,
        prepose::ClipBindingRef::Identity { joint_count },
        Affine3A::IDENTITY,
        Affine3A::IDENTITY,
        prepose::ScaleInheritance::FullAffine,
        &mut out,
    )
    .unwrap();

    // Active joints 0..16 evaluate full animated FK; inactive leaves 16..20 rigidly inherit
    // their nearest active ancestor's orientation + rest offset (ignoring joint 18's culled delta).
    assert!(out.iter().all(|m| m.is_finite()));
    for inactive in 16..joint_count {
        let expected = out[inactive - 1] * Mat4::from_translation(Vec3::Y);
        for col in 0..4 {
            assert!(
                out[inactive].col(col).abs_diff_eq(expected.col(col), 1e-4),
                "inactive leaf joint {inactive} should rigidly inherit rest offset from parent: actual={:?} expected={:?}",
                out[inactive],
                expected
            );
        }
    }
}

#[test]
fn prepose_to_afterpose_seven_stage_handoff_with_vrm_colliders_constraints_warp_and_hit_reaction() {
    // 1) Direct prepose -> afterpose::Pose zero-staging handoff check.
    let frame = vec![
        prepose::Transform::new(Vec3::ZERO, Quat::IDENTITY, Vec3::ONE),
        prepose::Transform::new(Vec3::Y, Quat::from_rotation_z(0.25), Vec3::ONE),
    ];
    let clip =
        SkeletalClipAsset::from_bytes(build_pclip_bytes(&[frame], 30, false, None, None, &[]))
            .unwrap();
    let mut skel_builder = afterpose::SkeletonBuilder::new(afterpose::CoordSystem::RH_Y_UP);
    skel_builder.add_bone(None, afterpose::Transform::IDENTITY);
    skel_builder.add_bone(Some(0), afterpose::Transform::from_translation(Vec3::Y));
    let (skeleton, _) = skel_builder.build().unwrap();
    let mut afterpose_pose = afterpose::Pose::from_rest(&skeleton);
    clip.sample_into_pose(
        0.0,
        prepose::ClipBindingRef::Identity { joint_count: 2 },
        None,
        &mut afterpose_pose,
    )
    .unwrap();
    assert!(
        afterpose_pose
            .local(afterpose::BoneId(1))
            .rotation
            .angle_between(Quat::from_rotation_z(0.25))
            < 1e-4
    );

    // 2) Full ECS 7-stage solver pipeline in Nara App:
    // TwoBoneIk3d + FabrikIk3d + LookAtIk3d + SpringBone3d (InsideSphere, InsideCapsule, Plane)
    // + NodeConstraint3d (Roll/Aim/Rotation) + MotionWarp3d + HitReaction3d.
    let mut app = build_app();
    let world = app.world_mut().unwrap();

    // TwoBoneIk3d arm
    let arm_root = world.spawn(Transform::IDENTITY).id();
    let arm_mid = world
        .spawn((Transform::from_translation(Vec3::X), ChildOf(arm_root)))
        .id();
    let arm_tip = world
        .spawn((Transform::from_translation(Vec3::X), ChildOf(arm_mid)))
        .id();
    world.spawn(TwoBoneIk3d::new(
        arm_root,
        arm_mid,
        arm_tip,
        Vec3::new(1.0, 1.0, 0.0),
    ));

    // FabrikIk3d chain
    let f0 = world.spawn(Transform::IDENTITY).id();
    let f1 = world
        .spawn((Transform::from_translation(Vec3::Y), ChildOf(f0)))
        .id();
    let f2 = world
        .spawn((Transform::from_translation(Vec3::Y), ChildOf(f1)))
        .id();
    let f3 = world
        .spawn((Transform::from_translation(Vec3::Y), ChildOf(f2)))
        .id();
    world.spawn(FabrikIk3d::new([f0, f1, f2, f3], Vec3::new(2.0, 1.5, 0.0)));

    // LookAtIk3d head
    let head = world
        .spawn((
            Transform::IDENTITY,
            LookAtIk3d::new(Vec3::new(0.0, 0.0, 5.0)),
        ))
        .id();

    // SpringBone3d with VRM 1.0 InsideSphere and Plane colliders
    let sp_root = world
        .spawn(Transform::from_translation(Vec3::new(0.0, 2.0, 0.0)))
        .id();
    let sp_tip = world
        .spawn((
            Transform::from_translation(Vec3::new(0.0, -0.5, 0.0)),
            ChildOf(sp_root),
        ))
        .id();
    let inside_sphere = world
        .spawn((
            Transform::from_translation(Vec3::new(0.0, 1.8, 0.0)),
            SpringCollider3d::InsideSphere {
                offset: Vec3::ZERO,
                radius: 0.6,
            },
        ))
        .id();
    let plane_collider = world
        .spawn((
            Transform::from_translation(Vec3::new(0.0, 1.6, 0.0)),
            SpringCollider3d::Plane {
                offset: Vec3::ZERO,
                normal: Vec3::Y,
            },
        ))
        .id();
    let mut spring = SpringBone3d::new([sp_root, sp_tip]);
    spring.gravity = Vec3::new(0.0, -25.0, 0.0);
    spring.stiffness = 0.1;
    spring.colliders = vec![
        PoseEntity3d::from(inside_sphere),
        PoseEntity3d::from(plane_collider),
    ];
    world.spawn(spring);

    // Separate SpringBone3d specifically testing VRM 1.0 InsideCapsule collider:
    // Use a 1.0m link inside a 0.35m radius capsule alongside an unconstrained control spring
    // so removing the InsideCapsule collider visibly breaks the containment invariant!
    let cap_root = world
        .spawn(Transform::from_translation(Vec3::new(5.0, 2.0, 0.0)))
        .id();
    let cap_tip = world
        .spawn((
            Transform::from_translation(Vec3::new(0.0, -1.0, 0.0)),
            ChildOf(cap_root),
        ))
        .id();
    let inside_capsule = world
        .spawn((
            Transform::from_translation(Vec3::new(5.0, 1.5, 0.0)),
            SpringCollider3d::InsideCapsule {
                start: Vec3::new(0.0, -0.5, 0.0),
                end: Vec3::new(0.0, 0.5, 0.0),
                radius: 0.35,
            },
        ))
        .id();
    let mut cap_spring = SpringBone3d::new([cap_root, cap_tip]);
    cap_spring.gravity = Vec3::new(40.0, -5.0, 0.0);
    cap_spring.stiffness = 0.05;
    cap_spring.colliders = vec![PoseEntity3d::from(inside_capsule)];
    world.spawn(cap_spring);

    let free_cap_root = world
        .spawn(Transform::from_translation(Vec3::new(15.0, 2.0, 0.0)))
        .id();
    let free_cap_tip = world
        .spawn((
            Transform::from_translation(Vec3::new(0.0, -1.0, 0.0)),
            ChildOf(free_cap_root),
        ))
        .id();
    let mut free_cap_spring = SpringBone3d::new([free_cap_root, free_cap_tip]);
    free_cap_spring.gravity = Vec3::new(40.0, -5.0, 0.0);
    free_cap_spring.stiffness = 0.05;
    free_cap_spring.colliders = vec![PoseEntity3d::from(free_cap_root)]; // no collider component -> unconstrained
    world.spawn(free_cap_spring);

    // NodeConstraint3d (Roll + Aim + Rotation) — spawned at rest so CaptureRest records
    // pre-animation bind rotations, then driven by animated source rotations below.
    let src_roll = world.spawn(Transform::IDENTITY).id();
    let dst_roll = world.spawn(Transform::IDENTITY).id();
    world.spawn(NodeConstraint3d::roll(src_roll, dst_roll, Vec3::X, 1.0));

    let src_aim = world
        .spawn(Transform::from_translation(Vec3::new(0.0, 4.0, 0.0)))
        .id();
    let dst_aim = world.spawn(Transform::IDENTITY).id();
    world.spawn(NodeConstraint3d::aim(src_aim, dst_aim, Vec3::X, 1.0));

    let src_rot = world.spawn(Transform::IDENTITY).id();
    let dst_rot = world.spawn(Transform::IDENTITY).id();
    world.spawn(NodeConstraint3d::rotation(src_rot, dst_rot, 1.0));

    // MotionWarp3d (traversal root warping + orientation warping)
    let mut traversal = MotionWarp3d::traversal(
        0.0,
        0.2,
        Transform::from_translation(Vec3::new(1.0, 0.0, 0.0)),
        Vec3::new(3.0, 0.0, 0.0),
        0.0,
    );
    traversal.current_time = 0.2;
    let warp_root = world
        .spawn((
            Transform::from_translation(Vec3::new(1.0, 0.0, 0.0)),
            traversal,
        ))
        .id();

    let pelvis = world.spawn(Transform::IDENTITY).id();
    let spine = world
        .spawn((Transform::from_translation(Vec3::Y), ChildOf(pelvis)))
        .id();
    let mut orient_warp = MotionWarp3d::orientation(pelvis, [spine], FRAC_PI_2);
    orient_warp.forward_ws = Vec3::NEG_Z;
    orient_warp.velocity_ws = Vec3::X;
    world.spawn(orient_warp);

    // HitReaction3d
    let hit_root = world.spawn(Transform::IDENTITY).id();
    let hit_mid = world
        .spawn((Transform::from_translation(Vec3::Y), ChildOf(hit_root)))
        .id();
    let hit_tip = world
        .spawn((Transform::from_translation(Vec3::Y), ChildOf(hit_mid)))
        .id();
    let mut hit = HitReaction3d::new([hit_root, hit_mid, hit_tip]);
    hit.apply_impulse(hit_tip, Vec3::new(0.0, 0.0, 12.0));
    let hit_entity = world.spawn(hit).id();

    // First tick captures rest poses for LookAtIk3d / NodeConstraint3d, then animate sources.
    app.update_with_delta(STEP).unwrap();
    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(src_roll)
        .unwrap()
        .rotation = Quat::from_rotation_x(0.8);
    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(src_rot)
        .unwrap()
        .rotation = Quat::from_rotation_y(0.6);

    for _ in 0..8 {
        // Animation pass writes the unwarped authored root sample (x = 1.0) before post-process warp.
        app.world_mut()
            .unwrap()
            .get_mut::<Transform>(warp_root)
            .unwrap()
            .translation = Vec3::new(1.0, 0.0, 0.0);
        app.update_with_delta(STEP).unwrap();
    }

    let world = app.world();
    // Verify TwoBoneIk3d reached target
    let tip_pos = world.get::<GlobalTransform>(arm_tip).unwrap().translation();
    assert!(
        tip_pos.distance(Vec3::new(1.0, 1.0, 0.0)) < 0.05,
        "TwoBoneIk3d tip missed target: {tip_pos:?}"
    );
    // Verify FabrikIk3d reached target
    let f_pos = world.get::<GlobalTransform>(f3).unwrap().translation();
    assert!(
        f_pos.distance(Vec3::new(2.0, 1.5, 0.0)) < 0.05,
        "FabrikIk3d tip missed target: {f_pos:?}"
    );
    // Verify LookAtIk3d oriented toward +Z (default forward_axis = NEG_Z rotates to +Z)
    let head_rot = world.get::<Transform>(head).unwrap().orientation();
    assert!(
        (head_rot * Vec3::NEG_Z).z > 0.9,
        "LookAtIk3d failed to aim NEG_Z toward +Z: {head_rot:?}"
    );
    // Verify SpringBone3d respects VRM Plane (y >= 1.6 - eps) AND InsideSphere (dist <= 0.6 + eps)
    let sp_pos = world.get::<GlobalTransform>(sp_tip).unwrap().translation();
    assert!(
        sp_pos.y >= 1.55,
        "SpringBone3d violated VRM Plane collider: {sp_pos:?}"
    );
    assert!(
        sp_pos.distance(Vec3::new(0.0, 1.8, 0.0)) <= 0.65,
        "SpringBone3d violated VRM InsideSphere collider: {sp_pos:?}"
    );
    // Verify InsideCapsule kept 1.0m cap_tip within radius 0.35 around x=5.0 while the
    // unconstrained identical control spring swung far past 0.55m!
    let cap_pos = world.get::<GlobalTransform>(cap_tip).unwrap().translation();
    let free_cap_pos = world
        .get::<GlobalTransform>(free_cap_tip)
        .unwrap()
        .translation();
    assert!(
        (free_cap_pos.x - 15.0).abs() > 0.55,
        "unconstrained control spring should swing outside 0.55m, got {free_cap_pos:?}"
    );
    assert!(
        (cap_pos.x - 5.0).abs() <= 0.40,
        "SpringBone3d violated VRM InsideCapsule collider: {cap_pos:?}"
    );
    // Verify NodeConstraint3d Roll / Aim / Rotation all applied
    assert!(
        world
            .get::<Transform>(dst_roll)
            .unwrap()
            .orientation()
            .angle_between(Quat::from_rotation_x(0.8))
            < 0.05
    );
    let aim_dir = world.get::<Transform>(dst_aim).unwrap().orientation() * Vec3::X;
    assert!(
        aim_dir.y > 0.95,
        "NodeConstraint3d::Aim failed to point +X toward +Y: {aim_dir:?}"
    );
    assert!(
        world
            .get::<Transform>(dst_rot)
            .unwrap()
            .orientation()
            .angle_between(Quat::from_rotation_y(0.6))
            < 0.05
    );
    // Verify MotionWarp3d traversal warped warp_root to target (3, 0, 0) & orientation rotated pelvis
    let warp_pos = world.get::<Transform>(warp_root).unwrap().translation;
    assert!(
        (warp_pos.x - 3.0).abs() < 0.05,
        "MotionWarp3d traversal should warp root to target x=3.0, got {warp_pos:?}"
    );
    assert!(
        world
            .get::<Transform>(pelvis)
            .unwrap()
            .orientation()
            .angle_between(Quat::IDENTITY)
            > 0.1,
        "MotionWarp3d orientation should turn pelvis toward velocity"
    );
    // Verify HitReaction3d consumed impulse and deflected chain
    let deflected = [hit_root, hit_mid, hit_tip].iter().any(|&e| {
        world
            .get::<Transform>(e)
            .unwrap()
            .orientation()
            .angle_between(Quat::IDENTITY)
            > 1e-3
    });
    assert!(deflected, "HitReaction3d should deflect chain on impulse");
    assert!(
        world
            .get::<HitReaction3d>(hit_entity)
            .unwrap()
            .pending_impulses
            .is_empty()
    );
}

#[test]
fn humanoid_bone_56_to_55_mapping_afterpose_retarget_pclip_and_rollback() {
    // 1) Exhaustive 56 -> 55 bijection verification
    assert_eq!(HumanoidBone::ALL.len(), 56);
    assert_eq!(HumanoidBone::Root.to_afterpose(), None);

    let mut seen = BTreeSet::new();
    for bone in HumanoidBone::ALL {
        if bone == HumanoidBone::Root {
            assert_eq!(bone.to_afterpose(), None);
        } else {
            let ap = bone
                .to_afterpose()
                .expect("every non-Root HumanoidBone maps to afterpose::HumanoidBone");
            assert!(
                seen.insert(ap as u16),
                "duplicate afterpose bone for {bone:?}"
            );
            assert_eq!(HumanoidBone::from_afterpose(ap), bone);
        }
    }
    assert_eq!(seen.len(), 55);
    // Explicit VRM 1.0 thumb remapping assertions
    assert_eq!(
        HumanoidBone::LeftThumbMetacarpal.to_afterpose(),
        Some(afterpose::HumanoidBone::LeftThumbProximal)
    );
    assert_eq!(
        HumanoidBone::LeftThumbProximal.to_afterpose(),
        Some(afterpose::HumanoidBone::LeftThumbIntermediate)
    );
    assert_eq!(
        HumanoidBone::LeftThumbDistal.to_afterpose(),
        Some(afterpose::HumanoidBone::LeftThumbDistal)
    );
    assert_eq!(
        HumanoidBone::RightThumbMetacarpal.to_afterpose(),
        Some(afterpose::HumanoidBone::RightThumbProximal)
    );
    assert_eq!(
        HumanoidBone::RightThumbProximal.to_afterpose(),
        Some(afterpose::HumanoidBone::RightThumbIntermediate)
    );
    assert_eq!(
        HumanoidBone::RightThumbDistal.to_afterpose(),
        Some(afterpose::HumanoidBone::RightThumbDistal)
    );

    // 2) Cross-rig PCLIP retargeting via afterpose::retarget + FixedCheckpoint rollback
    let src_skel = Arc::new(
        SkeletonAsset::new(vec![
            joint(
                "hips",
                None,
                Transform::from_translation(Vec3::new(0.0, 1.0, 0.0)),
            ),
            joint(
                "spine",
                Some(0),
                Transform::from_translation(Vec3::new(0.0, 0.5, 0.0)),
            ),
        ])
        .unwrap(),
    );
    let dst_skel = Arc::new(
        SkeletonAsset::new(vec![
            joint(
                "hips",
                None,
                Transform::from_translation(Vec3::new(0.0, 2.0, 0.0)),
            ),
            joint(
                "spine",
                Some(0),
                Transform::from_translation(Vec3::new(0.0, 1.0, 0.0)),
            ),
        ])
        .unwrap(),
    );

    let frames: Vec<Vec<prepose::Transform>> = (0..5)
        .map(|f| {
            let t = f as f32 / 4.0;
            vec![
                prepose::Transform::new(Vec3::new(t * 0.4, 1.0, 0.0), Quat::IDENTITY, Vec3::ONE),
                prepose::Transform::new(
                    Vec3::new(0.0, 0.5, 0.0),
                    Quat::from_rotation_z(t * 0.8),
                    Vec3::ONE,
                ),
            ]
        })
        .collect();
    let pclip =
        SkeletalClipAsset::from_bytes(build_pclip_bytes(&frames, 10, true, None, None, &[]))
            .unwrap();
    let skel_clip =
        SkeletalAnimationClip::from_pclip(pclip, src_skel.clone(), PropertyPlaybackMode::Loop)
            .unwrap();

    let map = AnimationRetargetMap {
        rules: vec![
            BoneRetargetRule::humanoid(HumanoidBone::Hips, "hips", "hips"),
            BoneRetargetRule::humanoid(HumanoidBone::Spine, "spine", "spine"),
        ],
        ..Default::default()
    };

    // Direct afterpose::retarget Pose->Pose API check
    let bound = map.bind(&src_skel, &dst_skel).unwrap();
    let mut src_pose = afterpose::Pose::from_rest(bound.source_skeleton());
    src_pose.set_local(
        bound.source_skeleton(),
        afterpose::BoneId(1),
        afterpose::Transform::new(
            Vec3::new(0.0, 0.5, 0.0),
            Quat::from_rotation_z(0.5),
            Vec3::ONE,
        ),
    );
    let mut dst_pose = afterpose::Pose::from_rest(bound.target_skeleton());
    bound.retarget_afterpose(&src_pose, &mut dst_pose).unwrap();
    assert!(
        dst_pose
            .local(afterpose::BoneId(1))
            .rotation
            .angle_between(Quat::from_rotation_z(0.5))
            < 1e-4
    );

    // A worker can reuse its borrowed map across changing inputs with no stale FK.
    let mut session = bound.session().unwrap();
    let mut batched = afterpose::Pose::from_rest(bound.target_skeleton());
    for angle in [0.3, -0.2, 0.0] {
        src_pose.set_local(
            bound.source_skeleton(),
            afterpose::BoneId(1),
            afterpose::Transform::new(Vec3::Y * 0.5, Quat::from_rotation_z(angle), Vec3::ONE),
        );
        session.retarget_afterpose(&src_pose, &mut batched).unwrap();
        bound.retarget_afterpose(&src_pose, &mut dst_pose).unwrap();
        assert_eq!(
            batched.local(afterpose::BoneId(1)),
            dst_pose.local(afterpose::BoneId(1))
        );
    }

    // Live ECS FixedCheckpoint rollback determinism with PCLIP SkeletalAnimationClip
    let mut app = build_app();
    let clip_handle = add_asset(app.world_mut().unwrap(), skel_clip).unwrap();
    let world = app.world_mut().unwrap();
    let root = world.spawn(Transform::IDENTITY).id();
    let j0 = world
        .spawn((
            Transform::from_translation(Vec3::new(0.0, 2.0, 0.0)),
            ChildOf(root),
        ))
        .id();
    let j1 = world
        .spawn((
            Transform::from_translation(Vec3::new(0.0, 1.0, 0.0)),
            ChildOf(j0),
        ))
        .id();
    let skin = MeshSkin3d::new(dst_skel, vec![j0, j1]).unwrap();
    world.entity_mut(root).insert((
        skin,
        map,
        AnimationRetarget3d::play_clip(clip_handle),
        AnimationRetargetClock(SimClock::Fixed),
    ));

    app.step_fixed_simulation(STEP).unwrap();
    app.step_fixed_simulation(STEP).unwrap();
    let checkpoint = app.capture_fixed_timeline().unwrap();
    let digest_at_cp = fixed_checkpoint_bytes(&app);

    for _ in 0..4 {
        app.step_fixed_simulation(STEP).unwrap();
    }
    let expected_digest = fixed_checkpoint_bytes(&app);
    let expected_j0 = *app.world().get::<Transform>(j0).unwrap();
    let expected_j1 = *app.world().get::<Transform>(j1).unwrap();
    // Hip height ratio is 2.0 / 1.0 = 2.0x, so target hips move visibly along +X!
    assert!(expected_j0.translation.x > 0.05);
    assert!(expected_j1.orientation().angle_between(Quat::IDENTITY) > 0.05);

    app.restore_fixed_timeline(&checkpoint).unwrap();
    assert_eq!(fixed_checkpoint_bytes(&app), digest_at_cp);
    for _ in 0..4 {
        app.step_fixed_simulation(STEP).unwrap();
    }
    assert_eq!(fixed_checkpoint_bytes(&app), expected_digest);
    assert_eq!(*app.world().get::<Transform>(j0).unwrap(), expected_j0);
    assert_eq!(*app.world().get::<Transform>(j1).unwrap(), expected_j1);
}

#[test]
fn skin_pose_buffer_fast_path_palette_and_selective_ecs_sync() {
    let mut app = build_app();
    let skel = Arc::new(
        SkeletonAsset::new(vec![
            joint("root", None, Transform::IDENTITY),
            joint("mid", Some(0), Transform::from_translation(Vec3::Y)),
            joint("hand_socket", Some(1), Transform::from_translation(Vec3::Y)),
            joint("finger", Some(2), Transform::from_translation(Vec3::Y)),
            joint("other_arm", Some(0), Transform::from_translation(Vec3::X)),
        ])
        .unwrap(),
    );

    let world = app.world_mut().unwrap();
    let host = world.spawn(Transform::IDENTITY).id();
    let j0 = world.spawn((Transform::IDENTITY, ChildOf(host))).id();
    let j1 = world
        .spawn((Transform::from_translation(Vec3::Y), ChildOf(j0)))
        .id();
    let j2 = world
        .spawn((Transform::from_translation(Vec3::Y), ChildOf(j1)))
        .id();
    let j3 = world
        .spawn((Transform::from_translation(Vec3::Y), ChildOf(j2)))
        .id();
    let j4 = world
        .spawn((Transform::from_translation(Vec3::X), ChildOf(j0)))
        .id();
    let skin = MeshSkin3d::new(skel, vec![j0, j1, j2, j3, j4]).unwrap();

    // Default SkinPoseBuffer3d syncs ALL ECS joints so existing ECS skinning consumers stay live.
    let default_buf = SkinPoseBuffer3d::from_skin(&skin).unwrap();
    assert!(default_buf.is_full_ecs_sync());

    // Mark ONLY joint 2 (hand_socket) for selective ECS sync: ancestor closure [0, 1, 2] MUST
    // sync so `BoneSocket` on `j2` reaches its exact world position when shoulder/elbow rotate,
    // while descendant `j3` (finger) and sibling `j4` (other_arm) stay untouched!
    let mut buf = default_buf.with_ecs_sync_palette_joints([2]);
    assert!(!buf.is_full_ecs_sync());
    let socket_target_entity = world.spawn(Transform::IDENTITY).id();
    world
        .entity_mut(socket_target_entity)
        .insert(BoneSocket::new(BoneSocketTarget::Entity(j2.into())));

    let animated_frame = vec![
        prepose::Transform::new(
            Vec3::new(0.5, 0.0, 0.0),
            Quat::from_rotation_y(0.3),
            Vec3::ONE,
        ),
        prepose::Transform::new(Vec3::Y, Quat::from_rotation_z(0.4), Vec3::ONE),
        prepose::Transform::new(
            Vec3::new(0.2, 1.0, 0.0),
            Quat::from_rotation_x(0.5),
            Vec3::ONE,
        ),
        prepose::Transform::new(Vec3::Y, Quat::from_rotation_z(-0.2), Vec3::ONE),
        prepose::Transform::new(Vec3::X, Quat::from_rotation_z(0.9), Vec3::ONE),
    ];
    let pclip = SkeletalClipAsset::from_bytes(build_pclip_bytes(
        &[animated_frame],
        30,
        false,
        None,
        None,
        &[],
    ))
    .unwrap();

    buf.sample_pclip(
        &pclip,
        0.0,
        prepose::ClipBindingRef::Identity { joint_count: 5 },
    )
    .unwrap();
    buf.sync_selected_ecs_transforms(&skin, world);

    // Ancestor closure [0, 1, 2] synced; descendant j3 & sibling branch j4 left untouched at rest!
    assert!(
        world
            .get::<Transform>(j0)
            .unwrap()
            .orientation()
            .angle_between(Quat::from_rotation_y(0.3))
            < 1e-4
    );
    assert!(
        world
            .get::<Transform>(j1)
            .unwrap()
            .orientation()
            .angle_between(Quat::from_rotation_z(0.4))
            < 1e-4
    );
    assert!(
        world
            .get::<Transform>(j2)
            .unwrap()
            .orientation()
            .angle_between(Quat::from_rotation_x(0.5))
            < 1e-4
    );
    assert_eq!(
        *world.get::<Transform>(j3).unwrap(),
        Transform::from_translation(Vec3::Y)
    );
    assert_eq!(
        *world.get::<Transform>(j4).unwrap(),
        Transform::from_translation(Vec3::X)
    );

    // Verify hand socket moves to exact world position matching flat FK when shoulder & elbow rotate!
    let hand_bone = buf.layout().palette_bones()[2];
    let mut pose_copy = buf.pose().clone();
    let expected_hand_ws = Vec3::from(
        pose_copy
            .model_lazy(buf.layout().afterpose_skeleton(), hand_bone)
            .translation,
    );
    app.update_with_delta(STEP).unwrap();
    let socket_ws = app
        .world()
        .get::<GlobalTransform>(socket_target_entity)
        .unwrap()
        .translation();
    assert!(
        socket_ws.distance(expected_hand_ws) < 1e-4,
        "hand socket world position diverged under selective sync: socket={socket_ws:?}, expected={expected_hand_ws:?}"
    );

    // Fast-path palette from flat afterpose::Pose matches ECS palette when all joints are synced.
    let mut fast_palette = Vec::new();
    assert!(skin.write_palette_from_afterpose(
        buf.pose_mut(),
        Affine3A::IDENTITY,
        &mut fast_palette
    ));
    let mut full_sync_buf = buf.clone();
    full_sync_buf.set_full_ecs_sync(true);
    full_sync_buf.sync_selected_ecs_transforms(&skin, app.world_mut().unwrap());
    app.update_with_delta(STEP).unwrap();

    let mut ecs_palette = Vec::new();
    skin.write_palette(app.world(), Mat4::IDENTITY, &mut ecs_palette);
    assert_eq!(fast_palette.len(), ecs_palette.len());
    for (idx, (fast, ecs)) in fast_palette.iter().zip(&ecs_palette).enumerate() {
        for col in 0..4 {
            assert!(
                fast.col(col).abs_diff_eq(ecs.col(col), 1e-4),
                "palette mismatch at joint {idx} col {col}: fast={fast:?} ecs={ecs:?}"
            );
        }
    }
}

#[test]
fn graph_skeletal_pclip_blend_and_root_motion() {
    let mut app = build_app();
    let skel = Arc::new(
        SkeletonAsset::new(vec![
            joint("root", None, Transform::IDENTITY),
            joint("arm", Some(0), Transform::from_translation(Vec3::Y)),
        ])
        .unwrap(),
    );

    let mk_clip = |arm_angle: f32, rm_x_per_cycle: f32, scalar_val: f32| {
        let frames: Vec<Vec<prepose::Transform>> = (0..5)
            .map(|_| {
                vec![
                    prepose::Transform::IDENTITY,
                    prepose::Transform::new(Vec3::Y, Quat::from_rotation_z(arm_angle), Vec3::ONE),
                ]
            })
            .collect();
        let rm_frames: Vec<(Vec3, Quat)> = (0..5)
            .map(|f| {
                (
                    Vec3::new((f as f32 / 5.0) * rm_x_per_cycle, 0.0, 0.0),
                    Quat::IDENTITY,
                )
            })
            .collect();
        let bytes = build_pclip_bytes(
            &frames,
            10,
            true,
            None,
            Some((
                (Vec3::new(rm_x_per_cycle, 0.0, 0.0), Quat::IDENTITY),
                rm_frames,
            )),
            &[vec![scalar_val; 5]],
        );
        SkeletalClipAsset::from_bytes(bytes).unwrap()
    };

    let clip_a = add_asset(app.world_mut().unwrap(), mk_clip(0.0, 2.0, 0.2)).unwrap();
    let clip_b = add_asset(app.world_mut().unwrap(), mk_clip(1.0, 6.0, 0.8)).unwrap();

    let root = AnimationNode::Blend1D(
        Blend1DNode::new("speed")
            .sample(0.0, ClipNode::skeletal(clip_a))
            .sample(1.0, ClipNode::skeletal(clip_b)),
    );
    let graph =
        AnimationGraph::new_skeletal(root, [AnimParameter::new("speed", AnimParam::Float(0.5))])
            .unwrap();
    let graph_handle = add_asset(app.world_mut().unwrap(), graph).unwrap();

    let world = app.world_mut().unwrap();
    let host = world.spawn(Transform::IDENTITY).id();
    let j0 = world.spawn((Transform::IDENTITY, ChildOf(host))).id();
    let j1 = world
        .spawn((Transform::from_translation(Vec3::Y), ChildOf(j0)))
        .id();
    let skin = MeshSkin3d::new(skel, vec![j0, j1]).unwrap();
    let buf = SkinPoseBuffer3d::from_skin(&skin)
        .unwrap()
        .with_ecs_sync_palette_joints([1]);
    world.entity_mut(host).insert((
        skin,
        buf,
        RootMotion3d::new(None),
        AnimationGraphPlayer::new(graph_handle),
    ));

    app.step_fixed_simulation(STEP).unwrap();
    let world = app.world();
    let player = world.get::<AnimationGraphPlayer>(host).unwrap();
    assert_eq!(player.skeletal_scalars().len(), 1);
    assert!(
        (player.skeletal_scalars()[0] - 0.5).abs() < 1e-4,
        "expected blended scalar 0.5, got {:?}",
        player.skeletal_scalars()
    );
    // Joint 1 synced at midpoint rotation ~0.5 rad; Joint 0 untouched.
    assert!(
        world
            .get::<Transform>(j1)
            .unwrap()
            .orientation()
            .angle_between(Quat::from_rotation_z(0.5))
            < 1e-3
    );
    // Root motion at 0.5 blend: average of 2.0/0.5s (4 m/s) and 6.0/0.5s (12 m/s) = 8 m/s * 0.025s = 0.2m!
    let rm = world.get::<RootMotion3d>(host).unwrap().delta();
    assert!(
        (rm.translation.x - 0.2).abs() < 1e-3,
        "expected blended PCLIP root motion 0.2m, got {:?}",
        rm.translation
    );
}

#[test]
fn graph_named_blendspace_sync_groups_keep_walk_and_run_phase_locked() {
    let mut app = build_app();
    // Walk cycle = 1.0s, Run cycle = 0.5s (2x cadence). Both map normalized phase [0..1] -> x in [0..1].
    let walk_clip = add_asset(
        app.world_mut().unwrap(),
        linear_vec3_clip(
            Duration::from_secs(1),
            PropertyPlaybackMode::Loop,
            Vec3::ZERO,
            Vec3::new(1.0, 0.0, 0.0),
        ),
    )
    .unwrap();
    let run_clip = add_asset(
        app.world_mut().unwrap(),
        linear_vec3_clip(
            Duration::from_millis(500),
            PropertyPlaybackMode::Loop,
            Vec3::ZERO,
            Vec3::new(1.0, 0.0, 0.0),
        ),
    )
    .unwrap();

    let machine = AnimationNode::StateMachine(StateMachineNode {
        initial: 0,
        states: vec![
            AnimationState::new(
                "walk",
                AnimationNode::Blend1D(Blend1DNode {
                    parameter: "stride".into(),
                    samples: vec![(0.0, ClipNode::new(walk_clip).into())],
                    time_sync: BlendTimeSync::Phase,
                }),
            ),
            AnimationState::new(
                "run",
                AnimationNode::Blend1D(Blend1DNode {
                    parameter: "stride".into(),
                    samples: vec![(0.0, ClipNode::new(run_clip).into())],
                    time_sync: BlendTimeSync::Phase,
                }),
            ),
        ],
        aliases: Vec::new(),
        transitions: Vec::new(),
    });
    let graph = AnimationGraph::new(
        machine,
        [AnimParameter::new("stride", AnimParam::Float(0.0))],
    )
    .unwrap()
    .with_state_sync_group(&[], "walk", "locomotion", SyncGroupRole::Auto)
    .unwrap()
    .with_state_sync_group(&[], "run", "locomotion", SyncGroupRole::Auto)
    .unwrap();
    let graph_handle = add_asset(app.world_mut().unwrap(), graph).unwrap();

    let entity = app
        .world_mut()
        .unwrap()
        .spawn((Transform::IDENTITY, AnimationGraphPlayer::new(graph_handle)))
        .id();

    // Advance walk 14 ticks (14 * 25ms = 0.35s => normalized phase 0.35).
    for _ in 0..14 {
        app.step_fixed_simulation(STEP).unwrap();
    }
    let phase_before_cut = app
        .world()
        .get::<AnimationGraphPlayer>(entity)
        .unwrap()
        .sync_group_phase("locomotion")
        .unwrap();
    assert!((phase_before_cut - 0.35).abs() < 1e-6);

    // Capture checkpoint before crossfading into "run" (period 0.5s).
    let cp = app.capture_fixed_timeline().unwrap();

    // Crossfade walk -> run over 100ms (4 ticks). Because both are in sync group "locomotion",
    // "run" MUST inherit phase 0.35 (never reset to 0.0) and stay phase-locked with "walk"!
    app.world_mut()
        .unwrap()
        .get_mut::<AnimationGraphPlayer>(entity)
        .unwrap()
        .cross_fade_state("root", "run", Duration::from_millis(100))
        .unwrap();

    for _ in 0..4 {
        app.step_fixed_simulation(STEP).unwrap();
        let phase = app
            .world()
            .get::<AnimationGraphPlayer>(entity)
            .unwrap()
            .sync_group_phase("locomotion")
            .unwrap();
        let x = app.world().get::<Transform>(entity).unwrap().translation.x;
        // Because walk(phase) == phase and run(phase) == phase, ANY crossfade weight between
        // walk and run produces x == phase (zero foot-phase drift/scissoring!).
        assert!(
            (f64::from(x) - phase).abs() < 1e-4,
            "walk & run diverged out of sync group phase: x={x}, phase={phase}"
        );
    }

    let expected_cycles = app
        .world()
        .get::<AnimationGraphPlayer>(entity)
        .unwrap()
        .sync_group_cycles("locomotion")
        .unwrap();
    assert!(expected_cycles > 0.45);

    // Rollback restores exact sync_group phase & cycles!
    app.restore_fixed_timeline(&cp).unwrap();
    let restored_phase = app
        .world()
        .get::<AnimationGraphPlayer>(entity)
        .unwrap()
        .sync_group_phase("locomotion")
        .unwrap();
    assert_eq!(restored_phase, phase_before_cut);
}

#[test]
fn graph_notify_state_windows_begin_tick_end_and_rollback_determinism() {
    let mut app = build_app();
    let clip = add_asset(
        app.world_mut().unwrap(),
        linear_vec3_clip(
            Duration::from_millis(200),
            PropertyPlaybackMode::Loop,
            Vec3::ZERO,
            Vec3::X,
        ),
    )
    .unwrap();
    let graph = AnimationGraph::new(ClipNode::new(clip).into(), []).unwrap();
    let graph_handle = add_asset(app.world_mut().unwrap(), graph).unwrap();

    let mut player = AnimationGraphPlayer::new(graph_handle);
    player
        .set_notify_windows(
            clip,
            vec![AnimNotifyStateWindow::new(
                "attack_hitbox",
                Duration::from_millis(50),
                Duration::from_millis(125),
            )],
        )
        .unwrap();
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((Transform::IDENTITY, player))
        .id();

    let collect_at = |app: &App, tick_index: u64| -> Vec<AnimNotifyStateEvent> {
        app.world()
            .resource::<FixedEventLog<FixedMessage<AnimNotifyStateEvent>>>()
            .at(tick_index)
            .iter()
            .map(|msg| msg.0.clone())
            .collect()
    };

    // Tick 1: t=25ms (outside) -> none
    app.step_fixed_simulation(STEP).unwrap();
    assert!(collect_at(&app, 1).is_empty());

    // Tick 2: t=50ms -> Begin!
    app.step_fixed_simulation(STEP).unwrap();
    let e2 = collect_at(&app, 2);
    assert_eq!(e2.len(), 1);
    assert_eq!(e2[0].phase, AnimNotifyStatePhase::Begin);
    assert_eq!(e2[0].name, "attack_hitbox");
    assert_eq!(e2[0].entity, entity);

    // Tick 3: t=75ms -> Tick! Capture checkpoint right here mid-window.
    app.step_fixed_simulation(STEP).unwrap();
    let e3 = collect_at(&app, 3);
    assert_eq!(e3.len(), 1);
    assert_eq!(e3[0].phase, AnimNotifyStatePhase::Tick);
    let checkpoint = app.capture_fixed_timeline().unwrap();
    let cp_bytes = fixed_checkpoint_bytes(&app);

    // Advance Ticks 4..10 across End (t=125ms), loop wrap (t=200ms), and second Begin (t=250ms)!
    let mut first_run = Vec::new();
    for tick in 4..=10 {
        app.step_fixed_simulation(STEP).unwrap();
        first_run.extend(collect_at(&app, tick));
    }
    let phases: Vec<AnimNotifyStatePhase> = first_run.iter().map(|e| e.phase).collect();
    // Tick 4 (100ms): Tick; Tick 5 (125ms): End; Tick 6..9 (150..225ms): none; Tick 10 (250ms): Begin
    assert_eq!(
        phases,
        vec![
            AnimNotifyStatePhase::Tick,
            AnimNotifyStatePhase::End,
            AnimNotifyStatePhase::Begin,
        ]
    );
    let first_end_bytes = fixed_checkpoint_bytes(&app);

    // Roll back to Tick 3 mid-window and replay Ticks 4..10 -> exact identical event stream & digest!
    app.restore_fixed_timeline(&checkpoint).unwrap();
    assert_eq!(fixed_checkpoint_bytes(&app), cp_bytes);
    let mut replay_run = Vec::new();
    for tick in 4..=10 {
        app.step_fixed_simulation(STEP).unwrap();
        replay_run.extend(collect_at(&app, tick));
    }
    assert_eq!(replay_run, first_run);
    assert_eq!(fixed_checkpoint_bytes(&app), first_end_bytes);
}

#[test]
fn graph_uro_decimation_keeps_clocks_notify_windows_and_root_motion_invariant() {
    let mut app = build_app();
    let skel =
        Arc::new(SkeletonAsset::new(vec![joint("root", None, Transform::IDENTITY)]).unwrap());
    let frames: Vec<Vec<prepose::Transform>> = (0..5)
        .map(|f| {
            vec![prepose::Transform::new(
                Vec3::new(0.0, f as f32, 0.0),
                Quat::IDENTITY,
                Vec3::ONE,
            )]
        })
        .collect();
    let rm_frames: Vec<(Vec3, Quat)> = (0..5)
        .map(|f| (Vec3::new(f as f32 * 0.5, 0.0, 0.0), Quat::IDENTITY))
        .collect();
    let pclip = SkeletalClipAsset::from_bytes(build_pclip_bytes(
        &frames,
        10,
        true,
        None,
        Some(((Vec3::new(2.5, 0.0, 0.0), Quat::IDENTITY), rm_frames)),
        &[],
    ))
    .unwrap();
    let pclip_handle = add_asset(app.world_mut().unwrap(), pclip).unwrap();
    let graph = AnimationGraph::new_skeletal(ClipNode::skeletal(pclip_handle).into(), []).unwrap();
    let graph_handle = add_asset(app.world_mut().unwrap(), graph).unwrap();

    let spawn_char = |world: &mut World, cadence: AnimationUpdateCadence| -> Entity {
        let host = world.spawn(Transform::IDENTITY).id();
        let j0 = world.spawn((Transform::IDENTITY, ChildOf(host))).id();
        let skin = MeshSkin3d::new(skel.clone(), vec![j0]).unwrap();
        let buf = SkinPoseBuffer3d::from_skin(&skin).unwrap();
        let mut player = AnimationGraphPlayer::new(graph_handle);
        player.set_update_cadence(cadence);
        player
            .set_skeletal_notify_windows(
                pclip_handle,
                vec![AnimNotifyStateWindow::new(
                    "footstep",
                    Duration::from_millis(100),
                    Duration::from_millis(250),
                )],
            )
            .unwrap();
        world
            .entity_mut(host)
            .insert((skin, buf, RootMotion3d::new(None), player));
        host
    };

    let full = spawn_char(app.world_mut().unwrap(), AnimationUpdateCadence::EVERY_TICK);
    let lod4 = spawn_char(app.world_mut().unwrap(), AnimationUpdateCadence::every(4));
    let offscreen = spawn_char(
        app.world_mut().unwrap(),
        AnimationUpdateCadence::offscreen(),
    );

    let mut rm_full = RootMotionDelta::IDENTITY;
    let mut rm_lod4 = RootMotionDelta::IDENTITY;
    let mut rm_offscreen = RootMotionDelta::IDENTITY;
    let mut events_full = Vec::new();
    let mut events_lod4 = Vec::new();
    let mut events_offscreen = Vec::new();

    for tick in 1..=16u64 {
        app.step_fixed_simulation(STEP).unwrap();
        let world = app.world();
        rm_full = rm_full.then(world.get::<RootMotion3d>(full).unwrap().delta());
        rm_lod4 = rm_lod4.then(world.get::<RootMotion3d>(lod4).unwrap().delta());
        rm_offscreen = rm_offscreen.then(world.get::<RootMotion3d>(offscreen).unwrap().delta());

        for msg in world
            .resource::<FixedEventLog<FixedMessage<AnimNotifyStateEvent>>>()
            .at(tick)
        {
            let sig = (
                msg.0.name.clone(),
                msg.0.phase,
                msg.0.clip_time,
                msg.0.normalized_time.to_bits(),
            );
            if msg.0.entity == full {
                events_full.push(sig);
            } else if msg.0.entity == lod4 {
                events_lod4.push(sig);
            } else if msg.0.entity == offscreen {
                events_offscreen.push(sig);
            }
        }
    }

    let world = app.world();
    assert_eq!(
        world.get::<AnimationGraphPlayer>(full).unwrap().uro_tick(),
        16
    );
    assert_eq!(
        world
            .get::<AnimationGraphPlayer>(full)
            .unwrap()
            .uro_skipped_pose_evals(),
        0
    );
    assert_eq!(
        world
            .get::<AnimationGraphPlayer>(lod4)
            .unwrap()
            .uro_skipped_pose_evals(),
        12
    );
    assert_eq!(
        world
            .get::<AnimationGraphPlayer>(offscreen)
            .unwrap()
            .uro_skipped_pose_evals(),
        16
    );
    // Root motion & notify windows are 100% BIT-IDENTICAL across full, 1-in-4 URO, and offscreen!
    assert_eq!(rm_full, rm_lod4);
    assert_eq!(rm_full, rm_offscreen);
    assert!(rm_full.translation.x > 1.5);
    assert!(!events_full.is_empty());
    assert_eq!(events_full, events_lod4);
    assert_eq!(events_full, events_offscreen);
    let fixed_local = |e| {
        world
            .get::<SkinPoseBuffer3d>(e)
            .unwrap()
            .pose()
            .local(afterpose::BoneId(0))
    };
    assert_eq!(fixed_local(full), fixed_local(offscreen));
    assert_eq!(fixed_local(full), fixed_local(lod4));
    assert!(
        world
            .get::<AnimationGraphPlayer>(offscreen)
            .unwrap()
            .presented_locals()
            .is_none()
    );
}

#[test]
fn graph_afterpose_single_cut_inertialization_smooths_and_replays_on_rollback() {
    let mut app = build_app();
    let skel =
        Arc::new(SkeletonAsset::new(vec![joint("bone", None, Transform::IDENTITY)]).unwrap());

    let pose_a_frame = vec![prepose::Transform::new(
        Vec3::new(0.0, 0.0, 0.0),
        Quat::IDENTITY,
        Vec3::ONE,
    )];
    let pose_b_frame = vec![prepose::Transform::new(
        Vec3::new(10.0, 0.0, 0.0),
        Quat::from_rotation_y(FRAC_PI_2),
        Vec3::ONE,
    )];
    let clip_a = add_asset(
        app.world_mut().unwrap(),
        SkeletalClipAsset::from_bytes(build_pclip_bytes(
            &[pose_a_frame],
            30,
            false,
            None,
            None,
            &[],
        ))
        .unwrap(),
    )
    .unwrap();
    let clip_b = add_asset(
        app.world_mut().unwrap(),
        SkeletalClipAsset::from_bytes(build_pclip_bytes(
            &[pose_b_frame],
            30,
            false,
            None,
            None,
            &[],
        ))
        .unwrap(),
    )
    .unwrap();

    let machine = AnimationNode::StateMachine(StateMachineNode {
        initial: 0,
        states: vec![
            AnimationState::new("pose_a", ClipNode::skeletal(clip_a).into()),
            AnimationState::new("pose_b", ClipNode::skeletal(clip_b).into()),
        ],
        aliases: Vec::new(),
        transitions: Vec::new(),
    });
    let graph = AnimationGraph::new_skeletal(machine, []).unwrap();
    let graph_handle = add_asset(app.world_mut().unwrap(), graph).unwrap();

    let world = app.world_mut().unwrap();
    let host = world.spawn(Transform::IDENTITY).id();
    let j0 = world.spawn((Transform::IDENTITY, ChildOf(host))).id();
    let skin = MeshSkin3d::new(skel, vec![j0]).unwrap();
    let buf = SkinPoseBuffer3d::from_skin(&skin)
        .unwrap()
        .with_ecs_sync_palette_joints([0]);
    let mut player = AnimationGraphPlayer::new(graph_handle);
    player
        .set_transition_blend_mode(TransitionBlendMode::Inertialize {
            halflife_secs: 0.12,
        })
        .unwrap();
    world.entity_mut(host).insert((skin, buf, player));

    // Settle on pose_a for 2 ticks so inertializer captures outgoing state.
    app.step_fixed_simulation(STEP).unwrap();
    app.step_fixed_simulation(STEP).unwrap();
    assert!(
        !app.world()
            .get::<AnimationGraphPlayer>(host)
            .unwrap()
            .is_inertializing()
    );

    // Single-cut inertialize to pose_b!
    app.world_mut()
        .unwrap()
        .get_mut::<AnimationGraphPlayer>(host)
        .unwrap()
        .inertialize_state("root", "pose_b", 0.12)
        .unwrap();

    // Tick 1 after cut: smoothly bridges gap without popping straight to 10.0!
    app.step_fixed_simulation(STEP).unwrap();
    let x1 = app
        .world()
        .get::<AnimationGraphPlayer>(host)
        .unwrap()
        .presented_locals()
        .unwrap()[0]
        .translation
        .x;
    assert_eq!(
        app.world()
            .get::<SkinPoseBuffer3d>(host)
            .unwrap()
            .pose()
            .local(afterpose::BoneId(0))
            .translation
            .x,
        10.0
    );
    assert!(
        x1 > 0.05 && x1 < 6.0,
        "expected smooth afterpose inertialized step between 0 and 10, got x1={x1}"
    );
    assert!(
        app.world()
            .get::<AnimationGraphPlayer>(host)
            .unwrap()
            .is_inertializing()
    );

    // Capture checkpoint mid-inertialization after tick 2.
    app.step_fixed_simulation(STEP).unwrap();
    let checkpoint = app.capture_fixed_timeline().unwrap();
    let cp_bytes = fixed_checkpoint_bytes(&app);

    // Advance 30 ticks (~0.75s) -> converges smoothly to pose_b (x=10, rot=FRAC_PI_2).
    let mut trajectory = Vec::new();
    for _ in 0..30 {
        app.step_fixed_simulation(STEP).unwrap();
        let tr = app
            .world()
            .get::<SkinPoseBuffer3d>(host)
            .unwrap()
            .pose()
            .local(afterpose::BoneId(0));
        trajectory.push((tr.translation, tr.rotation));
    }
    let final_tr = trajectory.last().unwrap();
    assert!(
        (final_tr.0.x - 10.0).abs() < 0.05,
        "inertializer failed to converge to target translation: {:?}",
        final_tr.0
    );
    assert!(
        final_tr.1.angle_between(Quat::from_rotation_y(FRAC_PI_2)) < 0.05,
        "inertializer failed to converge to target rotation: {:?}",
        final_tr.1
    );
    let final_bytes = fixed_checkpoint_bytes(&app);

    // Rollback to mid-inertialization checkpoint and replay -> bit-exact trajectory & digest!
    app.restore_fixed_timeline(&checkpoint).unwrap();
    assert_eq!(fixed_checkpoint_bytes(&app), cp_bytes);
    assert!(
        !app.world()
            .get::<AnimationGraphPlayer>(host)
            .unwrap()
            .is_inertializing()
    );
    let mut replay_trajectory = Vec::new();
    for _ in 0..30 {
        app.step_fixed_simulation(STEP).unwrap();
        let tr = app
            .world()
            .get::<SkinPoseBuffer3d>(host)
            .unwrap()
            .pose()
            .local(afterpose::BoneId(0));
        replay_trajectory.push((tr.translation, tr.rotation));
    }
    assert_eq!(replay_trajectory, trajectory);
    assert_eq!(fixed_checkpoint_bytes(&app), final_bytes);

    // Also verify property-clip Transform single-cut inertialization on NPAN graphs!
    let npan_a = add_asset(
        app.world_mut().unwrap(),
        linear_vec3_clip(
            Duration::from_secs(1),
            PropertyPlaybackMode::Loop,
            Vec3::ZERO,
            Vec3::ZERO,
        ),
    )
    .unwrap();
    let npan_b = add_asset(
        app.world_mut().unwrap(),
        linear_vec3_clip(
            Duration::from_secs(1),
            PropertyPlaybackMode::Loop,
            Vec3::new(8.0, 0.0, 0.0),
            Vec3::new(8.0, 0.0, 0.0),
        ),
    )
    .unwrap();
    let npan_graph = AnimationGraph::new(
        AnimationNode::StateMachine(StateMachineNode {
            initial: 0,
            states: vec![
                AnimationState::new("a", ClipNode::new(npan_a).into()),
                AnimationState::new("b", ClipNode::new(npan_b).into()),
            ],
            aliases: Vec::new(),
            transitions: Vec::new(),
        }),
        [],
    )
    .unwrap();
    let npan_graph_h = add_asset(app.world_mut().unwrap(), npan_graph).unwrap();
    let prop_ent = app
        .world_mut()
        .unwrap()
        .spawn((Transform::IDENTITY, AnimationGraphPlayer::new(npan_graph_h)))
        .id();
    app.step_fixed_simulation(STEP).unwrap();
    app.world_mut()
        .unwrap()
        .get_mut::<AnimationGraphPlayer>(prop_ent)
        .unwrap()
        .inertialize_state("root", "b", 0.12)
        .unwrap();
    app.step_fixed_simulation(STEP).unwrap();
    assert_eq!(
        app.world()
            .get::<Transform>(prop_ent)
            .unwrap()
            .translation
            .x,
        8.0
    );
    let px1 = presented_x(&app, prop_ent);
    assert!(
        px1 > 0.05 && px1 < 5.0,
        "NPAN single-cut inertializer should bridge smoothly: px1={px1}"
    );
}

#[derive(Clone, Copy)]
enum ScaleChannelMode {
    Constant,
    Animated,
}

/// Builds a spec-valid `PCLIP` v0.1 fixture that encodes scale channels as either Constant (from
/// frame 0) or Animated (per frame) with raw f32 precision.
fn build_pclip_bytes_with_scales(
    frames: &[Vec<prepose::Transform>],
    fps: u32,
    looping: bool,
    scale_mode: ScaleChannelMode,
) -> Vec<u8> {
    use prepose::format;

    let logical_frames = frames.len() as u32;
    assert!((1..=16).contains(&logical_frames));
    let joint_count = frames[0].len();
    let full_mask = format::full_resident_mask(logical_frames as u8);
    let mut req_features = if looping {
        format::required_features::LOOP_WRAP
    } else {
        0
    };
    if matches!(scale_mode, ScaleChannelMode::Animated) {
        req_features |= format::required_features::HAS_ANIMATED_SCALE;
    }

    let mut words: Vec<u32> = vec![0u32; format::FRONT_MATTER_WORDS];
    let mut sections = [(0u32, 0u32); format::SECTION_COUNT];

    let sec0_off = words.len() as u32;
    let cw = joint_count.div_ceil(16);
    let groups = joint_count.div_ceil(32);
    let scale_code: u32 = match scale_mode {
        ScaleChannelMode::Constant => 1,
        ScaleChannelMode::Animated => 2,
    };
    for ch in 0..3 {
        let code = if ch < 2 { 2u32 } else { scale_code };
        for w_idx in 0..cw {
            let mut w = 0u32;
            for j in 0..16 {
                if w_idx * 16 + j < joint_count {
                    w |= code << (2 * j);
                }
            }
            words.push(w);
        }
    }
    // Constant prefix counts per group for ch 0, 1, 2
    for ch in 0..3 {
        for g in 0..groups {
            let cnt = if ch == 2 && matches!(scale_mode, ScaleChannelMode::Constant) {
                (g * 32) as u32
            } else {
                0
            };
            words.push(cnt);
        }
    }
    // Animated prefix counts per group for ch 0, 1, 2
    for ch in 0..3 {
        for g in 0..groups {
            let animated = if ch < 2 || matches!(scale_mode, ScaleChannelMode::Animated) {
                (g * 32) as u32
            } else {
                0
            };
            words.push(animated << 16);
        }
    }
    sections[0] = (sec0_off, words.len() as u32 - sec0_off);

    // Section [1]: Constants
    if matches!(scale_mode, ScaleChannelMode::Constant) {
        let sec1_off = words.len() as u32;
        for tr in &frames[0] {
            for c in tr.scale.to_array() {
                words.push(c.to_bits());
            }
        }
        sections[1] = (sec1_off, words.len() as u32 - sec1_off);
    }

    // Section [2]: Clip Ranges
    let sec2_off = words.len() as u32;
    let anim_scale_count = if matches!(scale_mode, ScaleChannelMode::Animated) {
        joint_count
    } else {
        0
    };
    let range_words = 2 * joint_count * 4 + 2 * joint_count * 3 + 2 * anim_scale_count * 3;
    words.extend(std::iter::repeat_n(0u32, range_words));
    sections[2] = (sec2_off, range_words as u32);

    // Section [3]: Segment Directory
    let sec3_off = words.len() as u32;
    words.extend(std::iter::repeat_n(0u32, format::SEGMENT_DESC_WORDS));
    sections[3] = (sec3_off, format::SEGMENT_DESC_WORDS as u32);

    // Section [4]: Transform Payload
    let sec4_off = words.len() as u32;
    let fmt_off = words.len() as u32;
    let mut fmt_bytes = Vec::with_capacity(joint_count * 2 + anim_scale_count);
    fmt_bytes.extend(std::iter::repeat_n(format::WIDTH_QUAT_F32, joint_count));
    fmt_bytes.extend(std::iter::repeat_n(format::WIDTH_RAW, joint_count));
    fmt_bytes.extend(std::iter::repeat_n(format::WIDTH_RAW, anim_scale_count));
    words.extend(pack_bytes_as_words(&fmt_bytes));

    let prefix_off = words.len() as u32;
    for g in 0..joint_count.div_ceil(8) {
        words.push((g * 8 * 128) as u32);
    }
    let rot_bits = joint_count * 128;
    for g in 0..joint_count.div_ceil(8) {
        words.push((rot_bits + g * 8 * 96) as u32);
    }
    let trans_end_bits = rot_bits + joint_count * 96;
    for g in 0..anim_scale_count.div_ceil(8) {
        words.push((trans_end_bits + g * 8 * 96) as u32);
    }

    let anim_off = words.len() as u32;
    let bits_per_frame = (joint_count as u32) * (128 + 96) + (anim_scale_count as u32) * 96;
    for frame in frames {
        for tr in frame {
            for c in tr.rotation.normalize().to_array() {
                words.push(c.to_bits());
            }
        }
        for tr in frame {
            for c in tr.translation.to_array() {
                words.push(c.to_bits());
            }
        }
        if matches!(scale_mode, ScaleChannelMode::Animated) {
            for tr in frame {
                for c in tr.scale.to_array() {
                    words.push(c.to_bits());
                }
            }
        }
    }
    sections[4] = (sec4_off, words.len() as u32 - sec4_off);

    let s3 = sec3_off as usize;
    words[s3] = logical_frames;
    words[s3 + 1] = full_mask;
    words[s3 + 2] = bits_per_frame;
    words[s3 + 3] = fmt_off;
    words[s3 + 4] = 0;
    words[s3 + 5] = prefix_off;
    words[s3 + 6] = anim_off;
    words[s3 + 7] = bits_per_frame * full_mask.count_ones();

    while !words.len().is_multiple_of(4) {
        words.push(0);
    }
    let total_words = words.len() as u32;
    words[0] = format::MAGIC;
    words[1] = u32::from(format::VERSION_MAJOR) | (u32::from(format::VERSION_MINOR) << 16);
    words[2] = total_words;
    words[3] = req_features;
    words[4] = 0;
    words[5] = joint_count as u32;
    words[6] = logical_frames;
    words[7] = fps;
    words[8] = 1;
    words[9] = 1;
    words[10] = u32::from(format::SEGMENT_SHIFT_16)
        | (u32::from(format::DefaultPoseSource::Identity as u8) << 8)
        | (u32::from(format::AdditiveMode::None as u8) << 16);
    words[11] = 0x1234_5678;
    words[12] = 0x9ABC_DEF0;
    words[13] = (joint_count as u32) | ((joint_count as u32) << 16);
    words[14] = anim_scale_count as u32;
    words[15] = 0;
    for (i, &(off, len)) in sections.iter().enumerate() {
        words[format::COMMON_HEADER_WORDS + i * 2] = off;
        words[format::COMMON_HEADER_WORDS + i * 2 + 1] = len;
    }

    let mut bytes = Vec::with_capacity(words.len() * 4);
    for &w in &words {
        push_u32(&mut bytes, w);
    }
    let hash = format::compute_content_hash(&bytes);
    write_u32_at(&mut bytes, 15, hash);
    bytes
}

#[test]
fn p1_01_mesh_skin_only_fixed_rollback_restores_joints_even_across_uro_skip() {
    let mut app = build_app();
    let skel = Arc::new(
        SkeletonAsset::new(vec![
            joint("root", None, Transform::IDENTITY),
            joint("child", Some(0), Transform::from_translation(Vec3::Y)),
        ])
        .unwrap(),
    );
    let frames: Vec<Vec<prepose::Transform>> = (0..10)
        .map(|f| {
            vec![
                prepose::Transform::new(
                    Vec3::new(f as f32 * 0.5, 0.0, 0.0),
                    Quat::IDENTITY,
                    Vec3::ONE,
                ),
                prepose::Transform::new(Vec3::Y, Quat::from_rotation_z(f as f32 * 0.1), Vec3::ONE),
            ]
        })
        .collect();
    let clip_a = add_asset(
        app.world_mut().unwrap(),
        SkeletalClipAsset::from_bytes(build_pclip_bytes(&frames, 10, true, None, None, &[]))
            .unwrap(),
    )
    .unwrap();
    let frames_b: Vec<Vec<prepose::Transform>> = (0..10)
        .map(|f| {
            vec![
                prepose::Transform::new(
                    Vec3::new(-(f as f32), 0.0, 0.0),
                    Quat::IDENTITY,
                    Vec3::ONE,
                ),
                prepose::Transform::new(Vec3::Y, Quat::from_rotation_x(f as f32 * 0.2), Vec3::ONE),
            ]
        })
        .collect();
    let clip_b = add_asset(
        app.world_mut().unwrap(),
        SkeletalClipAsset::from_bytes(build_pclip_bytes(&frames_b, 10, true, None, None, &[]))
            .unwrap(),
    )
    .unwrap();
    let graph = AnimationGraph::new_skeletal(ClipNode::skeletal(clip_a).into(), []).unwrap();
    let graph_handle = add_asset(app.world_mut().unwrap(), graph).unwrap();

    // Spawn MeshSkin3d ONLY (no AnimationTargetEntities!) + SkinPoseBuffer3d + URO every(4).
    let world = app.world_mut().unwrap();
    let host = world.spawn(Transform::IDENTITY).id();
    let j0 = world.spawn((Transform::IDENTITY, ChildOf(host))).id();
    let j1 = world
        .spawn((Transform::from_translation(Vec3::Y), ChildOf(j0)))
        .id();
    let skin = MeshSkin3d::new(skel, vec![j0, j1]).unwrap();
    let buf = SkinPoseBuffer3d::from_skin(&skin).unwrap();
    let mut player = AnimationGraphPlayer::new(graph_handle);
    player.set_update_cadence(AnimationUpdateCadence::every(4));
    player
        .set_skeletal_notify_windows(
            clip_a,
            vec![AnimNotifyStateWindow::new(
                "w",
                Duration::from_millis(10),
                Duration::from_millis(50),
            )],
        )
        .unwrap();
    world.entity_mut(host).insert((skin, buf, player));

    // Tick 1 evaluates (uro_tick 0 -> eval); capture checkpoint AND verify fixed_checkpoint_entities
    // includes MeshSkin3d joints j0 & j1 even with NO AnimationTargetEntities (P1-1)!
    app.step_fixed_simulation(STEP).unwrap();
    let mut scope = Vec::new();
    app.fixed_checkpoint_entities(&mut scope);
    assert!(
        scope.contains(&j0) && scope.contains(&j1),
        "AnimationGraphPlayer::related() must export MeshSkin3d joints for rollback spatial capture: scope={scope:?}"
    );
    let expected_j0 = *app.world().get::<Transform>(j0).unwrap();
    let expected_j1 = *app.world().get::<Transform>(j1).unwrap();
    // Capture spatial Transforms over `scope` (mirroring nara_net::RollbackWorldRunner).
    let saved_transforms: Vec<(Entity, Transform)> = scope
        .iter()
        .filter_map(|&e| Some((e, *app.world().get::<Transform>(e)?)))
        .collect();
    let cp = app.capture_fixed_timeline().unwrap();
    let cp_digest = fixed_checkpoint_bytes(&app);

    // Verify P2-3: swapping anonymous SkeletalClipAsset notify binding changes digest!
    let mut alt_digest_world = app
        .world()
        .get::<AnimationGraphPlayer>(host)
        .unwrap()
        .clone();
    alt_digest_world
        .set_skeletal_notify_windows(
            clip_b,
            vec![AnimNotifyStateWindow::new(
                "w",
                Duration::from_millis(10),
                Duration::from_millis(50),
            )],
        )
        .unwrap();
    let mut alt_bytes = FixedBytes::new(&|_| None);
    use nara_app::FixedCheckpoint;
    alt_digest_world.encode(app.world(), host, &mut alt_bytes);
    let mut orig_bytes = FixedBytes::new(&|_| None);
    app.world()
        .get::<AnimationGraphPlayer>(host)
        .unwrap()
        .encode(app.world(), host, &mut orig_bytes);
    assert_ne!(
        orig_bytes.finish(),
        alt_bytes.finish(),
        "anonymous SkeletalClipAsset notify bindings must have distinct checkpoint digests"
    );

    // Advance 4 ticks so j0 and j1 move to a future pose, AND mutate SkinPoseBuffer3d root (P2-2).
    app.step_fixed_simulation(STEP).unwrap();
    let next_j0 = *app.world().get::<Transform>(j0).unwrap();
    let next_j1 = *app.world().get::<Transform>(j1).unwrap();
    assert_ne!(next_j0, expected_j0);
    for _ in 0..3 {
        app.step_fixed_simulation(STEP).unwrap();
    }
    app.world_mut()
        .unwrap()
        .get_mut::<SkinPoseBuffer3d>(host)
        .unwrap()
        .pose_mut()
        .set_root(Affine3A::from_translation(Vec3::new(99.0, 0.0, 0.0)));
    assert_ne!(*app.world().get::<Transform>(j0).unwrap(), expected_j0);

    // Rollback to tick 1 (restoring both FixedCheckpoint timeline & scoped spatial Transforms)
    // -> BOTH j0/j1 ECS transforms AND SkinPoseBuffer3d root MUST restore cleanly, even when
    // the very next tick is a URO skipped tick!
    app.restore_fixed_timeline(&cp).unwrap();
    for &(e, tf) in &saved_transforms {
        *app.world_mut().unwrap().get_mut::<Transform>(e).unwrap() = tf;
    }
    assert_eq!(fixed_checkpoint_bytes(&app), cp_digest);
    assert_eq!(*app.world().get::<Transform>(j0).unwrap(), expected_j0);
    assert_eq!(*app.world().get::<Transform>(j1).unwrap(), expected_j1);
    assert_eq!(
        app.world()
            .get::<SkinPoseBuffer3d>(host)
            .unwrap()
            .pose()
            .root(),
        Affine3A::IDENTITY
    );
    app.step_fixed_simulation(STEP).unwrap();
    assert_eq!(*app.world().get::<Transform>(j0).unwrap(), next_j0);
    assert_eq!(*app.world().get::<Transform>(j1).unwrap(), next_j1);
}

#[test]
fn p1_04_direct_clip_sync_group_fires_exit_time_for_property_and_skeletal() {
    // 1) Property direct Clip bound to a Named Sync Group with exit_time = 0.5 on 1.0s clip.
    let mut app = build_app();
    let clip_a = add_asset(
        app.world_mut().unwrap(),
        linear_vec3_clip(
            Duration::from_secs(1),
            PropertyPlaybackMode::Loop,
            Vec3::ZERO,
            Vec3::X,
        ),
    )
    .unwrap();
    let clip_b = add_asset(
        app.world_mut().unwrap(),
        linear_vec3_clip(
            Duration::from_secs(1),
            PropertyPlaybackMode::Loop,
            Vec3::Y,
            Vec3::Y,
        ),
    )
    .unwrap();
    let machine = AnimationNode::StateMachine(StateMachineNode {
        initial: 0,
        states: vec![
            AnimationState::new("a", ClipNode::new(clip_a).into()),
            AnimationState::new("b", ClipNode::new(clip_b).into()),
        ],
        aliases: Vec::new(),
        transitions: vec![StateTransition {
            from: TransitionSource::State(0),
            to: 1,
            conditions: Vec::new(),
            exit_time: Some(0.5),
            crossfade: Duration::ZERO,
        }],
    });
    let graph = AnimationGraph::new(machine, [])
        .unwrap()
        .with_state_sync_group(&[], "a", "loco", SyncGroupRole::Auto)
        .unwrap();
    let gh = add_asset(app.world_mut().unwrap(), graph).unwrap();
    let e_prop = app
        .world_mut()
        .unwrap()
        .spawn((Transform::IDENTITY, AnimationGraphPlayer::new(gh)))
        .id();

    for _ in 0..19 {
        app.step_fixed_simulation(STEP).unwrap();
    }
    assert_eq!(
        app.world()
            .get::<AnimationGraphPlayer>(e_prop)
            .unwrap()
            .current_state(),
        Some("a")
    );
    // Tick 20 reaches 500ms (0.5 cycles) -> MUST transition to "b"!
    app.step_fixed_simulation(STEP).unwrap();
    assert_eq!(
        app.world()
            .get::<AnimationGraphPlayer>(e_prop)
            .unwrap()
            .current_state(),
        Some("b")
    );

    // 2) Skeletal direct Clip bound to a Named Sync Group with exit_time = 0.5 on 0.5s clip.
    let skel =
        Arc::new(SkeletonAsset::new(vec![joint("root", None, Transform::IDENTITY)]).unwrap());
    let frames: Vec<Vec<prepose::Transform>> =
        (0..5).map(|_| vec![prepose::Transform::IDENTITY]).collect();
    let sclip_a = add_asset(
        app.world_mut().unwrap(),
        SkeletalClipAsset::from_bytes(build_pclip_bytes(&frames, 10, true, None, None, &[]))
            .unwrap(),
    )
    .unwrap();
    let sclip_b = add_asset(
        app.world_mut().unwrap(),
        SkeletalClipAsset::from_bytes(build_pclip_bytes(&frames, 10, true, None, None, &[]))
            .unwrap(),
    )
    .unwrap();
    let smachine = AnimationNode::StateMachine(StateMachineNode {
        initial: 0,
        states: vec![
            AnimationState::new("sa", ClipNode::skeletal(sclip_a).into()),
            AnimationState::new("sb", ClipNode::skeletal(sclip_b).into()),
        ],
        aliases: Vec::new(),
        transitions: vec![StateTransition {
            from: TransitionSource::State(0),
            to: 1,
            conditions: Vec::new(),
            exit_time: Some(0.5),
            crossfade: Duration::ZERO,
        }],
    });
    let sgraph = AnimationGraph::new_skeletal(smachine, [])
        .unwrap()
        .with_state_sync_group(&[], "sa", "sk_loco", SyncGroupRole::Auto)
        .unwrap();
    let sgh = add_asset(app.world_mut().unwrap(), sgraph).unwrap();
    let world = app.world_mut().unwrap();
    let e_skel = world.spawn(Transform::IDENTITY).id();
    let j0 = world.spawn((Transform::IDENTITY, ChildOf(e_skel))).id();
    let skin = MeshSkin3d::new(skel, vec![j0]).unwrap();
    world
        .entity_mut(e_skel)
        .insert((skin, AnimationGraphPlayer::new(sgh)));

    // 0.5s clip * 0.5 exit_time = 250ms = 10 ticks of 25ms.
    for _ in 0..9 {
        app.step_fixed_simulation(STEP).unwrap();
    }
    assert_eq!(
        app.world()
            .get::<AnimationGraphPlayer>(e_skel)
            .unwrap()
            .current_state(),
        Some("sa")
    );
    app.step_fixed_simulation(STEP).unwrap();
    assert_eq!(
        app.world()
            .get::<AnimationGraphPlayer>(e_skel)
            .unwrap()
            .current_state(),
        Some("sb")
    );
}

#[test]
fn p1_05_cross_layer_sync_group_honors_explicit_leader_and_never_double_advances_split_spans() {
    let mut app = build_app();
    // Base layer (visited FIRST!) is a Follower state machine (1.0s clip) with an exit_time = 0.25
    // that splits a 100ms tick cleanly in half at 50ms when driven by the 0.5s Leader!
    let slow_clip = add_asset(
        app.world_mut().unwrap(),
        linear_vec3_clip(
            Duration::from_secs(1),
            PropertyPlaybackMode::Loop,
            Vec3::ZERO,
            Vec3::X,
        ),
    )
    .unwrap();
    let fast_clip = add_asset(
        app.world_mut().unwrap(),
        linear_vec3_clip(
            Duration::from_millis(500),
            PropertyPlaybackMode::Loop,
            Vec3::ZERO,
            Vec3::Y,
        ),
    )
    .unwrap();

    // Two nested branches where State 0 (`Follower`, 1.0s, with an internal mid-tick transition
    // splitting `[0, 100ms]` into `[0, 50ms]` + `[50ms, 100ms]`) is visited BEFORE State 1
    // (`Leader`, 0.5s, evaluating full `[0, 100ms]`). Exercises both traversal-order Leader
    // election and overlapping split spans without double-advancement!
    let inner_follower = AnimationNode::StateMachine(StateMachineNode {
        initial: 0,
        states: vec![
            AnimationState::new("sub_a", ClipNode::new(slow_clip).into()),
            AnimationState::new("sub_b", ClipNode::new(slow_clip).into()),
        ],
        aliases: Vec::new(),
        transitions: vec![StateTransition {
            from: TransitionSource::State(0),
            to: 1,
            conditions: Vec::new(),
            exit_time: Some(0.1), // 0.1 * 0.5s = 50ms -> splits 100ms tick into [0,50ms] + [50ms,100ms]!
            crossfade: Duration::ZERO,
        }],
    });
    let outer = AnimationNode::StateMachine(StateMachineNode {
        initial: 0,
        states: vec![
            AnimationState::new("follower_branch", inner_follower),
            AnimationState::new("leader_branch", ClipNode::new(fast_clip).into()),
        ],
        aliases: Vec::new(),
        transitions: Vec::new(),
    });
    let graph = AnimationGraph::new(outer, [])
        .unwrap()
        .with_state_sync_group(
            &["follower_branch"],
            "sub_a",
            "sync_g",
            SyncGroupRole::Follower,
        )
        .unwrap()
        .with_state_sync_group(
            &["follower_branch"],
            "sub_b",
            "sync_g",
            SyncGroupRole::Follower,
        )
        .unwrap()
        .with_state_sync_group(&[], "leader_branch", "sync_g", SyncGroupRole::Leader)
        .unwrap();
    let gh = add_asset(app.world_mut().unwrap(), graph).unwrap();
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((Transform::IDENTITY, AnimationGraphPlayer::new(gh)))
        .id();

    // Start crossfade from follower_branch (1.0s Follower, visited FIRST!) to leader_branch (0.5s Leader, visited SECOND!)
    // over 200ms, then step ONE 100ms tick!
    // Expected:
    // - Explicit Leader (0.5s) MUST win even though Follower (1.0s) is visited first!
    // - follower_branch splits [0, 100ms] at 50ms (0.1 cycles of 0.5s!) into sub_a [0,50ms] + sub_b [50,100ms].
    // - leader_branch evaluates [0, 100ms].
    // - Total sync_group_cycles MUST be EXACTLY 100ms / 500ms = 0.2 (NEVER 0.4 from double advancement, and NEVER 0.1 from Follower period!).
    app.world_mut()
        .unwrap()
        .get_mut::<AnimationGraphPlayer>(entity)
        .unwrap()
        .cross_fade_state("root", "leader_branch", Duration::from_millis(200))
        .unwrap();
    app.step_fixed_simulation(Duration::from_millis(100))
        .unwrap();

    let player = app.world().get::<AnimationGraphPlayer>(entity).unwrap();
    let cycles = player.sync_group_cycles("sync_g").unwrap();
    assert!(
        (cycles - 0.2).abs() < 1e-6,
        "expected exact 0.2 cycles (0.5s explicit Leader, zero double-advance across split spans), got {cycles}"
    );
    assert_eq!(
        player.machine("follower_branch").unwrap().current_state(),
        Some("sub_b"),
        "nested Follower sub_a should have split the 100ms tick at 50ms using Leader's 0.5s period"
    );
}

#[test]
fn p1_06_uro_never_swallows_inertialize_cut_and_tracks_accumulated_delta() {
    let mut app = build_app();
    // Moving clip A (0 -> 4m over 1s => 4 m/s velocity) and stationary clip B (at x = 10m).
    let clip_a = add_asset(
        app.world_mut().unwrap(),
        linear_vec3_clip(
            Duration::from_secs(1),
            PropertyPlaybackMode::Loop,
            Vec3::ZERO,
            Vec3::new(4.0, 0.0, 0.0),
        ),
    )
    .unwrap();
    let clip_b = add_asset(
        app.world_mut().unwrap(),
        linear_vec3_clip(
            Duration::from_secs(1),
            PropertyPlaybackMode::Loop,
            Vec3::new(10.0, 0.0, 0.0),
            Vec3::new(10.0, 0.0, 0.0),
        ),
    )
    .unwrap();
    let graph = AnimationGraph::new(
        AnimationNode::StateMachine(StateMachineNode {
            initial: 0,
            states: vec![
                AnimationState::new("a", ClipNode::new(clip_a).into()),
                AnimationState::new("b", ClipNode::new(clip_b).into()),
            ],
            aliases: Vec::new(),
            transitions: Vec::new(),
        }),
        [],
    )
    .unwrap();
    let gh = add_asset(app.world_mut().unwrap(), graph).unwrap();

    let mut player = AnimationGraphPlayer::new(gh);
    player.set_update_cadence(AnimationUpdateCadence::every(4));
    player
        .set_transition_blend_mode(TransitionBlendMode::Inertialize {
            halflife_secs: 0.15,
        })
        .unwrap();
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((Transform::IDENTITY, player))
        .id();

    // Tick 1 (uro_tick 0): evaluated. Tick 2 (uro_tick 1): skipped.
    app.step_fixed_simulation(STEP).unwrap();
    app.step_fixed_simulation(STEP).unwrap();
    assert_eq!(
        app.world()
            .get::<AnimationGraphPlayer>(entity)
            .unwrap()
            .uro_skipped_pose_evals(),
        1
    );

    // Trigger inertialize_state on Tick 3 (uro_tick 2 -> would normally be SKIPPED by every(4)!).
    app.world_mut()
        .unwrap()
        .get_mut::<AnimationGraphPlayer>(entity)
        .unwrap()
        .inertialize_state("root", "b", 0.15)
        .unwrap();
    app.step_fixed_simulation(STEP).unwrap();

    let p = app.world().get::<AnimationGraphPlayer>(entity).unwrap();
    assert!(
        p.is_inertializing(),
        "URO skipped tick must NOT swallow inertialize_state cut!"
    );
    assert_eq!(
        app.world().get::<Transform>(entity).unwrap().translation.x,
        10.0
    );
    let x_after_cut = presented_x(&app, entity);
    assert!(
        x_after_cut > 0.05 && x_after_cut < 6.0,
        "inertializer must smoothly bridge gap on cut tick instead of popping to 10.0, got {x_after_cut}"
    );

    // Now test consecutive URO skipped ticks under VARIABLE dt (P2-6: InvalidFixedDt handling)
    // AND verify triggering a second cut right after skipped ticks does NOT panic on skipped_ticks > 0!
    app.step_fixed_simulation(Duration::from_millis(10))
        .unwrap(); // skipped tick (dt=10ms)
    app.step_fixed_simulation(Duration::from_millis(30))
        .unwrap(); // skipped tick (dt=30ms != 10ms -> InvalidFixedDt fallback)
    app.world_mut()
        .unwrap()
        .get_mut::<AnimationGraphPlayer>(entity)
        .unwrap()
        .inertialize_state("root", "a", 0.15)
        .unwrap();
    app.step_fixed_simulation(STEP).unwrap();
    assert!(
        app.world()
            .get::<AnimationGraphPlayer>(entity)
            .unwrap()
            .is_inertializing()
    );
}

#[test]
fn p1_07_notify_windows_cover_first_frame_multi_loop_pingpong_influence_order_and_replacement() {
    let mut app = build_app();
    let collect_at = |app: &App, tick_index: u64| -> Vec<AnimNotifyStateEvent> {
        app.world()
            .resource::<FixedEventLog<FixedMessage<AnimNotifyStateEvent>>>()
            .at(tick_index)
            .iter()
            .map(|msg| msg.0.clone())
            .collect()
    };

    // 1) First-frame full crossing [5ms, 15ms) on 25ms tick 1 + out-of-order registration chronological sort!
    let clip_once = add_asset(
        app.world_mut().unwrap(),
        linear_vec3_clip(
            Duration::from_millis(100),
            PropertyPlaybackMode::Once,
            Vec3::ZERO,
            Vec3::X,
        ),
    )
    .unwrap();
    let g_once = AnimationGraph::new(ClipNode::new(clip_once).into(), []).unwrap();
    let gh_once = add_asset(app.world_mut().unwrap(), g_once).unwrap();
    let mut p_once = AnimationGraphPlayer::new(gh_once);
    // Register later window BEFORE earlier window to verify chronological sorting (P2-5)!
    p_once
        .set_notify_windows(
            clip_once,
            vec![
                AnimNotifyStateWindow::new(
                    "second",
                    Duration::from_millis(18),
                    Duration::from_millis(22),
                ),
                AnimNotifyStateWindow::new(
                    "first",
                    Duration::from_millis(5),
                    Duration::from_millis(15),
                ),
            ],
        )
        .unwrap();
    let e_once = app
        .world_mut()
        .unwrap()
        .spawn((Transform::IDENTITY, p_once))
        .id();

    // 2) Multi-loop (>2 cycles in one tick): 10ms clip, window [2ms, 5ms), single 25ms tick -> 3 Begins & 2 Ends (active on 3rd? 25ms -> 2.5 cycles -> 3 Begins + 3 Ends)!
    let clip_loop = add_asset(
        app.world_mut().unwrap(),
        linear_vec3_clip(
            Duration::from_millis(10),
            PropertyPlaybackMode::Loop,
            Vec3::ZERO,
            Vec3::X,
        ),
    )
    .unwrap();
    let g_loop = AnimationGraph::new(ClipNode::new(clip_loop).into(), []).unwrap();
    let gh_loop = add_asset(app.world_mut().unwrap(), g_loop).unwrap();
    let mut p_loop = AnimationGraphPlayer::new(gh_loop);
    p_loop
        .set_notify_windows(
            clip_loop,
            vec![AnimNotifyStateWindow::new(
                "spin",
                Duration::from_millis(2),
                Duration::from_millis(5),
            )],
        )
        .unwrap();
    let e_loop = app
        .world_mut()
        .unwrap()
        .spawn((Transform::IDENTITY, p_loop))
        .id();

    // 3) PingPong reverse crossing: 100ms clip, window [30ms, 60ms).
    let clip_pp = add_asset(
        app.world_mut().unwrap(),
        linear_vec3_clip(
            Duration::from_millis(100),
            PropertyPlaybackMode::PingPong,
            Vec3::ZERO,
            Vec3::X,
        ),
    )
    .unwrap();
    let g_pp = AnimationGraph::new(ClipNode::new(clip_pp).into(), []).unwrap();
    let gh_pp = add_asset(app.world_mut().unwrap(), g_pp).unwrap();
    let mut p_pp = AnimationGraphPlayer::new(gh_pp);
    p_pp.set_notify_windows(
        clip_pp,
        vec![AnimNotifyStateWindow::new(
            "pong",
            Duration::from_millis(30),
            Duration::from_millis(60),
        )],
    )
    .unwrap();
    let e_pp = app
        .world_mut()
        .unwrap()
        .spawn((Transform::IDENTITY, p_pp))
        .id();

    // 4) Live replacement test (P2-4): clip with active window "A" replaced by "B" mid-window!
    let clip_rep = add_asset(
        app.world_mut().unwrap(),
        linear_vec3_clip(
            Duration::from_millis(200),
            PropertyPlaybackMode::Loop,
            Vec3::ZERO,
            Vec3::X,
        ),
    )
    .unwrap();
    let g_rep = AnimationGraph::new(ClipNode::new(clip_rep).into(), []).unwrap();
    let gh_rep = add_asset(app.world_mut().unwrap(), g_rep).unwrap();
    let mut p_rep = AnimationGraphPlayer::new(gh_rep);
    p_rep
        .set_notify_windows(
            clip_rep,
            vec![
                AnimNotifyStateWindow::new(
                    "win_a",
                    Duration::from_millis(0),
                    Duration::from_millis(100),
                ),
                AnimNotifyStateWindow::new(
                    "win_extra",
                    Duration::from_millis(0),
                    Duration::from_millis(100),
                ),
            ],
        )
        .unwrap();
    let e_rep = app
        .world_mut()
        .unwrap()
        .spawn((Transform::IDENTITY, p_rep))
        .id();

    // Tick 1 (25ms)
    app.step_fixed_simulation(STEP).unwrap();
    let t1 = collect_at(&app, 1);

    // Check 1: first-frame full crossings in strict chronological order!
    let once_ev: Vec<(&str, AnimNotifyStatePhase)> = t1
        .iter()
        .filter(|e| e.entity == e_once)
        .map(|e| (e.name.as_str(), e.phase))
        .collect();
    assert_eq!(
        once_ev,
        vec![
            ("first", AnimNotifyStatePhase::Begin),
            ("first", AnimNotifyStatePhase::End),
            ("second", AnimNotifyStatePhase::Begin),
            ("second", AnimNotifyStatePhase::End),
        ],
        "first-frame full crossings must emit in chronological order"
    );

    // Check 2: multi-loop 25ms over 10ms clip -> crosses [2,5) at cycles 0, 1, 2 (3 Begins + 3 Ends)!
    let loop_ev: Vec<AnimNotifyStatePhase> = t1
        .iter()
        .filter(|e| e.entity == e_loop)
        .map(|e| e.phase)
        .collect();
    assert_eq!(
        loop_ev,
        vec![
            AnimNotifyStatePhase::Begin,
            AnimNotifyStatePhase::End,
            AnimNotifyStatePhase::Begin,
            AnimNotifyStatePhase::End,
            AnimNotifyStatePhase::Begin,
            AnimNotifyStatePhase::End,
        ],
        "multi-loop single tick must emit all 3 cycles"
    );

    // Check 4: Replace windows on e_rep mid-window (shrink from 2 windows to 1 renamed "win_b")
    app.world_mut()
        .unwrap()
        .get_mut::<AnimationGraphPlayer>(e_rep)
        .unwrap()
        .set_notify_windows(
            clip_rep,
            vec![AnimNotifyStateWindow::new(
                "win_b",
                Duration::from_millis(0),
                Duration::from_millis(100),
            )],
        )
        .unwrap();
    app.step_fixed_simulation(STEP).unwrap();
    let t2 = collect_at(&app, 2);
    let rep_ev: Vec<(&str, AnimNotifyStatePhase)> = t2
        .iter()
        .filter(|e| e.entity == e_rep)
        .map(|e| (e.name.as_str(), e.phase))
        .collect();
    assert_eq!(
        rep_ev,
        vec![
            ("win_a", AnimNotifyStatePhase::End),
            ("win_extra", AnimNotifyStatePhase::End),
            ("win_b", AnimNotifyStatePhase::Begin),
        ],
        "replacing/shrinking windows mid-window must cleanly End old windows and Begin replacement"
    );

    // Check 3: Advance e_pp into PingPong reverse leg (currently at 50ms -> step 70ms to 120ms=phase 80ms,
    // then step 60ms to 180ms=phase 20ms crossing [30ms, 60ms) IN REVERSE!).
    app.step_fixed_simulation(Duration::from_millis(70))
        .unwrap(); // t=120ms (reverse at 80ms)
    app.step_fixed_simulation(Duration::from_millis(60))
        .unwrap(); // t=180ms (reverse 80ms -> 20ms)
    let t4 = collect_at(&app, 4);
    let pp_ev: Vec<(AnimNotifyStatePhase, Duration)> = t4
        .iter()
        .filter(|e| e.entity == e_pp)
        .map(|e| (e.phase, e.clip_time))
        .collect();
    assert_eq!(
        pp_ev,
        vec![
            (AnimNotifyStatePhase::Begin, Duration::from_millis(60)),
            (AnimNotifyStatePhase::End, Duration::from_millis(30)),
        ],
        "PingPong reverse crossing must Begin at win.end and End at win.start"
    );

    // Check 5 (P2-5): Crossing-time Influence::at evaluation on a fading-out clip whose weight
    // drops to 0.0 by span.end!
    let clip_fade_out = add_asset(
        app.world_mut().unwrap(),
        linear_vec3_clip(
            Duration::from_millis(200),
            PropertyPlaybackMode::Once,
            Vec3::ZERO,
            Vec3::X,
        ),
    )
    .unwrap();
    let clip_fade_in = add_asset(
        app.world_mut().unwrap(),
        linear_vec3_clip(
            Duration::from_millis(200),
            PropertyPlaybackMode::Once,
            Vec3::Y,
            Vec3::Y,
        ),
    )
    .unwrap();
    let fade_graph = AnimationGraph::new(
        AnimationNode::StateMachine(StateMachineNode {
            initial: 0,
            states: vec![
                AnimationState::new("out", ClipNode::new(clip_fade_out).into()),
                AnimationState::new("in", ClipNode::new(clip_fade_in).into()),
            ],
            aliases: Vec::new(),
            transitions: Vec::new(),
        }),
        [],
    )
    .unwrap();
    let fgh = add_asset(app.world_mut().unwrap(), fade_graph).unwrap();
    let mut p_fade = AnimationGraphPlayer::new(fgh);
    p_fade.set_marker_threshold(0.5).unwrap();
    p_fade
        .set_notify_windows(
            clip_fade_out,
            vec![AnimNotifyStateWindow::new(
                "early_hit",
                Duration::from_millis(10),
                Duration::from_millis(30),
            )],
        )
        .unwrap();
    let e_fade = app
        .world_mut()
        .unwrap()
        .spawn((Transform::IDENTITY, p_fade))
        .id();
    // Crossfade out -> in over 100ms in ONE 100ms tick: at t=10ms weight=0.9 >= 0.5, at t=100ms weight=0.0!
    app.world_mut()
        .unwrap()
        .get_mut::<AnimationGraphPlayer>(e_fade)
        .unwrap()
        .cross_fade_state("root", "in", Duration::from_millis(100))
        .unwrap();
    app.step_fixed_simulation(Duration::from_millis(100))
        .unwrap();
    let t5 = collect_at(&app, 5);
    let fade_ev: Vec<AnimNotifyStatePhase> = t5
        .iter()
        .filter(|e| e.entity == e_fade)
        .map(|e| e.phase)
        .collect();
    assert_eq!(
        fade_ev,
        vec![AnimNotifyStatePhase::Begin, AnimNotifyStatePhase::End],
        "crossing-time Influence::at must emit window crossed while weight >= threshold even if end weight is 0"
    );
}

#[test]
fn p1_08_09_skeletal_root_motion_honors_node_modes_parent_frame_and_planar_projection() {
    let mut app = build_app();
    let skel =
        Arc::new(SkeletonAsset::new(vec![joint("root", None, Transform::IDENTITY)]).unwrap());
    // NON-LOOPING 5-frame clip at 10fps -> duration = (5 - 1) / 10 = 0.4s.
    // Root moves linearly from (0, 0, 0) to (4, 2, 0) AND pitches around X by 0.4 rad + yaws around Y by 0.8 rad!
    let frames: Vec<Vec<prepose::Transform>> =
        (0..5).map(|_| vec![prepose::Transform::IDENTITY]).collect();
    let rm_frames: Vec<(Vec3, Quat)> = (0..5)
        .map(|f| {
            let u = f as f32 / 4.0;
            (
                Vec3::new(4.0 * u, 2.0 * u, 0.0),
                (Quat::from_rotation_y(0.8 * u) * Quat::from_rotation_x(0.4 * u)).normalize(),
            )
        })
        .collect();
    let non_loop_clip = add_asset(
        app.world_mut().unwrap(),
        SkeletalClipAsset::from_bytes(build_pclip_bytes(
            &frames,
            10,
            false, // NON-looping file header!
            None,
            Some(((Vec3::ZERO, Quat::IDENTITY), rm_frames)),
            &[],
        ))
        .unwrap(),
    )
    .unwrap();

    // 1) Non-looping PCLIP overridden to Loop mode MUST keep emitting root motion past 0.4s!
    let loop_graph = AnimationGraph::new_skeletal(
        ClipNode::skeletal(non_loop_clip)
            .with_mode(PropertyPlaybackMode::Loop)
            .into(),
        [],
    )
    .unwrap();
    let lgh = add_asset(app.world_mut().unwrap(), loop_graph).unwrap();
    let e_loop = app
        .world_mut()
        .unwrap()
        .spawn((
            Transform::IDENTITY,
            RootMotion3d::new(None),
            AnimationGraphPlayer::new(lgh),
        ))
        .id();
    // Advance 0.5s (1.25 cycles) in 0.1s steps; 5th step (0.4 -> 0.5s) MUST still emit nonzero root motion!
    for _ in 0..5 {
        app.step_fixed_simulation(Duration::from_millis(100))
            .unwrap();
    }
    let rm_cycle2 = app.world().get::<RootMotion3d>(e_loop).unwrap().delta();
    assert!(
        rm_cycle2.translation.x > 0.5,
        "non-looping PCLIP forced to Loop must continue generating root motion past cycle 1, got {:?}",
        rm_cycle2.translation
    );

    // 2) Non-looping PCLIP overridden to PingPong mode MUST reverse root motion on return leg!
    let pp_graph = AnimationGraph::new_skeletal(
        ClipNode::skeletal(non_loop_clip)
            .with_mode(PropertyPlaybackMode::PingPong)
            .into(),
        [],
    )
    .unwrap();
    let pgh = add_asset(app.world_mut().unwrap(), pp_graph).unwrap();
    let e_pp = app
        .world_mut()
        .unwrap()
        .spawn((
            Transform::IDENTITY,
            RootMotion3d::new(None),
            AnimationGraphPlayer::new(pgh),
        ))
        .id();
    // Advance 0.4s (end of forward leg), then 0.2s into reverse leg -> negative X displacement!
    app.step_fixed_simulation(Duration::from_millis(400))
        .unwrap();
    let fwd = app.world().get::<RootMotion3d>(e_pp).unwrap().delta();
    assert!(fwd.translation.x > 3.5);
    app.step_fixed_simulation(Duration::from_millis(200))
        .unwrap();
    let rev = app.world().get::<RootMotion3d>(e_pp).unwrap().delta();
    assert!(
        rev.translation.x < -0.5,
        "PingPong return leg must emit reverse root displacement, got {:?}",
        rev.translation
    );

    // 3) Descendant root under rotated (+90 deg Y) + scaled (2x) parent AND PlanarXZAndYaw!
    let root_uuid = EntityUuid::try_random().unwrap();
    let planar_graph =
        AnimationGraph::new_skeletal(ClipNode::skeletal(non_loop_clip).into(), []).unwrap();
    let plgh = add_asset(app.world_mut().unwrap(), planar_graph).unwrap();
    let world = app.world_mut().unwrap();
    let owner = world.spawn(Transform::IDENTITY).id();
    let rig_parent = world
        .spawn((
            Transform::from_rotation(Quat::from_rotation_y(FRAC_PI_2)).with_scale(Vec3::splat(2.0)),
            ChildOf(owner),
        ))
        .id();
    let rig_root = world.spawn((Transform::IDENTITY, ChildOf(rig_parent))).id();
    let skin = MeshSkin3d::new(skel, vec![rig_root]).unwrap();
    world.entity_mut(owner).insert((
        skin,
        AnimationTargetEntities::new([(root_uuid, rig_root)].into()),
        RootMotion3d::new(Some(root_uuid)).with_mode(RootMotionMode::PlanarXZAndYaw),
        AnimationGraphPlayer::new(plgh),
    ));

    app.step_fixed_simulation(Duration::from_millis(200))
        .unwrap();
    let rm = app.world().get::<RootMotion3d>(owner).unwrap().delta();
    // Authored +X (2.0m at t=0.2s) rotated +90 deg Y -> -Z, scaled 2x -> z ≈ -4.0, y == 0!
    assert!(
        rm.translation.y.abs() < 1e-4,
        "PlanarXZAndYaw must project out Y translation: {:?}",
        rm.translation
    );
    assert!(
        (rm.translation.z + 4.0).abs() < 0.1 && rm.translation.x.abs() < 0.1,
        "ParentFrame (+90° Y, 2x scale) must rotate/scale skeletal root motion to -4 Z: {:?}",
        rm.translation
    );
    // Planar rotation must be pure Y yaw (no X/Z tilt in delta), while vertical residual bob
    // is preserved in rig_root local transform!
    assert!(
        rm.rotation.x.abs() < 1e-4 && rm.rotation.z.abs() < 1e-4 && rm.rotation.y.abs() > 0.1,
        "PlanarXZAndYaw delta rotation must be pure yaw: {:?}",
        rm.rotation
    );
    let root_visual_y = app
        .world()
        .get::<Transform>(rig_root)
        .unwrap()
        .translation
        .y;
    assert!(
        root_visual_y.abs() > 0.2,
        "PlanarXZAndYaw must preserve vertical bob residual on visual root joint, got y={root_visual_y}"
    );
}

#[test]
fn p1_10_skeletal_layers_apply_bone_mask_rest_blend_additive_reference_and_clear_on_exit() {
    let mut app = build_app();
    let skel = Arc::new(
        SkeletonAsset::new(vec![
            joint(
                "hips",
                None,
                Transform::from_translation(Vec3::new(0.0, 1.0, 0.0)),
            ),
            joint("arm", Some(0), Transform::from_translation(Vec3::Y)),
        ])
        .unwrap(),
    );
    let hips_uuid = EntityUuid::try_random().unwrap();
    let arm_uuid = EntityUuid::try_random().unwrap();

    // Base skeletal clip: hips at x=1, arm rot Z=0.2, scalar=0.2, root motion +1.0 X
    let base_frames: Vec<Vec<prepose::Transform>> = (0..5)
        .map(|_| {
            vec![
                prepose::Transform::new(Vec3::new(1.0, 1.0, 0.0), Quat::IDENTITY, Vec3::ONE),
                prepose::Transform::new(Vec3::Y, Quat::from_rotation_z(0.2), Vec3::ONE),
            ]
        })
        .collect();
    let base_rm: Vec<(Vec3, Quat)> = (0..5)
        .map(|f| (Vec3::new(f as f32 * 0.25, 0.0, 0.0), Quat::IDENTITY))
        .collect();
    let base_clip = add_asset(
        app.world_mut().unwrap(),
        SkeletalClipAsset::from_bytes(build_pclip_bytes(
            &base_frames,
            10,
            false,
            None,
            Some(((Vec3::ZERO, Quat::IDENTITY), base_rm)),
            &[vec![0.2; 5]],
        ))
        .unwrap(),
    )
    .unwrap();

    // Upper override clip: hips at x=99, arm rot Z=1.2, scalar=0.9, root motion +50.0 X
    let upper_frames: Vec<Vec<prepose::Transform>> = (0..5)
        .map(|_| {
            vec![
                prepose::Transform::new(Vec3::new(99.0, 1.0, 0.0), Quat::IDENTITY, Vec3::ONE),
                prepose::Transform::new(Vec3::Y, Quat::from_rotation_z(1.2), Vec3::ONE),
            ]
        })
        .collect();
    let upper_rm: Vec<(Vec3, Quat)> = (0..5)
        .map(|f| (Vec3::new(f as f32 * 12.5, 0.0, 0.0), Quat::IDENTITY))
        .collect();
    let upper_clip = add_asset(
        app.world_mut().unwrap(),
        SkeletalClipAsset::from_bytes(build_pclip_bytes(
            &upper_frames,
            10,
            false,
            None,
            Some(((Vec3::ZERO, Quat::IDENTITY), upper_rm)),
            &[vec![0.9; 5]],
        ))
        .unwrap(),
    )
    .unwrap();

    // 1) BoneMask ONLY allows `arm_uuid` (excludes `hips_uuid` and root motion!).
    let mask = BoneMask::new([arm_uuid]);
    let masked_graph = AnimationGraph::new_skeletal(
        AnimationNode::AddLayer(AddLayerNode {
            base: Box::new(ClipNode::skeletal(base_clip).into()),
            layer: Box::new(ClipNode::skeletal(upper_clip).into()),
            mask: Some(mask),
            mode: LayerMode::Override,
            weight: LayerWeight::Constant(1.0),
        }),
        [],
    )
    .unwrap();
    let mgh = add_asset(app.world_mut().unwrap(), masked_graph).unwrap();
    let world = app.world_mut().unwrap();
    let host = world.spawn(Transform::IDENTITY).id();
    let j_hips = world
        .spawn((Transform::from_translation(Vec3::Y), ChildOf(host)))
        .id();
    let j_arm = world
        .spawn((Transform::from_translation(Vec3::Y), ChildOf(j_hips)))
        .id();
    let skin = MeshSkin3d::new(skel.clone(), vec![j_hips, j_arm]).unwrap();
    world.entity_mut(host).insert((
        skin,
        AnimationTargetEntities::new([(hips_uuid, j_hips), (arm_uuid, j_arm)].into()),
        RootMotion3d::new(Some(hips_uuid)),
        AnimationGraphPlayer::new(mgh),
    ));
    app.step_fixed_simulation(Duration::from_millis(100))
        .unwrap();
    // Hips MUST remain at base x=1.0 (NOT overwritten to 99.0), arm MUST be 1.2 rad,
    // scalar (owner mask=0) MUST stay 0.2, and masked upper root motion MUST NOT override base +0.25!
    assert!((app.world().get::<Transform>(j_hips).unwrap().translation.x - 1.0).abs() < 1e-3);
    assert!(
        app.world()
            .get::<Transform>(j_arm)
            .unwrap()
            .orientation()
            .angle_between(Quat::from_rotation_z(1.2))
            < 1e-3
    );
    assert!(
        (app.world()
            .get::<AnimationGraphPlayer>(host)
            .unwrap()
            .skeletal_scalars()[0]
            - 0.2)
            .abs()
            < 1e-4
    );
    let rm = app.world().get::<RootMotion3d>(host).unwrap().delta();
    assert!(
        (rm.translation.x - 0.25).abs() < 1e-2,
        "masked upper layer root motion leaked past BoneMask: {:?}",
        rm.translation
    );

    // 2) Missing base skeletal pose blends from real MeshSkin3d rest pose at weight=0.1 (never snapping to 1.0!).
    let prop_clip = add_asset(
        app.world_mut().unwrap(),
        linear_vec3_clip(
            Duration::from_secs(1),
            PropertyPlaybackMode::Once,
            Vec3::ZERO,
            Vec3::ZERO,
        ),
    )
    .unwrap();
    let no_base_graph = AnimationGraph::new_skeletal(
        AnimationNode::AddLayer(AddLayerNode {
            base: Box::new(ClipNode::property(prop_clip).into()),
            layer: Box::new(ClipNode::skeletal(upper_clip).into()),
            mask: None,
            mode: LayerMode::Override,
            weight: LayerWeight::Constant(0.1),
        }),
        [],
    )
    .unwrap();
    let nbgh = add_asset(app.world_mut().unwrap(), no_base_graph).unwrap();
    let world = app.world_mut().unwrap();
    let host2 = world.spawn(Transform::IDENTITY).id();
    let h2_hips = world
        .spawn((Transform::from_translation(Vec3::Y), ChildOf(host2)))
        .id();
    let h2_arm = world
        .spawn((Transform::from_translation(Vec3::Y), ChildOf(h2_hips)))
        .id();
    let skin2 = MeshSkin3d::new(skel.clone(), vec![h2_hips, h2_arm]).unwrap();
    world
        .entity_mut(host2)
        .insert((skin2, AnimationGraphPlayer::new(nbgh)));
    app.step_fixed_simulation(STEP).unwrap();
    let hips_x = app.world().get::<Transform>(h2_hips).unwrap().translation.x;
    assert!(
        (hips_x - 9.9).abs() < 0.1,
        "weight 0.1 layer over non-skeletal base should blend 10% from rest (0 -> 9.9), got {hips_x}"
    );
    // Also verify rest Y=1.0 came from MeshSkin3d::compiled_layout (NOT identity 0.0)!
    assert!(
        (app.world().get::<Transform>(h2_hips).unwrap().translation.y - 1.0).abs() < 1e-3,
        "rest pose Y must come from MeshSkin3d compiled layout"
    );

    // 3) Skeletal LayerMode::Additive (P2-8): time-zero reference (t=0 changes nothing!), scale ratio
    // (2 -> 3 yields 1.5x!), local right-multiply, AND leaving skeletal state clears scalars (P2-9)!
    let add_frames = vec![
        vec![
            prepose::Transform::new(
                Vec3::new(5.0, 0.0, 0.0),
                Quat::from_rotation_x(0.4),
                Vec3::splat(2.0),
            ),
            prepose::Transform::IDENTITY,
        ],
        vec![
            prepose::Transform::new(
                Vec3::new(7.0, 0.0, 0.0),
                Quat::from_rotation_x(0.4) * Quat::from_rotation_y(0.5),
                Vec3::splat(3.0),
            ),
            prepose::Transform::IDENTITY,
        ],
    ];
    let add_clip = add_asset(
        app.world_mut().unwrap(),
        SkeletalClipAsset::from_bytes(build_pclip_bytes_with_scales(
            &add_frames,
            10,
            false,
            ScaleChannelMode::Animated,
        ))
        .unwrap(),
    )
    .unwrap();
    let base_scaled = add_asset(
        app.world_mut().unwrap(),
        SkeletalClipAsset::from_bytes(build_pclip_bytes_with_scales(
            &[
                vec![
                    prepose::Transform::new(
                        Vec3::new(1.0, 0.0, 0.0),
                        Quat::from_rotation_z(0.6),
                        Vec3::splat(2.0),
                    ),
                    prepose::Transform::IDENTITY,
                ],
                vec![
                    prepose::Transform::new(
                        Vec3::new(1.0, 0.0, 0.0),
                        Quat::from_rotation_z(0.6),
                        Vec3::splat(2.0),
                    ),
                    prepose::Transform::IDENTITY,
                ],
            ],
            10,
            false,
            ScaleChannelMode::Animated,
        ))
        .unwrap(),
    )
    .unwrap();
    let add_graph = AnimationGraph::new_skeletal(
        AnimationNode::StateMachine(StateMachineNode {
            initial: 0,
            states: vec![
                AnimationState::new(
                    "skeletal",
                    AnimationNode::AddLayer(AddLayerNode {
                        base: Box::new(ClipNode::skeletal(base_scaled).into()),
                        layer: Box::new(ClipNode::skeletal(add_clip).into()),
                        mask: None,
                        mode: LayerMode::Additive,
                        weight: LayerWeight::Constant(1.0),
                    }),
                ),
                AnimationState::new("prop_only", ClipNode::property(prop_clip).into()),
            ],
            aliases: Vec::new(),
            transitions: Vec::new(),
        }),
        [],
    )
    .unwrap();
    let agh = add_asset(app.world_mut().unwrap(), add_graph).unwrap();
    let world = app.world_mut().unwrap();
    let host3 = world.spawn(Transform::IDENTITY).id();
    let h3_hips = world.spawn((Transform::IDENTITY, ChildOf(host3))).id();
    let h3_arm = world
        .spawn((Transform::from_translation(Vec3::Y), ChildOf(h3_hips)))
        .id();
    let skin3 = MeshSkin3d::new(skel, vec![h3_hips, h3_arm]).unwrap();
    world
        .entity_mut(host3)
        .insert((skin3, AnimationGraphPlayer::new(agh)));

    // Step 100ms -> frame 1 of add_clip:
    // trans: base(1) + (7 - 5) = 3.0
    // scale: base(2) * (3 / 2) = 3.0 (ratio 1.5x!)
    // rot: local right-multiply base(Rz(0.6)) * (Rx(0.4)^-1 * Rx(0.4) * Ry(0.5)) = Rz(0.6) * Ry(0.5)!
    app.step_fixed_simulation(Duration::from_millis(100))
        .unwrap();
    let h3_tf = *app.world().get::<Transform>(h3_hips).unwrap();
    assert!(
        (h3_tf.translation.x - 3.0).abs() < 1e-3,
        "additive trans: {:?}",
        h3_tf.translation
    );
    assert!(
        (h3_tf.scale.x - 3.0).abs() < 1e-3,
        "additive scale ratio 2*(3/2)=3: {:?}",
        h3_tf.scale
    );
    let expected_rot = (Quat::from_rotation_z(0.6) * Quat::from_rotation_y(0.5)).normalize();
    assert!(
        h3_tf.orientation().angle_between(expected_rot) < 1e-3,
        "additive rotation must right-multiply in local space: actual={:?} expected={:?}",
        h3_tf.orientation(),
        expected_rot
    );

    // Verify P2-9: leaving skeletal state clears skeletal_scalars & skeletal inertializer!
    app.world_mut()
        .unwrap()
        .get_mut::<AnimationGraphPlayer>(host3)
        .unwrap()
        .travel_state("root", "prop_only")
        .unwrap();
    app.step_fixed_simulation(STEP).unwrap();
    assert!(
        app.world()
            .get::<AnimationGraphPlayer>(host3)
            .unwrap()
            .skeletal_scalars()
            .is_empty()
    );
}

#[test]
fn p1_11_motion_warp_traversal_never_double_accumulates_and_handles_rotated_parent() {
    let mut app = build_app();
    let world = app.world_mut().unwrap();
    // Parent rotated +90° around Y and scaled 2x at world (10, 0, 0).
    let parent = world
        .spawn(
            Transform::from_translation(Vec3::new(10.0, 0.0, 0.0))
                .with_rotation(Quat::from_rotation_y(FRAC_PI_2))
                .with_scale(Vec3::splat(2.0)),
        )
        .id();
    // Unwarped local translation = (1, 0, 0) -> world = (10, 0, -2).
    // Authored end world = (10, 0, -2); target world = (10, 0, -6).
    let mut warp = MotionWarp3d::traversal(
        0.0,
        0.2,
        Transform::from_translation(Vec3::new(10.0, 0.0, -2.0)),
        Vec3::new(10.0, 0.0, -6.0),
        0.0,
    );
    warp.current_time = 0.2;
    let child = world
        .spawn((
            Transform::from_translation(Vec3::new(1.0, 0.0, 0.0)),
            ChildOf(parent),
            warp,
        ))
        .id();

    // Run 6 frames WITHOUT overwriting child's Transform (simulating paused animation / URO skip):
    // MUST stay pinned at world (10, 0, -6) (local (3, 0, 0)) — NEVER double-accumulating!
    for _ in 0..6 {
        app.update_with_delta(STEP).unwrap();
        let ws = app
            .world()
            .get::<GlobalTransform>(child)
            .unwrap()
            .translation();
        assert!(
            ws.distance(Vec3::new(10.0, 0.0, -6.0)) < 1e-3,
            "traversal MotionWarp drifted or mis-transformed under rotated parent: {ws:?}"
        );
    }
    // Disable warp -> restores original unwarped local translation (1, 0, 0)!
    app.world_mut()
        .unwrap()
        .get_mut::<MotionWarp3d>(child)
        .unwrap()
        .enabled = false;
    app.update_with_delta(STEP).unwrap();
    assert!(
        app.world()
            .get::<Transform>(child)
            .unwrap()
            .translation
            .distance(Vec3::new(1.0, 0.0, 0.0))
            < 1e-4
    );
}

#[test]
fn p1_12_anisotropic_two_bone_enforces_stretch_bounds_and_mirrored_local_hint() {
    let mut app = build_app();
    let world = app.world_mut().unwrap();

    // 1) Anisotropic root scale (1, 4, 1) with max_stretch = 0.25 MUST clamp tip distance!
    let root = world
        .spawn(Transform::from_scale(Vec3::new(1.0, 4.0, 1.0)))
        .id();
    let mid = world
        .spawn((Transform::from_translation(Vec3::X), ChildOf(root)))
        .id();
    let tip = world
        .spawn((Transform::from_translation(Vec3::X), ChildOf(mid)))
        .id();
    let mut ik = TwoBoneIk3d::new(root, mid, tip, Vec3::new(0.0, 6.0, 0.0));
    ik.max_stretch = 0.25;
    ik.min_stretch = 0.05;
    world.spawn(ik);

    // 2) Mirrored root (-1, 1, 1) with LocalHint(Vec3::X) vs LocalHint(Vec3::NEG_X) (P2-15):
    let m_root = world
        .spawn(Transform::from_scale(Vec3::new(-1.0, 1.0, 1.0)))
        .id();
    let m_mid = world
        .spawn((Transform::from_translation(Vec3::Y), ChildOf(m_root)))
        .id();
    let m_tip = world
        .spawn((Transform::from_translation(Vec3::Y), ChildOf(m_mid)))
        .id();
    let mut m_ik = TwoBoneIk3d::new(m_root, m_mid, m_tip, Vec3::new(0.0, 1.0, 0.0));
    m_ik.pole = Some(IkPole3d::LocalHint(Vec3::X)); // local +X maps to world -X under (-1, 1, 1)!
    world.spawn(m_ik);

    app.update_with_delta(STEP).unwrap();
    let tip_dist = app
        .world()
        .get::<GlobalTransform>(tip)
        .unwrap()
        .translation()
        .length();
    // Outer reach along Y ellipse is <= ~4.5m -> 25% max_stretch MUST keep tip_dist < 1.5m (far below 6.0m)!
    assert!(
        tip_dist < 1.5,
        "anisotropic TwoBoneIk3d ignored max_stretch=0.25, tip_dist={tip_dist}"
    );
    let m_elbow_x = app
        .world()
        .get::<GlobalTransform>(m_mid)
        .unwrap()
        .translation()
        .x;
    assert!(
        m_elbow_x < -0.3,
        "LocalHint(+X) under mirrored (-1,1,1) root should bend toward world -X, got elbow_x={m_elbow_x}"
    );
}

#[test]
fn p1_13_non_hips_humanoid_root_motion_preserves_scaled_delta_and_animated_unmapped_parent() {
    let mut app = build_app();
    let src_skel = Arc::new(
        SkeletonAsset::new(vec![
            joint("unmapped_parent", None, Transform::IDENTITY),
            joint("spine", Some(0), Transform::from_translation(Vec3::Y)),
            joint("arm", Some(1), Transform::from_translation(Vec3::X)),
        ])
        .unwrap(),
    );
    let tgt_skel = Arc::new(
        SkeletonAsset::new(vec![
            joint("tgt_parent", None, Transform::IDENTITY),
            joint(
                "tgt_spine",
                Some(0),
                Transform::from_translation(Vec3::new(0.0, 2.0, 0.0)),
            ),
            joint("tgt_arm", Some(1), Transform::from_translation(Vec3::X)),
        ])
        .unwrap(),
    );
    // Map Spine (NON-Hips humanoid bone!) as RetargetRootMotion::Joint AND arm as mapped child.
    let map = AnimationRetargetMap {
        rules: vec![
            BoneRetargetRule::humanoid(HumanoidBone::Spine, "spine", "tgt_spine"),
            BoneRetargetRule::humanoid(HumanoidBone::LeftUpperArm, "arm", "tgt_arm"),
        ],
        root_motion: RetargetRootMotion::Joint {
            target: "tgt_spine".into(),
            source_hip_height: Some(1.0),
            target_hip_height: Some(2.0), // 2x height scale!
        },
        ..Default::default()
    };
    let bound = map.bind(&src_skel, &tgt_skel).unwrap();

    // Rotate UNMAPPED source parent by +90° Y (P2-21) AND translate spine by +1.0 X (P1-13)!
    let src_pose = vec![
        Transform::from_rotation(Quat::from_rotation_y(FRAC_PI_2)),
        Transform::from_translation(Vec3::new(1.0, 1.0, 0.0)),
        Transform::from_translation(Vec3::X),
    ];
    let mut batch_tgt = vec![
        Transform::IDENTITY,
        Transform::from_translation(Vec3::new(0.0, 2.0, 0.0)),
        Transform::from_translation(Vec3::X),
    ];
    bound.retarget_pose(&src_pose, &mut batch_tgt).unwrap();
    // P1-13: spine local +1.0 X under +90° Y unmapped source parent becomes model -1.0 Z,
    // scaled 2x -> target spine translation MUST be (0, 2.0, -2.0)!
    assert!(
        batch_tgt[1].translation.distance(Vec3::new(0.0, 2.0, -2.0)) < 1e-3,
        "non-Hips humanoid root motion dropped ScaledDelta in retarget_pose: {:?}",
        batch_tgt[1].translation
    );
    // P2-21: rotating unmapped source parent by +90° Y must rotate target spine in model space!
    assert!(
        batch_tgt[1]
            .orientation()
            .angle_between(Quat::from_rotation_y(FRAC_PI_2))
            < 1e-3,
        "unmapped source parent rotation must propagate to target spine: {:?}",
        batch_tgt[1].orientation()
    );

    // Now verify ECS AnimationRetarget3d produces the EXACT SAME result as batch retarget_pose!
    let pclip = SkeletalClipAsset::from_bytes(build_pclip_bytes(
        &[src_pose
            .iter()
            .map(|&t| prepose::Transform::new(t.translation, t.orientation(), t.scale))
            .collect()],
        30,
        false,
        None,
        None,
        &[],
    ))
    .unwrap();
    let sclip =
        SkeletalAnimationClip::from_pclip(pclip, src_skel.clone(), PropertyPlaybackMode::Once)
            .unwrap();
    let clip_h = add_asset(app.world_mut().unwrap(), sclip).unwrap();
    let world = app.world_mut().unwrap();
    let host = world.spawn(Transform::IDENTITY).id();
    let t0 = world.spawn((Transform::IDENTITY, ChildOf(host))).id();
    let t1 = world
        .spawn((
            Transform::from_translation(Vec3::new(0.0, 2.0, 0.0)),
            ChildOf(t0),
        ))
        .id();
    let t2 = world
        .spawn((Transform::from_translation(Vec3::X), ChildOf(t1)))
        .id();
    let skin = MeshSkin3d::new(tgt_skel, vec![t0, t1, t2]).unwrap();
    world.entity_mut(host).insert((
        skin,
        map,
        AnimationRetarget3d::play_clip(clip_h),
        AnimationRetargetClock(SimClock::Fixed),
    ));
    app.step_fixed_simulation(STEP).unwrap();

    let ecs_spine = *app.world().get::<Transform>(t1).unwrap();
    assert!(
        ecs_spine.translation.distance(batch_tgt[1].translation) < 1e-3,
        "ECS vs batch non-Hips ScaledDelta mismatch: ecs={:?} batch={:?}",
        ecs_spine.translation,
        batch_tgt[1].translation
    );
    assert!(
        ecs_spine
            .orientation()
            .angle_between(batch_tgt[1].orientation())
            < 1e-3,
        "ECS vs batch unmapped parent rotation mismatch: ecs={:?} batch={:?}",
        ecs_spine.orientation(),
        batch_tgt[1].orientation()
    );
}

#[test]
fn p1_14_lod_fast_lane_constant_scale_multi_root_ignore_parent_scale_and_custom_limits() {
    // 1) Multi-root skeleton: Tree 0 (joints 0 -> 1) has non-uniform scale on joint 0,
    //    Tree 1 (joint 2 -> 3) is completely INACTIVE with non-zero root offset (5, 0, 0)!
    let rest_transforms = vec![
        prepose::Transform::new(Vec3::ZERO, Quat::IDENTITY, Vec3::new(2.0, 1.0, 1.0)),
        prepose::Transform::new(Vec3::X, Quat::IDENTITY, Vec3::ONE),
        prepose::Transform::new(Vec3::new(5.0, 0.0, 0.0), Quat::IDENTITY, Vec3::ONE),
        prepose::Transform::new(Vec3::Y, Quat::IDENTITY, Vec3::ONE),
    ];
    let parents: Vec<u16> = vec![prepose::NO_PARENT, 0, prepose::NO_PARENT, 2];
    let palette_bones: Vec<u16> = vec![0, 1, 2, 3];
    let inv_bind = vec![Affine3A::IDENTITY; 4];

    // Constant non-unit scale PCLIP (anim_scale_count == 0, constant scale (3, 1, 1) on joint 0!)
    let frame = vec![
        prepose::Transform::new(Vec3::ZERO, Quat::IDENTITY, Vec3::new(3.0, 1.0, 1.0)),
        prepose::Transform::new(Vec3::X, Quat::IDENTITY, Vec3::ONE),
        prepose::Transform::new(Vec3::new(5.0, 0.0, 0.0), Quat::IDENTITY, Vec3::ONE),
        prepose::Transform::new(Vec3::Y, Quat::IDENTITY, Vec3::ONE),
    ];
    let bytes = build_pclip_bytes_with_scales(&[frame], 30, false, ScaleChannelMode::Constant);
    let clip = SkeletalClipAsset::from_bytes(bytes).unwrap();
    assert!(!clip.header().has_animated_scale());

    // Activate ONLY joint 0 (joints 1, 2, 3 are inactive)!
    let mut lane = SkeletalLodFastLane::compile(
        &parents,
        &rest_transforms,
        &[0],
        &palette_bones,
        &inv_bind,
        0x1234_5678_9ABC_DEF0,
    )
    .unwrap();
    let mut out_full = vec![Mat4::IDENTITY; 4];
    lane.evaluate_skinning_matrices(
        &clip,
        0.0,
        prepose::ClipBindingRef::Identity { joint_count: 4 },
        Affine3A::IDENTITY,
        Affine3A::IDENTITY,
        prepose::ScaleInheritance::FullAffine,
        &mut out_full,
    )
    .expect("constant non-unit scale clip must NOT fail with MissingScaleStorage");

    // Joint 2 (inactive second root) MUST preserve its rest offset (5, 0, 0), NOT collapse to (0,0,0)!
    assert!(
        out_full[2]
            .w_axis
            .truncate()
            .distance(Vec3::new(5.0, 0.0, 0.0))
            < 1e-4,
        "inactive root branch collapsed to origin: {:?}",
        out_full[2].w_axis
    );
    assert!(
        out_full[3]
            .w_axis
            .truncate()
            .distance(Vec3::new(5.0, 1.0, 0.0))
            < 1e-4,
        "inactive child of inactive root lost rest offset: {:?}",
        out_full[3].w_axis
    );
    // Joint 1 under FullAffine inherits parent 3x X scale -> x_axis length 3.0!
    assert!((out_full[1].x_axis.length() - 3.0).abs() < 1e-4);

    // Under IgnoreParentScale (P2-12), inactive joint 1 MUST NOT inherit parent's 3x scale!
    let mut out_ignore = vec![Mat4::IDENTITY; 4];
    lane.evaluate_skinning_matrices(
        &clip,
        0.0,
        prepose::ClipBindingRef::Identity { joint_count: 4 },
        Affine3A::IDENTITY,
        Affine3A::IDENTITY,
        prepose::ScaleInheritance::IgnoreParentScale,
        &mut out_ignore,
    )
    .unwrap();
    assert!(
        (out_ignore[1].x_axis.length() - 1.0).abs() < 1e-4,
        "IgnoreParentScale must not propagate parent 3x scale to inactive child: {:?}",
        out_ignore[1].x_axis
    );

    // 2) Custom ValidationLimits exceeding default limits (P2-10): view() must NEVER panic!
    let tight_limits = prepose::ValidationLimits {
        max_bytes: 16 * 1024 * 1024,
        max_joints: 1024,
        max_frames: 4,
        max_segments: 4,
        max_scalars: 16,
        verify_checksum: true,
    };
    let custom_clip =
        SkeletalClipAsset::from_bytes_with_limits(clip.as_bytes().to_vec(), tight_limits).unwrap();
    let _view = custom_clip.view();
}

#[test]
fn p2_pose_rebind_large_world_aim_spring_disable_reset_and_hit_reaction_reparent() {
    let mut app = build_app();
    let world = app.world_mut().unwrap();

    // 1) NodeConstraint3d rebind recaptures rest pose (P2-13)
    let src_a = world
        .spawn(Transform::from_rotation(Quat::from_rotation_x(0.5)))
        .id();
    let src_b = world
        .spawn(Transform::from_rotation(Quat::from_rotation_y(0.9)))
        .id();
    let dst = world.spawn(Transform::IDENTITY).id();
    let constraint_e = world
        .spawn(NodeConstraint3d::rotation(src_a, dst, 1.0))
        .id();

    // 2) NodeConstraint3d Aim at ~1e8 world coordinates preserves target direction (P2-14)
    let huge = world
        .spawn(Transform::from_translation(Vec3::new(1.0e8, 0.0, 0.0)))
        .id();
    let aim_src = world
        .spawn((
            Transform::from_translation(Vec3::new(0.0, 1.0, 0.0)),
            ChildOf(huge),
        ))
        .id();
    let aim_dst = world.spawn((Transform::IDENTITY, ChildOf(huge))).id();
    world.spawn(NodeConstraint3d::aim(aim_src, aim_dst, Vec3::X, 1.0));

    // 3) SpringBone3d disabled clears stale velocity history (P2-18)
    let sp_root = world
        .spawn(Transform::from_translation(Vec3::new(0.0, 5.0, 0.0)))
        .id();
    let sp_tip = world
        .spawn((Transform::from_translation(Vec3::X), ChildOf(sp_root)))
        .id();
    let mut sp = SpringBone3d::new([sp_root, sp_tip]);
    sp.gravity = Vec3::new(0.0, -30.0, 0.0);
    sp.stiffness = 0.05;
    let sp_e = world.spawn(sp).id();

    // 4) HitReaction3d reparent invalidates cached skeleton topology (P2-20)
    let hr_a = world.spawn(Transform::IDENTITY).id();
    let hr_b = world
        .spawn((Transform::from_translation(Vec3::Y), ChildOf(hr_a)))
        .id();
    let hr_e = world.spawn(HitReaction3d::new([hr_a, hr_b])).id();

    // Tick 1: settle initial states.
    app.update_with_delta(STEP).unwrap();
    // Aim at 1e8 world coordinates MUST point +X accurately toward +Y!
    let aim_dir = app.world().get::<Transform>(aim_dst).unwrap().orientation() * Vec3::X;
    assert!(
        aim_dir.y > 0.99,
        "NodeConstraint Aim lost precision at 1e8 world coordinates: {aim_dir:?}"
    );

    // Rebind NodeConstraint3d from src_a to src_b (which has rest Ry(0.9)):
    // Since src_b hasn't moved since rebind, dst MUST stay at IDENTITY (NOT jump by Ry(0.9)-Rx(0.5))!
    app.world_mut()
        .unwrap()
        .get_mut::<NodeConstraint3d>(constraint_e)
        .unwrap()
        .source = PoseEntity3d::from(src_b);
    app.update_with_delta(STEP).unwrap();
    assert!(
        app.world()
            .get::<Transform>(dst)
            .unwrap()
            .orientation()
            .angle_between(Quat::IDENTITY)
            < 1e-3,
        "NodeConstraint rebind carried stale rest pose: {:?}",
        app.world().get::<Transform>(dst).unwrap().orientation()
    );

    // Let spring build downward velocity for 6 frames, then disable for 1 frame and re-enable
    // with ZERO gravity: history must be cleared so it stays at rest (zero leftover swing)!
    for _ in 0..6 {
        app.update_with_delta(STEP).unwrap();
    }
    assert!(
        app.world()
            .get::<Transform>(sp_root)
            .unwrap()
            .orientation()
            .angle_between(Quat::IDENTITY)
            > 0.1
    );
    app.world_mut()
        .unwrap()
        .get_mut::<SpringBone3d>(sp_e)
        .unwrap()
        .enabled = false;
    app.update_with_delta(STEP).unwrap();
    {
        let mut s = app
            .world_mut()
            .unwrap()
            .get_mut::<SpringBone3d>(sp_e)
            .unwrap();
        s.gravity = Vec3::ZERO;
        s.enabled = true;
    }
    app.update_with_delta(STEP).unwrap();
    assert!(
        app.world()
            .get::<Transform>(sp_root)
            .unwrap()
            .orientation()
            .angle_between(Quat::IDENTITY)
            < 1e-4,
        "re-enabled SpringBone inherited stale velocity history: {:?}",
        app.world().get::<Transform>(sp_root).unwrap().orientation()
    );

    // Reparent hr_b to a separate root (detaching from hr_a) and apply impulse on hr_b:
    // Both independent roots must solve & propagate cleanly without panicking or stale parent use!
    let other_parent = app
        .world_mut()
        .unwrap()
        .spawn(Transform::from_rotation(Quat::from_rotation_y(FRAC_PI_2)))
        .id();
    app.world_mut()
        .unwrap()
        .entity_mut(hr_b)
        .insert(ChildOf(other_parent));
    app.world_mut()
        .unwrap()
        .get_mut::<HitReaction3d>(hr_e)
        .unwrap()
        .apply_impulse(hr_b, Vec3::new(0.0, 0.0, 10.0));
    app.update_with_delta(STEP).unwrap();
    assert!(
        app.world()
            .get::<Transform>(hr_b)
            .unwrap()
            .orientation()
            .angle_between(Quat::IDENTITY)
            > 1e-3,
        "reparented HitReaction independent root should respond cleanly to impulse"
    );
}

#[test]
fn p1_02_unified_full_scene_dfs_model_skin_and_multi_skin_sharing_one_pclip() {
    use nara_animation::CompiledSkinLayout;
    use nara_asset::{
        AssetProductRef,
        model::{ModelAsset, ModelNode, ModelPrimitive, ModelSkin},
    };
    use nara_core::AssetId;

    let src_id: AssetId = "0193a100-2222-7000-8000-000000000001".parse().unwrap();
    let mesh0 = AssetProductRef::named(src_id, "mesh:0").unwrap();
    let skel0_ref = AssetProductRef::named(src_id, "skel:0").unwrap();
    let mesh1 = AssetProductRef::named(src_id, "mesh:1").unwrap();
    let skel1_ref = AssetProductRef::named(src_id, "skel:1").unwrap();

    // 1) 3-node ModelAsset: [Avatar (non-joint animated root), RootJoint, ChildJoint]
    //    paired with a 2-joint SkeletonAsset [RootJoint, ChildJoint] and a 3-joint full-scene PCLIP!
    let avatar_id = EntityUuid::try_random().unwrap();
    let root_j_id = EntityUuid::try_random().unwrap();
    let child_j_id = EntityUuid::try_random().unwrap();
    let model = ModelAsset::new(vec![
        ModelNode {
            id: avatar_id,
            name: "Avatar".into(),
            parent: None,
            local_transform: Affine3A::IDENTITY,
            primitives: vec![ModelPrimitive {
                mesh: mesh0,
                material: None,
            }],
            skin: Some(ModelSkin {
                skeleton: skel0_ref,
                joints: vec![1, 2],
            }),
            morph_weights: None,
            camera: None,
            light: None,
        },
        ModelNode {
            id: root_j_id,
            name: "RootJoint".into(),
            parent: Some(0),
            local_transform: Affine3A::from_translation(Vec3::Y),
            primitives: Vec::new(),
            skin: None,
            morph_weights: None,
            camera: None,
            light: None,
        },
        ModelNode {
            id: child_j_id,
            name: "ChildJoint".into(),
            parent: Some(1),
            local_transform: Affine3A::from_translation(Vec3::X),
            primitives: Vec::new(),
            skin: None,
            morph_weights: None,
            camera: None,
            light: None,
        },
    ])
    .unwrap();

    let inv_root = Affine3A::from_translation(Vec3::Y).inverse();
    let inv_child =
        (Affine3A::from_translation(Vec3::Y) * Affine3A::from_translation(Vec3::X)).inverse();
    let skel = Arc::new(
        SkeletonAsset::new(vec![
            SkeletonJoint {
                name: "RootJoint".into(),
                parent: None,
                local_transform: Affine3A::from_translation(Vec3::Y),
                inverse_bind: inv_root,
            },
            SkeletonJoint {
                name: "ChildJoint".into(),
                parent: Some(0),
                local_transform: Affine3A::from_translation(Vec3::X),
                inverse_bind: inv_child,
            },
        ])
        .unwrap(),
    );

    let layout = CompiledSkinLayout::try_from_model_skin(&model, 0, &skel).unwrap();
    assert_eq!(layout.bone_count(), 3);
    assert_eq!(layout.palette_len(), 2);
    assert_eq!(layout.dfs_to_palette(afterpose::BoneId(0)), None);
    assert_eq!(layout.dfs_to_palette(afterpose::BoneId(1)), Some(0));
    assert_eq!(layout.dfs_to_palette(afterpose::BoneId(2)), Some(1));
    assert_eq!(layout.palette_to_dfs(0), Some(afterpose::BoneId(1)));
    assert_eq!(layout.palette_to_dfs(1), Some(afterpose::BoneId(2)));

    // 3-joint PCLIP animating non-joint Avatar (+2 X, +90° Y), RootJoint (+90° Z), ChildJoint (at rest X).
    let avatar_anim = Transform::from_translation(Vec3::new(2.0, 0.0, 0.0))
        .with_rotation(Quat::from_rotation_y(FRAC_PI_2));
    let root_anim =
        Transform::from_translation(Vec3::Y).with_rotation(Quat::from_rotation_z(FRAC_PI_2));
    let child_anim = Transform::from_translation(Vec3::X);
    let frame = vec![
        prepose::Transform::new(
            avatar_anim.translation,
            avatar_anim.orientation(),
            Vec3::ONE,
        ),
        prepose::Transform::new(root_anim.translation, root_anim.orientation(), Vec3::ONE),
        prepose::Transform::new(child_anim.translation, child_anim.orientation(), Vec3::ONE),
    ];
    let pclip_bytes = build_pclip_bytes(&[frame.clone(), frame], 10, false, None, None, &[]);
    let pclip = SkeletalClipAsset::from_bytes(pclip_bytes).unwrap();

    let mut app = build_app();
    let clip_handle = add_asset(app.world_mut().unwrap(), pclip.clone()).unwrap();
    let graph = AnimationGraph::new_skeletal(ClipNode::skeletal(clip_handle).into(), []).unwrap();
    let graph_handle = add_asset(app.world_mut().unwrap(), graph).unwrap();

    let world = app.world_mut().unwrap();
    let host = world.spawn(Transform::IDENTITY).id();
    let e_avatar = world.spawn((Transform::IDENTITY, ChildOf(host))).id();
    let e_root = world
        .spawn((Transform::from_translation(Vec3::Y), ChildOf(e_avatar)))
        .id();
    let e_child = world
        .spawn((Transform::from_translation(Vec3::X), ChildOf(e_root)))
        .id();
    let socket_ent = world
        .spawn((
            Transform::IDENTITY,
            BoneSocket::new(BoneSocketTarget::Entity(e_child.into())),
        ))
        .id();

    let skin = MeshSkin3d::new(skel.clone(), vec![e_root, e_child])
        .unwrap()
        .try_with_model_skin(&model, 0)
        .unwrap();
    // Selective sync on ChildJoint (palette slot 1) with scene_entities bound: MUST pull full
    // ancestor closure [Avatar(0), RootJoint(1), ChildJoint(2)] so BoneSocket reflects Avatar's
    // animated rotation & translation too!
    let buf = SkinPoseBuffer3d::from_skin(&skin)
        .unwrap()
        .with_scene_entities(&[e_avatar, e_root, e_child])
        .with_ecs_sync_palette_joints([1]);
    world
        .entity_mut(host)
        .insert((skin.clone(), buf, AnimationGraphPlayer::new(graph_handle)));

    app.step_fixed_simulation(STEP).unwrap();
    assert!(
        app.world()
            .get::<AnimationGraphPlayer>(host)
            .unwrap()
            .error()
            .is_none(),
        "3-joint full-scene PCLIP must evaluate cleanly against 2-joint MeshSkin3d bound via ModelAsset"
    );
    app.update_with_delta(STEP).unwrap();

    // Analytical FK:
    // M_avatar = T(2,0,0) * Ry(90°)
    // M_root   = M_avatar * T(0,1,0) * Rz(90°)
    // M_child  = M_root * T(1,0,0)
    let m_avatar = avatar_anim.affine();
    let m_root = m_avatar * root_anim.affine();
    let m_child = m_root * child_anim.affine();
    let expected_palette = [
        Mat4::from(m_root * inv_root),
        Mat4::from(m_child * inv_child),
    ];

    // Check BoneSocket world position reflects Avatar's animated motion!
    let socket_pos = app
        .world()
        .get::<GlobalTransform>(socket_ent)
        .unwrap()
        .translation();
    assert!(
        socket_pos.distance(Vec3::from(m_child.translation)) < 1e-4,
        "BoneSocket on ChildJoint missed analytical full-scene FK: actual={socket_pos:?} expected={:?}",
        Vec3::from(m_child.translation)
    );

    // Check write_palette_from_buffer (afterpose flat FK) matches analytical 2-matrix palette!
    let mut afterpose_palette = Vec::new();
    let buffer = app.world().get::<SkinPoseBuffer3d>(host).unwrap();
    assert!(skin.write_palette_from_buffer(buffer, Affine3A::IDENTITY, &mut afterpose_palette));
    assert_eq!(afterpose_palette.len(), 2);
    for (idx, (actual, expected)) in afterpose_palette.iter().zip(&expected_palette).enumerate() {
        for col in 0..4 {
            assert!(
                actual.col(col).abs_diff_eq(expected.col(col), 1e-4),
                "afterpose flat palette mismatch at slot {idx} col {col}: actual={actual:?} expected={expected:?}"
            );
        }
    }

    // Check write_palette_from_prepose (prepose mapped FK) matches analytical 2-matrix palette!
    let prepose_locals: Vec<prepose::Transform> = buffer
        .pose()
        .locals()
        .iter()
        .copied()
        .map(nara_animation::afterpose_to_prepose_transform)
        .collect();
    let prepose_pose = prepose::LocalPose::from_transforms(&prepose_locals);
    let mut model_scratch = Vec::new();
    let mut prepose_palette = Vec::new();
    assert!(skin.write_palette_from_prepose(
        prepose_pose.as_ref(),
        Affine3A::IDENTITY,
        Affine3A::IDENTITY,
        prepose::ScaleInheritance::FullAffine,
        &mut model_scratch,
        &mut prepose_palette,
    ));
    assert_eq!(prepose_palette.len(), 2);
    for (idx, (actual, expected)) in prepose_palette.iter().zip(&expected_palette).enumerate() {
        for col in 0..4 {
            assert!(
                actual.col(col).abs_diff_eq(expected.col(col), 1e-4),
                "prepose mapped palette mismatch at slot {idx} col {col}: actual={actual:?} expected={expected:?}"
            );
        }
    }

    // Check SkeletalLodFastLane::from_compiled_layout handles M < N (2 palette joints, 3 scene bones)!
    let mut lod = SkeletalLodFastLane::from_compiled_layout(&layout, &[2], 0).unwrap();
    let mut lod_palette = vec![Mat4::IDENTITY; 2];
    lod.evaluate_skinning_matrices(
        &pclip,
        0.0,
        prepose::ClipBindingRef::Identity { joint_count: 3 },
        Affine3A::IDENTITY,
        Affine3A::IDENTITY,
        prepose::ScaleInheritance::FullAffine,
        &mut lod_palette,
    )
    .unwrap();
    for (idx, (actual, expected)) in lod_palette.iter().zip(&expected_palette).enumerate() {
        for col in 0..4 {
            assert!(
                actual.col(col).abs_diff_eq(expected.col(col), 1e-4),
                "LOD fast-lane palette mismatch at slot {idx} col {col}: actual={actual:?} expected={expected:?}"
            );
        }
    }

    // 2) Two-skin ModelAsset sharing ONE unified 5-node PCLIP and ONE shared SkinPoseBuffer3d!
    let multi_model = ModelAsset::new(vec![
        ModelNode {
            id: EntityUuid::try_random().unwrap(),
            name: "Avatar".into(),
            parent: None,
            local_transform: Affine3A::IDENTITY,
            primitives: Vec::new(),
            skin: None,
            morph_weights: None,
            camera: None,
            light: None,
        },
        ModelNode {
            id: EntityUuid::try_random().unwrap(),
            name: "LeftArm".into(),
            parent: Some(0),
            local_transform: Affine3A::from_translation(Vec3::NEG_X),
            primitives: vec![ModelPrimitive {
                mesh: mesh0,
                material: None,
            }],
            skin: Some(ModelSkin {
                skeleton: skel0_ref,
                joints: vec![1, 2],
            }),
            morph_weights: None,
            camera: None,
            light: None,
        },
        ModelNode {
            id: EntityUuid::try_random().unwrap(),
            name: "LeftHand".into(),
            parent: Some(1),
            local_transform: Affine3A::from_translation(Vec3::NEG_X),
            primitives: Vec::new(),
            skin: None,
            morph_weights: None,
            camera: None,
            light: None,
        },
        ModelNode {
            id: EntityUuid::try_random().unwrap(),
            name: "RightArm".into(),
            parent: Some(0),
            local_transform: Affine3A::from_translation(Vec3::X),
            primitives: vec![ModelPrimitive {
                mesh: mesh1,
                material: None,
            }],
            skin: Some(ModelSkin {
                skeleton: skel1_ref,
                joints: vec![3, 4],
            }),
            morph_weights: None,
            camera: None,
            light: None,
        },
        ModelNode {
            id: EntityUuid::try_random().unwrap(),
            name: "RightHand".into(),
            parent: Some(3),
            local_transform: Affine3A::from_translation(Vec3::X),
            primitives: Vec::new(),
            skin: None,
            morph_weights: None,
            camera: None,
            light: None,
        },
    ])
    .unwrap();
    let left_skel = Arc::new(
        SkeletonAsset::new(vec![
            joint("LeftArm", None, Transform::from_translation(Vec3::NEG_X)),
            joint(
                "LeftHand",
                Some(0),
                Transform::from_translation(Vec3::NEG_X),
            ),
        ])
        .unwrap(),
    );
    let right_skel = Arc::new(
        SkeletonAsset::new(vec![
            joint("RightArm", None, Transform::from_translation(Vec3::X)),
            joint("RightHand", Some(0), Transform::from_translation(Vec3::X)),
        ])
        .unwrap(),
    );
    let world = app.world_mut().unwrap();
    let dummies: Vec<Entity> = (0..4)
        .map(|_| world.spawn(Transform::IDENTITY).id())
        .collect();
    let skin_left = MeshSkin3d::new(left_skel, vec![dummies[0], dummies[1]])
        .unwrap()
        .try_with_model_skin(&multi_model, 0)
        .unwrap();
    let skin_right = MeshSkin3d::new(right_skel, vec![dummies[2], dummies[3]])
        .unwrap()
        .try_with_model_skin(&multi_model, 1)
        .unwrap();
    assert_eq!(skin_left.compiled_layout().unwrap().bone_count(), 5);
    assert_eq!(skin_right.compiled_layout().unwrap().bone_count(), 5);

    let five_frame = vec![
        prepose::Transform::new(Vec3::new(0.0, 3.0, 0.0), Quat::IDENTITY, Vec3::ONE),
        prepose::Transform::new(Vec3::NEG_X, Quat::from_rotation_z(0.3), Vec3::ONE),
        prepose::Transform::new(Vec3::NEG_X, Quat::IDENTITY, Vec3::ONE),
        prepose::Transform::new(Vec3::X, Quat::from_rotation_z(-0.4), Vec3::ONE),
        prepose::Transform::new(Vec3::X, Quat::IDENTITY, Vec3::ONE),
    ];
    let five_clip =
        SkeletalClipAsset::from_bytes(build_pclip_bytes(&[five_frame], 30, false, None, None, &[]))
            .unwrap();
    let mut shared_buf = SkinPoseBuffer3d::from_skin(&skin_left).unwrap();
    shared_buf
        .sample_pclip(
            &five_clip,
            0.0,
            prepose::ClipBindingRef::Identity { joint_count: 5 },
        )
        .unwrap();
    let mut left_mats = Vec::new();
    let mut right_mats = Vec::new();
    assert!(skin_left.write_palette_from_buffer(&shared_buf, Affine3A::IDENTITY, &mut left_mats));
    assert!(skin_right.write_palette_from_buffer(&shared_buf, Affine3A::IDENTITY, &mut right_mats));
    assert_eq!(left_mats.len(), 2);
    assert_eq!(right_mats.len(), 2);
    // Both skins inherit Avatar's +3.0 Y translation from the single shared unified PCLIP!
    assert!((left_mats[0].w_axis.y - 3.0).abs() < 1e-4);
    assert!((right_mats[0].w_axis.y - 3.0).abs() < 1e-4);

    // 3) Optional ClipBinding::Mapped on CompiledSkinLayout driving a 3-bone scene layout from a 1-track PCLIP!
    let mapped_binding = prepose::ClipBinding::Mapped {
        target_joint_count: 3,
        track_to_joint: vec![2u16].into_boxed_slice(),
        missing_policy: prepose::MissingJointPolicy::FillRest,
        coverage_mask: vec![1.0_f32; 3].into_boxed_slice(),
    };
    let mapped_layout = Arc::new(
        CompiledSkinLayout::try_from_model_skin(&model, 0, &skel)
            .unwrap()
            .with_clip_binding(mapped_binding)
            .unwrap(),
    );
    let partial_clip = SkeletalClipAsset::from_bytes(build_pclip_bytes(
        &[vec![prepose::Transform::new(
            Vec3::new(5.0, 0.0, 0.0),
            Quat::IDENTITY,
            Vec3::ONE,
        )]],
        30,
        false,
        None,
        None,
        &[],
    ))
    .unwrap();
    let partial_h = add_asset(app.world_mut().unwrap(), partial_clip).unwrap();
    let partial_graph =
        AnimationGraph::new_skeletal(ClipNode::skeletal(partial_h).into(), []).unwrap();
    let partial_gh = add_asset(app.world_mut().unwrap(), partial_graph).unwrap();
    let partial_host = app
        .world_mut()
        .unwrap()
        .spawn((
            Transform::IDENTITY,
            SkinPoseBuffer3d::from_layout(mapped_layout),
            AnimationGraphPlayer::new(partial_gh),
        ))
        .id();
    app.step_fixed_simulation(STEP).unwrap();
    assert!(
        app.world()
            .get::<AnimationGraphPlayer>(partial_host)
            .unwrap()
            .error()
            .is_none()
    );
    let p_buf = app.world().get::<SkinPoseBuffer3d>(partial_host).unwrap();
    // Unmapped bone 1 retains rest Y=1.0; mapped bone 2 gets x=5.0!
    assert!((p_buf.pose().local(afterpose::BoneId(1)).translation.y - 1.0).abs() < 1e-4);
    assert!((p_buf.pose().local(afterpose::BoneId(2)).translation.x - 5.0).abs() < 1e-4);
}

#[test]
fn phase2_skeletal_clip_and_pose_database_npak_loaders_and_validate_bytes() {
    use nara_animation::{PoseDatabaseLoader, SkeletalClipLoader};
    use nara_asset::{
        AssetAppExt, AssetLoadError, AssetServer, Assets, NpakEntryKind, RuntimeAssetMode,
        RuntimeAssetSource,
        cooked::{NpakArchive, NpakCompression, NpakInput, encode_npak},
        prepare_asset,
    };
    use nara_core::{AssetId, vfs::MemoryAssetSource};

    assert_eq!(NpakEntryKind::SkeletalClip.to_wire(), 30);
    assert_eq!(NpakEntryKind::PoseDatabase.to_wire(), 31);

    let full_frames: Vec<Vec<prepose::Transform>> = (0..4)
        .map(|f| {
            vec![prepose::Transform::new(
                Vec3::new(f as f32, 0.0, 0.0),
                Quat::IDENTITY,
                Vec3::ONE,
            )]
        })
        .collect();
    let pclip_bytes = build_pclip_bytes(&full_frames, 30, false, Some(0b1001), None, &[]);
    let hot_clip = SkeletalClipAsset::from_bytes(pclip_bytes.clone()).unwrap();
    let (pdb0_bytes, _pbck_bytes) = build_pdb0_and_pbck(&hot_clip, &full_frames);

    // Zero-copy validate_bytes succeeds on valid bytes and rejects truncated/corrupted payloads.
    SkeletalClipAsset::validate_bytes(&pclip_bytes).unwrap();
    PoseDatabaseAsset::validate_bytes(&pdb0_bytes).unwrap();
    assert!(SkeletalClipAsset::validate_bytes(&pclip_bytes[..12]).is_err());
    assert!(PoseDatabaseAsset::validate_bytes(&pdb0_bytes[..12]).is_err());
    let clip_id: AssetId = "0193a100-3333-7000-8000-000000000001".parse().unwrap();
    let db_id: AssetId = "0193a100-3333-7000-8000-000000000002".parse().unwrap();
    let hot_ref = nara_asset::AssetProductRef::primary(clip_id);
    assert!(matches!(
        PoseDatabaseAsset::from_cooked(&pdb0_bytes),
        Err(prepose::DatabaseError::InvalidMagic)
    ));
    let npdb_bytes = PoseDatabaseAsset::from_bytes(pdb0_bytes.clone())
        .unwrap()
        .with_hot_clips(vec![hot_ref])
        .unwrap()
        .encode_cooked()
        .unwrap();

    let npak_bytes = encode_npak(&[
        NpakInput::new(
            clip_id,
            NpakEntryKind::SkeletalClip,
            &pclip_bytes,
            NpakCompression::Lz4,
        ),
        NpakInput::new(
            db_id,
            NpakEntryKind::PoseDatabase,
            &npdb_bytes,
            NpakCompression::Lz4,
        ),
    ])
    .unwrap();
    let archive =
        RuntimeAssetSource::from_npak_archive(NpakArchive::from_bytes(npak_bytes).unwrap().into());

    // Direct prepare_asset verification for both loaders + wrong-kind rejection.
    let prepared_clip = prepare_asset(&archive, clip_id, &SkeletalClipLoader).unwrap();
    assert_eq!(prepared_clip.value().as_bytes(), pclip_bytes.as_slice());
    let prepared_db = prepare_asset(&archive, db_id, &PoseDatabaseLoader).unwrap();
    assert_eq!(prepared_db.value().as_bytes(), pdb0_bytes.as_slice());

    let wrong_source = RuntimeAssetSource::from_memory_with_kinds(
        RuntimeAssetMode::Cooked,
        MemoryAssetSource::new(),
        [(clip_id, NpakEntryKind::Raw), (db_id, NpakEntryKind::Raw)],
    );
    assert!(matches!(
        prepare_asset(&wrong_source, clip_id, &SkeletalClipLoader),
        Err(AssetLoadError::WrongKind {
            expected: NpakEntryKind::SkeletalClip,
            actual: NpakEntryKind::Raw,
            ..
        })
    ));
    assert!(matches!(
        prepare_asset(&wrong_source, db_id, &PoseDatabaseLoader),
        Err(AssetLoadError::WrongKind {
            expected: NpakEntryKind::PoseDatabase,
            actual: NpakEntryKind::Raw,
            ..
        })
    ));

    // Full App + AnimationPlugin + AssetServer cooked load verification!
    let mut app = build_app();
    app.set_asset_source(archive).unwrap();
    let (clip_handle, db_handle) = {
        let mut server = app.world_mut().unwrap().resource_mut::<AssetServer>();
        (
            server.load_id::<SkeletalClipAsset>(clip_id).unwrap(),
            server.load_id::<PoseDatabaseAsset>(db_id).unwrap(),
        )
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        app.update_with_delta(STEP).unwrap();
        let clip_ready = app
            .world()
            .resource::<Assets<SkeletalClipAsset>>()
            .get(clip_handle)
            .is_some();
        let db_ready = app
            .world()
            .resource::<Assets<PoseDatabaseAsset>>()
            .get(db_handle)
            .is_some();
        if clip_ready && db_ready {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for SkeletalClipLoader / PoseDatabaseLoader to finish loading"
        );
        std::thread::yield_now();
    }
    let loaded_clip = app
        .world()
        .resource::<Assets<SkeletalClipAsset>>()
        .get(clip_handle)
        .expect(
            "SkeletalClipLoader should load cooked NpakEntryKind::SkeletalClip via AssetServer",
        );
    assert_eq!(loaded_clip.as_bytes(), pclip_bytes.as_slice());
    let loaded_db = app
        .world()
        .resource::<Assets<PoseDatabaseAsset>>()
        .get(db_handle)
        .expect(
            "PoseDatabaseLoader should load cooked NpakEntryKind::PoseDatabase via AssetServer",
        );
    assert_eq!(loaded_db.as_bytes(), pdb0_bytes.as_slice());
}

fn presented_x(app: &App, e: Entity) -> f32 {
    let Some(KeyframeValue::Vec3(value)) = app
        .world()
        .get::<AnimationGraphPlayer>(e)
        .unwrap()
        .presented_property(e, Transform::COMPONENT_ID, "translation")
    else {
        panic!("missing visual translation")
    };
    value.x
}

#[test]
fn t09_skeletal_residual_targets_nonzero_dfs_and_selective_sync_keeps_parent() {
    let root_id = EntityUuid::try_random().unwrap();
    let mut peers = Vec::new();
    for cadence in [
        AnimationUpdateCadence::EVERY_TICK,
        AnimationUpdateCadence::every(4),
        AnimationUpdateCadence::offscreen(),
    ] {
        let mut app = build_app();
        let world = app.world_mut().unwrap();
        let skeleton = Arc::new(
            SkeletonAsset::new(vec![
                joint("parent", None, Transform::IDENTITY),
                joint("root", Some(0), Transform::IDENTITY),
            ])
            .unwrap(),
        );
        let frames: Vec<_> = (0..3)
            .map(|i| {
                vec![
                    prepose::Transform::new(
                        Vec3::ZERO,
                        Quat::from_rotation_y(0.2 * i as f32),
                        Vec3::ONE,
                    ),
                    prepose::Transform::IDENTITY,
                ]
            })
            .collect();
        let motion = (0..3)
            .map(|i| ((Vec3::X + Vec3::Y) * i as f32, Quat::IDENTITY))
            .collect();
        let clip = add_asset(
            world,
            SkeletalClipAsset::from_bytes(build_pclip_bytes(
                &frames,
                10,
                false,
                None,
                Some(((Vec3::ZERO, Quat::IDENTITY), motion)),
                &[],
            ))
            .unwrap(),
        )
        .unwrap();
        let graph = add_asset(
            world,
            AnimationGraph::new_skeletal(ClipNode::skeletal(clip).into(), []).unwrap(),
        )
        .unwrap();
        let owner = world.spawn(Transform::IDENTITY).id();
        let parent = world.spawn((Transform::IDENTITY, ChildOf(owner))).id();
        let root = world.spawn((Transform::IDENTITY, ChildOf(parent))).id();
        let skin = MeshSkin3d::new(skeleton.clone(), vec![parent, root]).unwrap();
        let mut buffer = SkinPoseBuffer3d::from_skin(&skin).unwrap();
        buffer.clear_ecs_sync_joints();
        let mut player = AnimationGraphPlayer::new(graph);
        player.set_update_cadence(cadence);
        world.entity_mut(owner).insert((
            skin,
            buffer,
            player,
            AnimationTargetEntities::new([(root_id, root)].into()),
            RootMotion3d::new(Some(root_id)).with_mode(RootMotionMode::PlanarXZAndYaw),
        ));
        peers.push((app, owner, parent, root));
    }
    for _ in 0..2 {
        let mut reference = None;
        for (app, owner, parent, root) in &mut peers {
            let (owner, parent, root) = (*owner, *parent, *root);
            app.step_fixed_simulation(Duration::from_millis(100))
                .unwrap();
            let world = app.world();

            let p = world.get::<AnimationGraphPlayer>(owner).unwrap();
            assert!(p.error().is_none(), "{:?}", p.error());
            let basis = world.get::<Transform>(parent).unwrap();
            let residual = world.get::<Transform>(root).unwrap();
            assert_eq!(basis.translation, Vec3::ZERO);
            assert_ne!(basis.rotation, Quat::IDENTITY);
            assert!(residual.translation.y > 0.9);
            let key = |e| {
                [owner, parent, root]
                    .iter()
                    .position(|&entity| entity == e)
                    .map(|i| i as u64)
            };
            let mut bytes = FixedBytes::new(&key);
            nara_app::FixedCheckpoint::encode(p, world, owner, &mut bytes);
            let state = (
                *basis,
                *residual,
                world.get::<RootMotion3d>(owner).unwrap().delta(),
                bytes.finish(),
            );
            assert_eq!(reference.get_or_insert_with(|| state.clone()), &state);
        }
    }
}

#[test]
fn sync_group_delayed_activation_uses_exact_fractional_anchor_for_root_motion() {
    let mut app = build_app();
    let world = app.world_mut().unwrap();
    let period = Duration::from_nanos(95_703_125);
    let idle = add_asset(
        world,
        linear_vec3_clip(period, PropertyPlaybackMode::Loop, Vec3::ZERO, Vec3::ZERO),
    )
    .unwrap();
    let moving = add_asset(
        world,
        linear_vec3_clip(period, PropertyPlaybackMode::Loop, Vec3::ZERO, Vec3::X),
    )
    .unwrap();
    let machine = AnimationNode::StateMachine(StateMachineNode {
        initial: 0,
        states: vec![
            AnimationState::new("idle", ClipNode::new(idle).into()),
            AnimationState::new("walk", ClipNode::new(moving).into()),
        ],
        aliases: vec![],
        transitions: vec![StateTransition {
            from: TransitionSource::State(0),
            to: 1,
            conditions: vec![],
            exit_time: Some(1.),
            crossfade: Duration::ZERO,
        }],
    });
    let graph = AnimationGraph::new(machine, [])
        .unwrap()
        .with_state_sync_group(&[], "walk", "motion", SyncGroupRole::Auto)
        .unwrap();
    let handle = add_asset(world, graph).unwrap();
    let e = world
        .spawn((
            Transform::IDENTITY,
            AnimationGraphPlayer::new(handle),
            RootMotion3d::new(None),
        ))
        .id();
    let tick = Duration::from_millis(100);
    app.step_fixed_simulation(tick).unwrap();
    let player = app.world().get::<AnimationGraphPlayer>(e).unwrap();
    assert_eq!(player.current_state(), Some("walk"), "{:?}", player.error());
    let expected = (tick - period).as_secs_f64() / period.as_secs_f64();
    assert!((player.sync_group_cycles("motion").unwrap() - expected).abs() < 1e-12);
    let delta = app
        .world()
        .get::<RootMotion3d>(e)
        .unwrap()
        .delta()
        .translation;
    assert!(
        delta.distance(Vec3::X * expected as f32) < 1e-6,
        "{delta:?}"
    );
}

fn interval_leader_run(ticks: &[u64]) -> (String, f64) {
    let mut app = build_app();
    let world = app.world_mut().unwrap();
    let states = [("a", 1), ("b", 4), ("c", 2)]
        .into_iter()
        .map(|(name, secs)| {
            let clip = add_asset(
                world,
                linear_vec3_clip(
                    Duration::from_secs(secs),
                    PropertyPlaybackMode::Loop,
                    Vec3::ZERO,
                    Vec3::X,
                ),
            )
            .unwrap();
            AnimationState::new(name, ClipNode::new(clip).into())
        })
        .collect();
    let transitions = [0.5, 0.125]
        .into_iter()
        .enumerate()
        .map(|(i, exit)| StateTransition {
            from: TransitionSource::State(i),
            to: i + 1,
            conditions: vec![],
            exit_time: Some(exit),
            crossfade: Duration::ZERO,
        })
        .collect();
    let machine = AnimationNode::StateMachine(StateMachineNode {
        initial: 0,
        states,
        aliases: vec![],
        transitions,
    });
    let graph = AnimationGraph::new(machine, [])
        .unwrap()
        .with_state_sync_group(&[], "a", "motion", SyncGroupRole::Auto)
        .unwrap()
        .with_state_sync_group(&[], "b", "motion", SyncGroupRole::Leader)
        .unwrap()
        .with_state_sync_group(&[], "c", "motion", SyncGroupRole::Auto)
        .unwrap();
    let handle = add_asset(world, graph).unwrap();
    let e = world
        .spawn((Transform::IDENTITY, AnimationGraphPlayer::new(handle)))
        .id();
    for &ms in ticks {
        app.step_fixed_simulation(Duration::from_millis(ms))
            .unwrap();
    }
    let player = app.world().get::<AnimationGraphPlayer>(e).unwrap();
    assert!(player.error().is_none(), "{:?}", player.error());
    (
        player.current_state().unwrap().to_owned(),
        player.sync_group_cycles("motion").unwrap(),
    )
}
#[test]
fn sync_group_future_leader_cannot_delay_its_own_activation() {
    for ticks in [&[600][..], &[400, 200], &[500, 100]] {
        let (state, cycles) = interval_leader_run(ticks);
        assert_eq!(state, "b");
        assert!((cycles - 0.525).abs() < 1e-9, "{cycles}");
    }
}
#[test]
fn sync_group_multi_transition_integrates_each_active_period() {
    for ticks in [&[1200][..], &[600, 600], &[500, 500, 200]] {
        let (state, cycles) = interval_leader_run(ticks);
        assert_eq!(state, "c");
        assert!((cycles - 0.725).abs() < 1e-9, "{cycles}");
    }
}

#[test]
fn planar_default_model_host_maps_unique_scene_skeleton_root() {
    for count in [1, 2] {
        let mut app = build_app();
        let world = app.world_mut().unwrap();
        let skel = Arc::new(
            SkeletonAsset::new(
                ["root", "other"]
                    .into_iter()
                    .take(count)
                    .map(|name| joint(name, None, Transform::IDENTITY))
                    .collect(),
            )
            .unwrap(),
        );
        let frames = vec![vec![prepose::Transform::IDENTITY; count]; 3];
        let motion = (0..3)
            .map(|i| ((Vec3::X + Vec3::Y) * i as f32, Quat::IDENTITY))
            .collect();
        let clip = add_asset(
            world,
            SkeletalClipAsset::from_bytes(build_pclip_bytes(
                &frames,
                10,
                false,
                None,
                Some(((Vec3::ZERO, Quat::IDENTITY), motion)),
                &[],
            ))
            .unwrap(),
        )
        .unwrap();
        let graph = add_asset(
            world,
            AnimationGraph::new_skeletal(ClipNode::skeletal(clip).into(), []).unwrap(),
        )
        .unwrap();
        let owner = world.spawn(Transform::IDENTITY).id();
        let nodes: Vec<_> = (0..count)
            .map(|_| world.spawn((Transform::IDENTITY, ChildOf(owner))).id())
            .collect();
        let node = nodes[0];
        let skin = MeshSkin3d::new(skel, nodes.clone()).unwrap();
        let buffer = SkinPoseBuffer3d::from_skin(&skin)
            .unwrap()
            .with_scene_entities(&nodes);
        assert_eq!(buffer.scene_entities().unwrap()[0], Some(node));
        world.entity_mut(owner).insert((
            buffer,
            AnimationGraphPlayer::new(graph),
            RootMotion3d::new(None).with_mode(RootMotionMode::PlanarXZAndYaw),
        ));
        app.step_fixed_simulation(Duration::from_millis(100))
            .unwrap();
        let player = app.world().get::<AnimationGraphPlayer>(owner).unwrap();
        if count > 1 {
            assert!(
                matches!(
                    player.error(),
                    Some(nara_animation::graph::AnimationGraphError::InvalidRootMotionBasis)
                ),
                "{:?}",
                player.error()
            );
            continue;
        }
        assert!(player.error().is_none(), "{:?}", player.error());
        let delta = app.world().get::<RootMotion3d>(owner).unwrap().delta();
        assert!(delta.translation.distance(Vec3::X) < 1e-3);
        assert!(app.world().get::<Transform>(node).unwrap().translation.y > 0.9);
    }
}

#[test]
fn empty_skeletal_clip_commits_its_clock_without_sampling_or_notifying() {
    use prepose::format;
    let mut bytes = vec![0; format::FRONT_MATTER_WORDS * 4];
    write_u32_at(&mut bytes, 0, format::MAGIC);
    write_u32_at(
        &mut bytes,
        1,
        u32::from(format::VERSION_MAJOR) | (u32::from(format::VERSION_MINOR) << 16),
    );
    write_u32_at(&mut bytes, 2, format::FRONT_MATTER_WORDS as u32);
    write_u32_at(&mut bytes, 7, 30);
    write_u32_at(&mut bytes, 8, 1);
    write_u32_at(&mut bytes, 10, u32::from(format::SEGMENT_SHIFT_16));
    let hash = format::compute_content_hash(&bytes);
    write_u32_at(&mut bytes, 15, hash);
    let empty = SkeletalClipAsset::from_bytes(bytes).unwrap();
    assert_eq!(
        (
            empty.logical_frames(),
            empty.joint_count(),
            empty.scalar_count()
        ),
        (0, 0, 0)
    );
    let mut app = build_app();
    let w = app.world_mut().unwrap();
    let h = add_asset(w, empty.clone()).unwrap();
    let machine = StateMachineNode {
        initial: 0,
        states: vec![AnimationState::new("empty", ClipNode::skeletal(h).into())],
        aliases: vec![],
        transitions: vec![],
    };
    let graph = AnimationGraph::new_skeletal(AnimationNode::StateMachine(machine), []).unwrap();
    let mut p = AnimationGraphPlayer::new(add_asset(w, graph).unwrap());
    p.set_skeletal_notify_windows(
        h,
        vec![AnimNotifyStateWindow::new("empty", Duration::ZERO, STEP)],
    )
    .unwrap();
    let e = w.spawn(p).id();
    for tick in 1..=2 {
        app.step_fixed_simulation(STEP).unwrap();
        let p = app.world().get::<AnimationGraphPlayer>(e).unwrap();
        assert!(p.error().is_none(), "{:?}", p.error());
        assert_eq!(p.state_elapsed(), Some(STEP * tick));
        assert!(
            app.world()
                .resource::<FixedEventLog<FixedMessage<AnimNotifyStateEvent>>>()
                .at(u64::from(tick))
                .is_empty()
        );
    }
    let current = fixed_checkpoint_bytes(&app);
    app.world_mut()
        .unwrap()
        .resource_mut::<nara_asset::Assets<SkeletalClipAsset>>()
        .insert(h, empty);
    assert_ne!(current, fixed_checkpoint_bytes(&app));
}

#[test]
fn failed_skeletal_clip_checkpoint_ignores_handle_allocation_order() {
    use nara_asset::{AssetEvents, AssetServer, AssetStates};
    let run = |padding| {
        let mut app = build_app();
        let w = app.world_mut().unwrap();
        let mut server = w.resource_mut::<AssetServer>();
        for _ in 0..padding {
            let _ = server.reserve_anonymous::<SkeletalClipAsset>().unwrap();
        }
        let h = server.reserve_anonymous::<SkeletalClipAsset>().unwrap();
        let mut states = w.resource_mut::<AssetStates>();
        states.set_loading(h.id(), false);
        states.fail_loading(h.id(), "missing".into(), &mut AssetEvents::default());
        let graph = AnimationGraph::new_skeletal(ClipNode::skeletal(h).into(), []).unwrap();
        let g = add_asset(w, graph).unwrap();
        let e = w.spawn(AnimationGraphPlayer::new(g)).id();
        app.step_fixed_simulation(STEP).unwrap();
        let error = app.world().get::<AnimationGraphPlayer>(e).unwrap().error();
        assert!(matches!(
            error,
            Some(nara_animation::graph::AnimationGraphError::FailedSkeletalClip(handle)) if *handle == h
        ));
        (h.id(), fixed_checkpoint_bytes(&app))
    };
    let a = run(0);
    let b = run(4);
    assert_ne!(a.0, b.0);
    assert_eq!(a.1, b.1);
}

#[test]
fn rounded_skeletal_endpoint_reaches_last_pose_scalar_and_root_frame() {
    let last = prepose::Transform::new(Vec3::Y, Quat::IDENTITY, Vec3::ONE);
    let bytes = build_pclip_bytes(
        &[vec![prepose::Transform::IDENTITY], vec![last]],
        800_000_000,
        false,
        None,
        Some((
            (Vec3::X, Quat::IDENTITY),
            vec![(Vec3::ZERO, Quat::IDENTITY), (Vec3::X, Quat::IDENTITY)],
        )),
        &[vec![0., 1.]],
    );
    let clip = SkeletalClipAsset::from_bytes(bytes).unwrap();
    assert_eq!(clip.duration(), Duration::from_nanos(1));
    let mut app = build_app();
    let w = app.world_mut().unwrap();
    let h = add_asset(w, clip).unwrap();
    let graph = AnimationGraph::new_skeletal(ClipNode::skeletal(h).into(), []).unwrap();
    let g = add_asset(w, graph).unwrap();
    let joint_entity = w.spawn(Transform::IDENTITY).id();
    let skeleton =
        Arc::new(SkeletonAsset::new(vec![joint("root", None, Transform::IDENTITY)]).unwrap());
    let skin = MeshSkin3d::new(skeleton, vec![joint_entity]).unwrap();
    let e = w
        .spawn((
            Transform::IDENTITY,
            skin,
            RootMotion3d::new(None),
            AnimationGraphPlayer::new(g),
        ))
        .id();
    app.step_fixed_simulation(STEP).unwrap();
    let w = app.world();
    let player = w.get::<AnimationGraphPlayer>(e).unwrap();
    assert!(player.error().is_none(), "{:?}", player.error());
    assert_eq!(player.skeletal_scalars(), &[1.]);
    assert_eq!(
        w.get::<Transform>(joint_entity).unwrap().translation,
        Vec3::Y
    );
    assert_eq!(
        w.get::<RootMotion3d>(e).unwrap().delta().translation,
        Vec3::X
    );
}

#[test]
fn selective_sync_uses_each_mesh_palette_on_a_shared_skeleton_without_scene_entities() {
    use nara_animation::CompiledSkinLayout;

    let mut world = World::new();
    let [root, elbow, hand] = std::array::from_fn(|_| world.spawn(Transform::IDENTITY).id());
    let joint = |name: &str, parent| SkeletonJoint {
        name: name.into(),
        parent,
        local_transform: Affine3A::IDENTITY,
        inverse_bind: Affine3A::IDENTITY,
    };
    let skeleton_a = SkeletonAsset::new(vec![
        joint("elbow", Some(1)),
        joint("root", None),
        joint("hand", Some(0)),
    ])
    .unwrap();
    let skin_a = MeshSkin3d::new(Arc::new(skeleton_a), [elbow, root, hand]).unwrap();
    let scene = skin_a.compiled_layout().unwrap().scene_skeleton();
    let skeleton_b =
        Arc::new(SkeletonAsset::new(vec![joint("hand", Some(1)), joint("elbow", None)]).unwrap());
    let layout_b =
        CompiledSkinLayout::from_shared_scene_skeleton(Arc::clone(scene), &[2, 0], &skeleton_b)
            .unwrap();
    let unrelated = MeshSkin3d::new(skeleton_b, [hand, elbow]).unwrap();
    let skin_b = unrelated
        .clone()
        .with_compiled_layout(Arc::new(layout_b))
        .unwrap();
    let layout = skin_b.compiled_layout().unwrap();
    let elbow_bone = layout.palette_to_dfs(1).unwrap();
    let hand_bone = layout.palette_to_dfs(0).unwrap();
    let scene_only = CompiledSkinLayout::from_scene_skeleton_only(Arc::clone(scene));
    for mut buffer in [
        SkinPoseBuffer3d::from_layout(Arc::new(scene_only)),
        SkinPoseBuffer3d::from_skin(&skin_a).unwrap(),
    ] {
        assert!(buffer.scene_entities().is_none());
        buffer.mark_ecs_sync_bone(elbow_bone);
        buffer.pose_mut().mutate_locals_all(|locals| {
            locals[0].translation = Vec3::Z;
            locals[elbow_bone.index()].translation = Vec3::Y;
            locals[hand_bone.index()].translation = Vec3::X;
        });
        buffer.sync_selected_ecs_transforms(&unrelated, &mut world);
        for entity in [root, elbow, hand] {
            assert_eq!(
                *world.get::<Transform>(entity).unwrap(),
                Transform::IDENTITY
            );
        }
        buffer.sync_selected_ecs_transforms(&skin_b, &mut world);
        assert_eq!(world.get::<Transform>(elbow).unwrap().translation, Vec3::Y);
        for entity in [root, hand] {
            assert_eq!(
                *world.get::<Transform>(entity).unwrap(),
                Transform::IDENTITY
            );
        }

        let ik =
            Affine3A::from_rotation_translation(Quat::from_rotation_z(FRAC_PI_2), Vec3::Y * 5.0);
        let mut worlds = Vec::new();
        assert!(skin_b.compute_world_transforms_into(
            &buffer,
            Affine3A::IDENTITY,
            &mut worlds,
            |entity| {
                assert_eq!(entity, elbow);
                Some(ik)
            }
        ));
        assert_eq!(worlds[0], Affine3A::from_translation(Vec3::Z));
        assert_eq!(worlds[elbow_bone.index()], ik);
        assert_eq!(
            worlds[hand_bone.index()],
            ik * Affine3A::from_translation(Vec3::X)
        );
        world.entity_mut(elbow).insert(Transform::IDENTITY);
    }
}

#[test]
fn readonly_buffer_palette_matches_afterpose_bits_in_reordered_palette() {
    let mut world = World::new();
    let joints = [world.spawn_empty().id(), world.spawn_empty().id()];
    let skeleton = SkeletonAsset::new(vec![
        SkeletonJoint {
            name: "tip".into(),
            parent: Some(1),
            local_transform: Affine3A::from_translation(Vec3::Y),
            inverse_bind: Affine3A::from_translation(-Vec3::Y),
        },
        SkeletonJoint {
            name: "root".into(),
            parent: None,
            local_transform: Affine3A::IDENTITY,
            inverse_bind: Affine3A::IDENTITY,
        },
    ])
    .unwrap();
    let skin = MeshSkin3d::new(Arc::new(skeleton), joints).unwrap();
    assert_eq!(skin.pose_owner(), None);
    let mut buffer = SkinPoseBuffer3d::from_skin(&skin).unwrap();
    buffer
        .pose_mut()
        .set_root(Affine3A::from_rotation_translation(
            Quat::from_rotation_y(0.4),
            Vec3::Z,
        ));
    buffer.pose_mut().mutate_locals_all(|locals| {
        locals[0].scale = Vec3::new(1.5, 2.0, 0.5);
        locals[1].rotation = Quat::from_rotation_x(-0.78);
    });
    buffer.clear_ecs_sync_joints();
    let inverse = Affine3A::from_translation(Vec3::new(-0.2, 0.5, 0.9));
    let mut reference = Vec::new();
    let mut cached = buffer.pose().clone();
    assert!(skin.write_palette_from_afterpose(&mut cached, inverse, &mut reference));
    let mut compact = Vec::new();
    let mut scratch = Vec::new();
    let mut readonly = Vec::new();
    assert!(skin.write_palette_from_buffer(&buffer, inverse, &mut compact));
    assert!(skin.write_palette_from_buffer_readonly(&buffer, inverse, &mut scratch, &mut readonly));
    let bits = |m: &Mat4| m.to_cols_array().map(f32::to_bits);
    for palette in [&compact, &readonly] {
        assert!(palette.iter().map(bits).eq(reference.iter().map(bits)));
    }
    assert_eq!(scratch, cached.models_if_synced().unwrap());
    assert!(buffer.pose().models_if_synced().is_none());
    let invalid = Affine3A::from_translation(Vec3::splat(f32::INFINITY));
    scratch.clear();
    assert!(!skin.write_palette_from_buffer_readonly(
        &buffer,
        invalid,
        &mut scratch,
        &mut readonly
    ));
    assert!(scratch.is_empty() && readonly.is_empty());
    assert!(!skin.write_palette_from_buffer(&buffer, invalid, &mut compact));
    assert!(compact.is_empty());
    assert!(skin.compute_world_transforms_into(
        &buffer,
        Affine3A::IDENTITY,
        &mut scratch,
        |_| panic!("pure buffer mode queried ECS")
    ));
    assert_eq!(scratch, cached.models_if_synced().unwrap());
}

#[test]
fn o20_9a1_uro_pre_cut_flush_preserves_outgoing_velocity_and_absolute_origins() {
    let mut app = build_app();
    let world = app.world_mut().unwrap();

    // 4 m/s property clip starting at x = 100.0 over 1.0s (100.0 -> 104.0).
    let moving = add_asset(
        world,
        linear_vec3_clip(
            Duration::from_secs(1),
            PropertyPlaybackMode::Once,
            Vec3::new(100.0, 0.0, 0.0),
            Vec3::new(104.0, 0.0, 0.0),
        ),
    )
    .unwrap();
    // Last displayed x at tick 5 is 100.5 (5 * 25ms * 4 m/s = 0.5m).
    // Cutting to a stationary clip at hold_x = 100.5 after 1 skipped tick isolates outgoing
    // velocity preservation: zero-wiped velocity stays flat at 100.5, while 4 m/s overshoots smoothly.
    let hold_x = 100.5_f32;
    let hold_a = add_asset(
        world,
        linear_vec3_clip(
            Duration::from_secs(2),
            PropertyPlaybackMode::Loop,
            Vec3::new(hold_x, 0.0, 0.0),
            Vec3::new(hold_x, 0.0, 0.0),
        ),
    )
    .unwrap();
    let hold_b = add_asset(
        world,
        linear_vec3_clip(
            Duration::from_secs(2),
            PropertyPlaybackMode::Loop,
            Vec3::new(hold_x, 0.0, 0.0),
            Vec3::new(hold_x, 0.0, 0.0),
        ),
    )
    .unwrap();

    let graph = add_asset(
        world,
        AnimationGraph::new(
            AnimationNode::StateMachine(StateMachineNode {
                initial: 0,
                states: vec![
                    AnimationState::new("move", ClipNode::new(moving).into()),
                    AnimationState::new("hold_a", ClipNode::new(hold_a).into()),
                    AnimationState::new("hold_b", ClipNode::new(hold_b).into()),
                ],
                aliases: Vec::new(),
                transitions: Vec::new(),
            }),
            [],
        )
        .unwrap(),
    )
    .unwrap();

    let mut player = AnimationGraphPlayer::new(graph);
    player.clock = SimClock::Virtual;
    player
        .set_transition_blend_mode(TransitionBlendMode::Inertialize {
            halflife_secs: 0.15,
        })
        .unwrap();
    let entity = world
        .spawn((Transform::from_xyz(100.0, 0.0, 0.0), player))
        .id();

    // 5 evaluated ticks at 4 m/s (t = 25ms..125ms, uro_tick 0..5).
    for _ in 0..5 {
        app.update_with_delta(STEP).unwrap();
    }
    assert!((app.world().get::<Transform>(entity).unwrap().translation.x - 100.5).abs() < 1e-4);

    // Enable every(4): tick 6 (uro_tick = 5, 5 % 4 == 1) is skipped.
    app.world_mut()
        .unwrap()
        .get_mut::<AnimationGraphPlayer>(entity)
        .unwrap()
        .set_update_cadence(AnimationUpdateCadence::every(4));
    app.update_with_delta(STEP).unwrap();
    assert_eq!(
        app.world()
            .get::<AnimationGraphPlayer>(entity)
            .unwrap()
            .uro_skipped_pose_evals(),
        1
    );

    // Cut to stationary clip at current x = 100.7 on tick 7.
    app.world_mut()
        .unwrap()
        .get_mut::<AnimationGraphPlayer>(entity)
        .unwrap()
        .inertialize_state("root", "hold_a", 0.15)
        .unwrap();
    app.update_with_delta(STEP).unwrap();

    // Switch back to EVERY_TICK and verify smooth forward overshoot (4 m/s velocity preserved,
    // not wiped to zero by an inactive pre-cut flush) without any ~100/dt explosion.
    app.world_mut()
        .unwrap()
        .get_mut::<AnimationGraphPlayer>(entity)
        .unwrap()
        .set_update_cadence(AnimationUpdateCadence::EVERY_TICK);
    let mut peak_overshoot = 0.0_f32;
    for _ in 0..16 {
        let x = app.world().get::<Transform>(entity).unwrap().translation.x;
        peak_overshoot = peak_overshoot.max(x - hold_x);
        assert!(
            x < hold_x + 1.0 && x >= hold_x - 1e-3,
            "unexpected overshoot/explosion on first cut: x={x}"
        );
        app.update_with_delta(STEP).unwrap();
    }
    assert!(
        peak_overshoot > 0.08 && peak_overshoot < 0.5,
        "expected smooth forward overshoot from 4 m/s outgoing velocity, got {peak_overshoot}"
    );

    // Exercise active-spring skipped tick + pre-cut flush at x = 100.7 (origins = 100.0):
    // must keep prev_output in absolute coordinates so no ~100/dt phantom velocity fires.
    app.world_mut()
        .unwrap()
        .get_mut::<AnimationGraphPlayer>(entity)
        .unwrap()
        .set_update_cadence(AnimationUpdateCadence::every(4));
    while app
        .world()
        .get::<AnimationGraphPlayer>(entity)
        .unwrap()
        .uro_tick()
        .is_multiple_of(4)
    {
        app.update_with_delta(STEP).unwrap();
    }
    let before_skip = app
        .world()
        .get::<AnimationGraphPlayer>(entity)
        .unwrap()
        .uro_skipped_pose_evals();
    app.update_with_delta(STEP).unwrap();
    assert_eq!(
        app.world()
            .get::<AnimationGraphPlayer>(entity)
            .unwrap()
            .uro_skipped_pose_evals(),
        before_skip + 1
    );
    app.world_mut()
        .unwrap()
        .get_mut::<AnimationGraphPlayer>(entity)
        .unwrap()
        .inertialize_state("root", "hold_b", 0.15)
        .unwrap();
    app.update_with_delta(STEP).unwrap();

    // Let settle completely, then perform another cut to hold_a: must remain tight at hold_x
    // with zero ~100/dt velocity explosion!
    app.world_mut()
        .unwrap()
        .get_mut::<AnimationGraphPlayer>(entity)
        .unwrap()
        .set_update_cadence(AnimationUpdateCadence::EVERY_TICK);
    for _ in 0..80 {
        let x = app.world().get::<Transform>(entity).unwrap().translation.x;
        assert!(
            (x - hold_x).abs() < 1.0,
            "phantom ~100/dt velocity explosion after active URO cut: x={x}"
        );
        app.update_with_delta(STEP).unwrap();
    }
    assert!(
        !app.world()
            .get::<AnimationGraphPlayer>(entity)
            .unwrap()
            .is_inertializing()
    );
    app.world_mut()
        .unwrap()
        .get_mut::<AnimationGraphPlayer>(entity)
        .unwrap()
        .inertialize_state("root", "hold_a", 0.15)
        .unwrap();
    for _ in 0..10 {
        app.update_with_delta(STEP).unwrap();
        let x = app.world().get::<Transform>(entity).unwrap().translation.x;
        assert!(
            (x - hold_x).abs() < 1e-2,
            "second cut after settling must stay at {hold_x}, got {x}"
        );
    }
}

#[test]
fn o20_9a1_active_spring_uro_skip_tracks_true_velocity_not_inflated() {
    let run_scenario = |use_uro: bool| -> f32 {
        let mut app = build_app();
        let world = app.world_mut().unwrap();
        // Clip A: 4 m/s starting at x = 0.0 -> 4.0 over 1.0s.
        let clip_a = add_asset(
            world,
            linear_vec3_clip(
                Duration::from_secs(1),
                PropertyPlaybackMode::Once,
                Vec3::ZERO,
                Vec3::new(4.0, 0.0, 0.0),
            ),
        )
        .unwrap();
        // Clip A2: 4 m/s starting at x = 0.3 -> 4.3 over 1.0s (offset jump activates spring).
        let clip_a2 = add_asset(
            world,
            linear_vec3_clip(
                Duration::from_secs(1),
                PropertyPlaybackMode::Once,
                Vec3::new(0.3, 0.0, 0.0),
                Vec3::new(4.3, 0.0, 0.0),
            ),
        )
        .unwrap();
        // At tick 9 (5 ticks on clip_a2 = 0.125s), x = 0.3 + 4.0 * 0.125 = 0.8.
        let hold_x = 0.8_f32;
        let hold = add_asset(
            world,
            linear_vec3_clip(
                Duration::from_secs(2),
                PropertyPlaybackMode::Loop,
                Vec3::new(hold_x, 0.0, 0.0),
                Vec3::new(hold_x, 0.0, 0.0),
            ),
        )
        .unwrap();

        let graph = add_asset(
            world,
            AnimationGraph::new(
                AnimationNode::StateMachine(StateMachineNode {
                    initial: 0,
                    states: vec![
                        AnimationState::new("a", ClipNode::new(clip_a).into()),
                        AnimationState::new("a2", ClipNode::new(clip_a2).into()),
                        AnimationState::new("hold", ClipNode::new(hold).into()),
                    ],
                    aliases: Vec::new(),
                    transitions: Vec::new(),
                }),
                [],
            )
            .unwrap(),
        )
        .unwrap();

        let mut player = AnimationGraphPlayer::new(graph);
        player.clock = SimClock::Virtual;
        player
            .set_transition_blend_mode(TransitionBlendMode::Inertialize {
                halflife_secs: 0.15,
            })
            .unwrap();
        let entity = world.spawn((Transform::IDENTITY, player)).id();

        // 4 ticks on clip_a (uro_tick 0..4).
        for _ in 0..4 {
            app.update_with_delta(STEP).unwrap();
        }
        // Tick 5 (uro_tick = 4): cut to clip_a2 with short halflife so the spring is active
        // entering the every(4) window and settles onto tick 9 (uro_tick = 8).
        app.world_mut()
            .unwrap()
            .get_mut::<AnimationGraphPlayer>(entity)
            .unwrap()
            .inertialize_state("root", "a2", 0.008)
            .unwrap();
        app.update_with_delta(STEP).unwrap();
        assert!(
            app.world()
                .get::<AnimationGraphPlayer>(entity)
                .unwrap()
                .is_inertializing()
        );

        if use_uro {
            app.world_mut()
                .unwrap()
                .get_mut::<AnimationGraphPlayer>(entity)
                .unwrap()
                .set_update_cadence(AnimationUpdateCadence::every(4));
        }

        // Ticks 6, 7, 8 (uro_tick 5, 6, 7 -> 3 skipped ticks under every(4)) + tick 9 (uro_tick 8, evaluated).
        for _ in 0..4 {
            app.update_with_delta(STEP).unwrap();
        }
        if use_uro {
            assert_eq!(
                app.world()
                    .get::<AnimationGraphPlayer>(entity)
                    .unwrap()
                    .uro_skipped_pose_evals(),
                3
            );
            app.world_mut()
                .unwrap()
                .get_mut::<AnimationGraphPlayer>(entity)
                .unwrap()
                .set_update_cadence(AnimationUpdateCadence::EVERY_TICK);
        }

        // Cut to stationary hold clip at x = 0.9 and measure peak overshoot.
        app.world_mut()
            .unwrap()
            .get_mut::<AnimationGraphPlayer>(entity)
            .unwrap()
            .inertialize_state("root", "hold", 0.15)
            .unwrap();
        let mut peak = 0.0_f32;
        for _ in 0..20 {
            app.update_with_delta(STEP).unwrap();
            let x = app.world().get::<Transform>(entity).unwrap().translation.x;
            peak = peak.max(x - hold_x);
        }
        peak
    };

    let ref_overshoot = run_scenario(false);
    let uro_overshoot = run_scenario(true);
    assert!(
        ref_overshoot > 0.08 && ref_overshoot < 0.5,
        "unexpected reference 1x overshoot: {ref_overshoot}"
    );
    assert!(
        (uro_overshoot - ref_overshoot).abs() < 0.06,
        "URO active-spring overshoot ({uro_overshoot}) must match 1x reference ({ref_overshoot}), not 4x inflated"
    );
}

#[test]
fn o20_9a1_property_pose_entity_set_change_preserves_active_decay_and_velocity() {
    let mut app = build_app();
    let world = app.world_mut().unwrap();

    let id1: EntityUuid = "00000000-0000-4000-8000-000000000901".parse().unwrap();
    let id2: EntityUuid = "00000000-0000-4000-8000-000000000902".parse().unwrap();
    let id3: EntityUuid = "00000000-0000-4000-8000-000000000903".parse().unwrap();
    let e1 = world.spawn(Transform::IDENTITY).id();
    let e2 = world.spawn(Transform::IDENTITY).id();
    let e3 = world.spawn(Transform::IDENTITY).id();

    let track_x = |target: Option<EntityUuid>, start: f32, end: f32, dur: Duration| {
        PropertyTrack::new(
            target,
            ComponentTypeId::new(Transform::COMPONENT_ID),
            "translation".parse().unwrap(),
            vec![
                PropertyKeyframe::new(
                    Duration::ZERO,
                    KeyframeValue::Vec3(Vec3::new(start, 0.0, 0.0)),
                    Easing::Linear,
                ),
                PropertyKeyframe::new(
                    dur,
                    KeyframeValue::Vec3(Vec3::new(end, 0.0, 0.0)),
                    Easing::Linear,
                ),
            ],
        )
        .unwrap()
    };

    let dur = Duration::from_secs(1);
    // State 0: [E1] at x = 0.0
    let s0 = add_asset(
        world,
        PropertyAnimationClip::new(
            dur,
            PropertyPlaybackMode::Loop,
            vec![track_x(Some(id1), 0.0, 0.0, dur)],
            Vec::new(),
        )
        .unwrap(),
    )
    .unwrap();
    // State 1: [E1] jumps to x = 10.0 (slow inertialize decay from 0 -> 10)
    let s1 = add_asset(
        world,
        PropertyAnimationClip::new(
            dur,
            PropertyPlaybackMode::Loop,
            vec![track_x(Some(id1), 10.0, 10.0, dur)],
            Vec::new(),
        )
        .unwrap(),
    )
    .unwrap();
    // State 2: [E1, E3] where E1 moves at 4 m/s starting from x = 10.0, E3 at x = 5.0
    let s2 = add_asset(
        world,
        PropertyAnimationClip::new(
            dur,
            PropertyPlaybackMode::Loop,
            vec![
                track_x(Some(id1), 10.0, 14.0, dur),
                track_x(Some(id3), 5.0, 5.0, dur),
            ],
            Vec::new(),
        )
        .unwrap(),
    )
    .unwrap();
    // State 3: [E1, E2] stationary at x = 10.6 (used for C1 velocity preservation across cut [E1,E3]->[E1,E2])
    let s3 = add_asset(
        world,
        PropertyAnimationClip::new(
            dur,
            PropertyPlaybackMode::Loop,
            vec![
                track_x(Some(id1), 10.6, 10.6, dur),
                track_x(Some(id2), 2.0, 2.0, dur),
            ],
            Vec::new(),
        )
        .unwrap(),
    )
    .unwrap();
    // Overlay layer driving [E2] when "add_e2" > 0
    let overlay_e2 = add_asset(
        world,
        PropertyAnimationClip::new(
            dur,
            PropertyPlaybackMode::Loop,
            vec![track_x(Some(id2), 3.0, 3.0, dur)],
            Vec::new(),
        )
        .unwrap(),
    )
    .unwrap();

    let machine = AnimationNode::StateMachine(StateMachineNode {
        initial: 0,
        states: vec![
            AnimationState::new("s0", ClipNode::new(s0).into()),
            AnimationState::new("s1", ClipNode::new(s1).into()),
            AnimationState::new("s2", ClipNode::new(s2).into()),
            AnimationState::new("s3", ClipNode::new(s3).into()),
        ],
        aliases: Vec::new(),
        transitions: Vec::new(),
    });
    let root = AnimationNode::AddLayer(AddLayerNode {
        base: Box::new(machine),
        layer: Box::new(ClipNode::new(overlay_e2).into()),
        mask: None,
        mode: LayerMode::Override,
        weight: LayerWeight::Parameter("add_e2".into()),
    });
    let graph = add_asset(
        world,
        AnimationGraph::new(root, [AnimParameter::new("add_e2", AnimParam::Float(0.0))]).unwrap(),
    )
    .unwrap();

    let mut player = AnimationGraphPlayer::new(graph);
    player.clock = SimClock::Virtual;
    player
        .set_transition_blend_mode(TransitionBlendMode::Inertialize { halflife_secs: 0.2 })
        .unwrap();
    let owner = world
        .spawn((
            player,
            AnimationTargetEntities::new([(id1, e1), (id2, e2), (id3, e3)].into()),
        ))
        .id();

    // Part A: [E1] at 0 -> cut to s1 (target 10.0) -> on tick 2 add [E2] without a cut.
    // E1 must NOT snap to 10.0; it must continue decaying smoothly from tick 1's position.
    app.update_with_delta(STEP).unwrap();
    assert!((app.world().get::<Transform>(e1).unwrap().translation.x).abs() < 1e-4);

    app.world_mut()
        .unwrap()
        .get_mut::<AnimationGraphPlayer>(owner)
        .unwrap()
        .inertialize_state("root", "s1", 0.2)
        .unwrap();
    app.update_with_delta(STEP).unwrap();
    let e1_tick1 = app.world().get::<Transform>(e1).unwrap().translation.x;
    assert!(
        e1_tick1 < 4.0,
        "after 1 tick of 0.2s halflife cut 0->10, E1 should be mid-decay, got {e1_tick1}"
    );

    // Enable overlay layer adding E2 (entity set changes [E1] -> [E1, E2] with cut_halflife == None).
    app.world_mut()
        .unwrap()
        .get_mut::<AnimationGraphPlayer>(owner)
        .unwrap()
        .set_parameter("add_e2", AnimParam::Float(1.0))
        .unwrap();
    app.update_with_delta(STEP).unwrap();
    let e1_tick2 = app.world().get::<Transform>(e1).unwrap().translation.x;
    assert!(
        e1_tick2 > e1_tick1 && e1_tick2 < 6.0,
        "adding E2 mid-decay must NOT snap E1 to 10.0 (tick1={e1_tick1}, tick2={e1_tick2})"
    );
    assert!(
        app.world()
            .get::<AnimationGraphPlayer>(owner)
            .unwrap()
            .is_inertializing()
    );

    // Part B: let s1 settle at x = 10.0, enter s2 ([E1, E3], E1 moving at 4 m/s from 10.0 -> 10.6),
    // then cut to s3 ([E1, E2] stationary at current x = 10.6): E1 changes entity-set membership
    // alongside E3->E2 AND must preserve its 4 m/s C1 outgoing velocity (smooth forward overshoot).
    app.world_mut()
        .unwrap()
        .get_mut::<AnimationGraphPlayer>(owner)
        .unwrap()
        .set_parameter("add_e2", AnimParam::Float(0.0))
        .unwrap();
    for _ in 0..160 {
        app.update_with_delta(STEP).unwrap();
    }
    assert!(
        !app.world()
            .get::<AnimationGraphPlayer>(owner)
            .unwrap()
            .is_inertializing()
    );
    assert!((app.world().get::<Transform>(e1).unwrap().translation.x - 10.0).abs() < 1e-2);

    app.world_mut()
        .unwrap()
        .get_mut::<AnimationGraphPlayer>(owner)
        .unwrap()
        .travel_state("root", "s2")
        .unwrap();
    // Advance 6 ticks (0.150s -> E1 moves 10.0 -> 10.6 at 4 m/s in [E1, E3]).
    for _ in 0..6 {
        app.update_with_delta(STEP).unwrap();
    }
    let e1_before_cut = app.world().get::<Transform>(e1).unwrap().translation.x;
    assert!((e1_before_cut - 10.6).abs() < 0.05, "got {e1_before_cut}");
    app.world_mut()
        .unwrap()
        .get_mut::<AnimationGraphPlayer>(owner)
        .unwrap()
        .inertialize_state("root", "s3", 0.15)
        .unwrap();
    let mut peak_overshoot = 0.0_f32;
    for _ in 0..16 {
        app.update_with_delta(STEP).unwrap();
        let x = app.world().get::<Transform>(e1).unwrap().translation.x;
        peak_overshoot = peak_overshoot.max(x - 10.6);
    }
    assert!(
        peak_overshoot > 0.08 && peak_overshoot < 0.5,
        "cut [E1, E3] -> [E1, E2] must preserve E1's 4 m/s C1 outgoing velocity, got overshoot {peak_overshoot}"
    );
}

#[test]
fn o20_9a3_static_completed_skeletal_clip_does_not_bump_skin_pose_buffer_change_tick() {
    use nara_ecs::DetectChanges;

    let mut app = build_app();
    let world = app.world_mut().unwrap();

    // 2-frame non-looping clip at 40 Hz (duration = 25ms): finishes on tick 1.
    let frames = vec![
        vec![prepose::Transform::new(
            Vec3::ZERO,
            Quat::IDENTITY,
            Vec3::ONE,
        )],
        vec![prepose::Transform::new(
            Vec3::new(1.0, 2.0, 0.0),
            Quat::from_rotation_y(0.5),
            Vec3::ONE,
        )],
    ];
    let clip = add_asset(
        world,
        SkeletalClipAsset::from_bytes(build_pclip_bytes(&frames, 40, false, None, None, &[]))
            .unwrap(),
    )
    .unwrap();
    let graph = add_asset(
        world,
        AnimationGraph::new_skeletal(ClipNode::skeletal(clip).into(), []).unwrap(),
    )
    .unwrap();
    let skeleton =
        Arc::new(SkeletonAsset::new(vec![joint("root", None, Transform::IDENTITY)]).unwrap());
    let root_joint = world.spawn(Transform::IDENTITY).id();
    let skin = MeshSkin3d::new(skeleton, vec![root_joint]).unwrap();
    let buffer = SkinPoseBuffer3d::from_skin(&skin).unwrap();

    let entity = world
        .spawn((
            Transform::IDENTITY,
            skin,
            buffer,
            AnimationGraphPlayer::new(graph),
        ))
        .id();

    // Tick 1 reaches end of Once clip and writes final pose into SkinPoseBuffer3d.
    app.step_fixed_simulation(STEP).unwrap();
    let settled_tick = app
        .world()
        .entity(entity)
        .get_ref::<SkinPoseBuffer3d>()
        .unwrap()
        .last_changed();
    assert!(
        (app.world()
            .get::<SkinPoseBuffer3d>(entity)
            .unwrap()
            .pose()
            .locals()[0]
            .translation
            - Vec3::new(1.0, 2.0, 0.0))
        .length()
            < 1e-4
    );

    // Stepping additional ticks on the completed Once clip must NOT bump SkinPoseBuffer3d change tick!
    for _ in 0..5 {
        app.step_fixed_simulation(STEP).unwrap();
        let tick = app
            .world()
            .entity(entity)
            .get_ref::<SkinPoseBuffer3d>()
            .unwrap()
            .last_changed();
        assert_eq!(
            tick, settled_tick,
            "completed Once clip must not spuriously mark Changed<SkinPoseBuffer3d>"
        );
    }
}

#[test]
fn o20_9fix_property_spring_entity_set_rebuild_after_uro_skip_does_not_inflate_velocity() {
    let dt = Duration::from_millis(10); // 0.01s
    let id1: EntityUuid = "00000000-0000-4000-8000-000000000911".parse().unwrap();
    let id2: EntityUuid = "00000000-0000-4000-8000-000000000912".parse().unwrap();

    let track_x = |target: Option<EntityUuid>, start: f32, end: f32, dur: Duration| {
        PropertyTrack::new(
            target,
            ComponentTypeId::new(Transform::COMPONENT_ID),
            "translation".parse().unwrap(),
            vec![
                PropertyKeyframe::new(
                    Duration::ZERO,
                    KeyframeValue::Vec3(Vec3::new(start, 0.0, 0.0)),
                    Easing::Linear,
                ),
                PropertyKeyframe::new(
                    dur,
                    KeyframeValue::Vec3(Vec3::new(end, 0.0, 0.0)),
                    Easing::Linear,
                ),
            ],
        )
        .unwrap()
    };

    let build_scenario =
        |halflife_secs: f32, use_uro_and_entity_change: bool| -> (App, Entity, Entity) {
            let mut app = build_app();
            let world = app.world_mut().unwrap();
            let e1 = world.spawn(Transform::IDENTITY).id();
            let e2 = world.spawn(Transform::IDENTITY).id();
            let dur = Duration::from_secs(2);
            // Clip A: stationary at x = 0.0.
            let clip_a = add_asset(
                world,
                PropertyAnimationClip::new(
                    dur,
                    PropertyPlaybackMode::Loop,
                    vec![track_x(Some(id1), 0.0, 0.0, dur)],
                    Vec::new(),
                )
                .unwrap(),
            )
            .unwrap();
            // Clip B: starts at x = 0.5 and moves at +10 m/s (0.5 -> 20.5 over 2.0s).
            let clip_b = add_asset(
                world,
                PropertyAnimationClip::new(
                    dur,
                    PropertyPlaybackMode::Once,
                    vec![track_x(Some(id1), 0.5, 20.5, dur)],
                    Vec::new(),
                )
                .unwrap(),
            )
            .unwrap();
            // Clip Hold: stationary at x = 1.6 (Clip B at t = 0.11s -> 0.5 + 10 * 0.11 = 1.6).
            let clip_hold = add_asset(
                world,
                PropertyAnimationClip::new(
                    dur,
                    PropertyPlaybackMode::Loop,
                    vec![track_x(Some(id1), 1.6, 1.6, dur)],
                    Vec::new(),
                )
                .unwrap(),
            )
            .unwrap();
            // Overlay clip driving E2 to trigger [E1] -> [E1, E2] entity-set rebuild.
            let overlay_e2 = add_asset(
                world,
                PropertyAnimationClip::new(
                    dur,
                    PropertyPlaybackMode::Loop,
                    vec![track_x(Some(id2), 2.0, 2.0, dur)],
                    Vec::new(),
                )
                .unwrap(),
            )
            .unwrap();

            let machine = AnimationNode::StateMachine(StateMachineNode {
                initial: 0,
                states: vec![
                    AnimationState::new("a", ClipNode::new(clip_a).into()),
                    AnimationState::new("b", ClipNode::new(clip_b).into()),
                    AnimationState::new("hold", ClipNode::new(clip_hold).into()),
                ],
                aliases: Vec::new(),
                transitions: Vec::new(),
            });
            let root = AnimationNode::AddLayer(AddLayerNode {
                base: Box::new(machine),
                layer: Box::new(ClipNode::new(overlay_e2).into()),
                mask: None,
                mode: LayerMode::Override,
                weight: LayerWeight::Parameter("add_e2".into()),
            });
            let graph = add_asset(
                world,
                AnimationGraph::new(root, [AnimParameter::new("add_e2", AnimParam::Float(0.0))])
                    .unwrap(),
            )
            .unwrap();

            let mut player = AnimationGraphPlayer::new(graph);
            player.clock = SimClock::Virtual;
            player
                .set_transition_blend_mode(TransitionBlendMode::Inertialize { halflife_secs })
                .unwrap();
            let owner = world
                .spawn((
                    player,
                    AnimationTargetEntities::new([(id1, e1), (id2, e2)].into()),
                ))
                .id();

            // Warm up on Clip A for 10 ticks (uro_tick = 10) so the cut tick evaluates at
            // uro_tick = 10 (leaving uro_tick = 11), and `every(10)` then skips uro_tick 11..=19
            // (9 skipped ticks = 0.09s) before evaluating uro_tick = 20!
            for _ in 0..10 {
                app.update_with_delta(dt).unwrap();
            }
            // Cut to Clip B (active property spring begins at t = 0.01s on Clip B).
            app.world_mut()
                .unwrap()
                .get_mut::<AnimationGraphPlayer>(owner)
                .unwrap()
                .inertialize_state("root", "b", halflife_secs)
                .unwrap();
            app.update_with_delta(dt).unwrap();
            assert!(
                app.world()
                    .get::<AnimationGraphPlayer>(owner)
                    .unwrap()
                    .is_inertializing()
            );
            assert_eq!(
                app.world()
                    .get::<AnimationGraphPlayer>(owner)
                    .unwrap()
                    .uro_tick(),
                11
            );

            if use_uro_and_entity_change {
                app.world_mut()
                    .unwrap()
                    .get_mut::<AnimationGraphPlayer>(owner)
                    .unwrap()
                    .set_update_cadence(AnimationUpdateCadence::every(10));
            }
            // 9 skipped ticks under every(10) (uro_tick 11..=19 -> 0.09s elapsed on Clip B).
            for _ in 0..9 {
                app.update_with_delta(dt).unwrap();
            }
            if use_uro_and_entity_change {
                assert_eq!(
                    app.world()
                        .get::<AnimationGraphPlayer>(owner)
                        .unwrap()
                        .uro_skipped_pose_evals(),
                    9
                );
                // Trigger entity-set change [E1] -> [E1, E2] right on the resumed tick (t = 0.11s).
                app.world_mut()
                    .unwrap()
                    .get_mut::<AnimationGraphPlayer>(owner)
                    .unwrap()
                    .set_parameter("add_e2", AnimParam::Float(1.0))
                    .unwrap();
                app.world_mut()
                    .unwrap()
                    .get_mut::<AnimationGraphPlayer>(owner)
                    .unwrap()
                    .set_update_cadence(AnimationUpdateCadence::EVERY_TICK);
            }
            // Evaluated resumed tick (dt = 0.01s, total gap = 0.10s -> Clip B moved +1.0m at +10 m/s).
            app.update_with_delta(dt).unwrap();
            (app, owner, e1)
        };

    // Case A: spring remains ACTIVE across the 9 URO skipped ticks (`halflife = 0.2s`).
    // Without the fix, dividing the 0.10s (+1.0m) gap by dt=0.01s injects a -100 m/s velocity
    // impulse that shoots E1 wildly negative!
    let (mut ref_app, _, ref_e1) = build_scenario(0.2, false);
    let (mut uro_app, _, uro_e1) = build_scenario(0.2, true);
    for tick in 0..25 {
        let ref_x = ref_app
            .world()
            .get::<Transform>(ref_e1)
            .unwrap()
            .translation
            .x;
        let uro_x = uro_app
            .world()
            .get::<Transform>(uro_e1)
            .unwrap()
            .translation
            .x;
        assert!(
            uro_x > 0.0 && (uro_x - ref_x).abs() < 0.35,
            "tick {tick}: active-spring URO + entity-set rebuild spiked! uro_x={uro_x}, ref_x={ref_x}"
        );
        ref_app.update_with_delta(dt).unwrap();
        uro_app.update_with_delta(dt).unwrap();
    }

    // Case B: spring SETTLES TO INACTIVE during the 9 URO skipped ticks (`halflife = 0.004s`).
    // Immediately cutting to stationary Clip Hold at x = 1.6 tests the captured outgoing velocity:
    // +10 m/s overshoots gently (~0.35m), whereas a +100 m/s spike overshoots by >3.0m!
    let measure_settled_cut_overshoot = |use_uro: bool| -> f32 {
        let (mut app, owner, e1) = build_scenario(0.004, use_uro);
        assert!(
            !app.world()
                .get::<AnimationGraphPlayer>(owner)
                .unwrap()
                .is_inertializing(),
            "short-halflife spring should have settled during the 9 skipped ticks"
        );
        app.world_mut()
            .unwrap()
            .get_mut::<AnimationGraphPlayer>(owner)
            .unwrap()
            .inertialize_state("root", "hold", 0.1)
            .unwrap();
        let mut peak = 0.0_f32;
        for _ in 0..30 {
            app.update_with_delta(dt).unwrap();
            let x = app.world().get::<Transform>(e1).unwrap().translation.x;
            peak = peak.max(x - 1.6);
        }
        peak
    };
    let ref_peak = measure_settled_cut_overshoot(false);
    let uro_peak = measure_settled_cut_overshoot(true);
    assert!(
        ref_peak > 0.1 && ref_peak < 1.0,
        "unexpected reference 10 m/s overshoot: {ref_peak}"
    );
    assert!(
        (uro_peak - ref_peak).abs() < 0.15,
        "settled-during-flush URO + entity-set rebuild inflated velocity! uro_peak={uro_peak}, ref_peak={ref_peak}"
    );
}

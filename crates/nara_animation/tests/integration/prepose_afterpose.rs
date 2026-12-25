use std::{collections::BTreeSet, f32::consts::FRAC_PI_2, sync::Arc, time::Duration};

use nara_animation::{
    AnimationPlugin, AnimationRetarget3d, AnimationRetargetClock, AnimationRetargetMap,
    AnimationRetargetPlugin, BoneRetargetRule, BoneSocket, BoneSocketTarget, BulkChunkAsset,
    DEFAULT_LOD_FAST_LANE_BONES, Easing, FabrikIk3d, HitReaction3d, HumanoidBone, KeyframeValue,
    LookAtIk3d, MeshSkin3d, MotionWarp3d, MountedChunkProvider, NodeConstraint3d,
    PoseDatabaseAsset, PoseEntity3d, PosePostProcessPlugin, PropertyAnimationClip,
    PropertyKeyframe, PropertyPlaybackMode, PropertyTrack, SimClock, SkeletalAnimationClip,
    SkeletalClipAsset, SkeletalLodFastLane, SkinPoseBuffer3d, SpringBone3d, SpringCollider3d,
    TwoBoneIk3d,
    graph::{
        AnimNotifyStateEvent, AnimNotifyStatePhase, AnimNotifyStateWindow, AnimParam,
        AnimParameter, AnimationGraph, AnimationGraphPlayer, AnimationNode, AnimationState,
        AnimationUpdateCadence, Blend1DNode, BlendTimeSync, ClipNode, RootMotion3d,
        RootMotionDelta, StateMachineNode, SyncGroupRole, TransitionBlendMode,
    },
};
use nara_app::{App, FixedBytes, FixedEventLog, FixedMessage};
use nara_asset::{
    AssetPlugin, add_asset,
    model::{SkeletonAsset, SkeletonJoint},
};
use nara_core::{Affine3A, Mat4, Quat, Vec3};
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

    // Separate SpringBone3d specifically testing VRM 1.0 InsideCapsule collider.
    let cap_root = world
        .spawn(Transform::from_translation(Vec3::new(5.0, 2.0, 0.0)))
        .id();
    let cap_tip = world
        .spawn((
            Transform::from_translation(Vec3::new(0.0, -0.5, 0.0)),
            ChildOf(cap_root),
        ))
        .id();
    let inside_capsule = world
        .spawn((
            Transform::from_translation(Vec3::new(5.0, 1.8, 0.0)),
            SpringCollider3d::InsideCapsule {
                start: Vec3::new(0.0, -0.2, 0.0),
                end: Vec3::new(0.0, 0.2, 0.0),
                radius: 0.5,
            },
        ))
        .id();
    let mut cap_spring = SpringBone3d::new([cap_root, cap_tip]);
    cap_spring.gravity = Vec3::new(20.0, -10.0, 0.0);
    cap_spring.stiffness = 0.05;
    cap_spring.colliders = vec![PoseEntity3d::from(inside_capsule)];
    world.spawn(cap_spring);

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
    // Verify InsideCapsule kept cap_tip within capsule radius 0.5 around x=5.0
    let cap_pos = world.get::<GlobalTransform>(cap_tip).unwrap().translation();
    assert!(
        (cap_pos.x - 5.0).abs() <= 0.55,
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
    let skin = MeshSkin3d::new(skel, vec![j0, j1, j2, j3]).unwrap();

    // Mark ONLY joint 2 (hand_socket) for selective ECS Transform sync.
    let mut buf = SkinPoseBuffer3d::from_skin(&skin)
        .unwrap()
        .with_ecs_sync_palette_joints([2]);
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
        prepose::ClipBindingRef::Identity { joint_count: 4 },
    )
    .unwrap();
    buf.sync_selected_ecs_transforms(&skin, world);

    // Joint 2 synced; joints 0, 1, 3 left untouched at rest!
    assert!(
        world
            .get::<Transform>(j2)
            .unwrap()
            .orientation()
            .angle_between(Quat::from_rotation_x(0.5))
            < 1e-4
    );
    assert_eq!(*world.get::<Transform>(j0).unwrap(), Transform::IDENTITY);
    assert_eq!(
        *world.get::<Transform>(j1).unwrap(),
        Transform::from_translation(Vec3::Y)
    );
    assert_eq!(
        *world.get::<Transform>(j3).unwrap(),
        Transform::from_translation(Vec3::Y)
    );

    // Fast-path palette from flat afterpose::Pose matches ECS palette when all joints are synced.
    let mut fast_palette = Vec::new();
    assert!(skin.write_palette_from_afterpose(
        buf.pose_mut(),
        Affine3A::IDENTITY,
        &mut fast_palette
    ));
    let full_sync_buf = buf.clone().with_ecs_sync_palette_joints([0, 1, 2, 3]);
    full_sync_buf.sync_selected_ecs_transforms(&skin, world);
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
    // Offscreen character never mutated its SkinPoseBuffer3d from rest (y == 0.0).
    assert_eq!(
        world
            .get::<SkinPoseBuffer3d>(offscreen)
            .unwrap()
            .pose()
            .local(afterpose::BoneId(0))
            .translation,
        Vec3::ZERO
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
        .get::<SkinPoseBuffer3d>(host)
        .unwrap()
        .pose()
        .local(afterpose::BoneId(0))
        .translation
        .x;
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
    let px1 = app
        .world()
        .get::<Transform>(prop_ent)
        .unwrap()
        .translation
        .x;
    assert!(
        px1 > 0.05 && px1 < 5.0,
        "NPAN single-cut inertializer should bridge smoothly: px1={px1}"
    );
}

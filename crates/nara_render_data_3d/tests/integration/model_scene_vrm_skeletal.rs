use std::{
    collections::BTreeMap,
    f32::consts::FRAC_PI_2,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

use nara_animation::{
    MeshSkin3d, ModelInstance3d, PoseDatabaseAsset, SkeletalClipAsset, SkinPoseBuffer3d,
};
use nara_app::App;
use nara_asset::{
    AssetAppExt, AssetPlugin, AssetProductRef, AssetServer, Assets, NpakEntryKind,
    RuntimeAssetSource,
    cooked::{NpakArchive, NpakCompression, NpakInput, encode_npak},
    image::{ImageAsset, ImageAssetLoader, ImageColorSpace, ImageExtent, ImageFormat},
    model::{
        CharacterExpression, CharacterExpressions, CharacterRigAsset, CharacterRigSpecVersion,
        CharacterSkeletonBone, ExpressionMorphTargetBind, LookAtKind, LookAtRig, MToonDescriptor,
        MToonOutlineWidthMode, Material3dAsset, Material3dDescriptor, MeshAsset, MeshAttributes,
        ModelAsset, ModelClipKind, ModelNode, ModelPrimitive, ModelSkin, ModelTypedClip,
        ShadingModel3d, SkeletonAsset, SkeletonJoint, SpringBoneRig, SpringChain, SpringJoint,
        TextureBinding3d, VertexSkin,
    },
};
use nara_core::{Affine3A, AssetId, Color, EntityUuid, LinearRgb, Mat4, Quat, Vec3};
use nara_ecs::{Entity, World};
use nara_render_data_3d::{
    Mesh3d, StandardMaterial,
    model_scene::{
        ModelAnimations, ModelReimportDiff, ModelScene3d, ModelScene3dPlugin, ModelSceneError,
        ModelSceneFailure, ModelSceneReadiness, ProductChange,
    },
    prelude::{ModelCharacterRig3d, ModelSkeletalClips3d, ModelTypedClipHandle},
};
use nara_scene::{
    components::MeshColliderMode,
    spatial::{SpatialPlugin, Transform},
};

const SOURCE_ID: &str = "0193f601-2200-7000-8000-000000000001";
const AVATAR_NODE: &str = "0193f601-2200-7000-8000-000000000010";
const HIPS_NODE: &str = "0193f601-2200-7000-8000-000000000011";
const SPINE_NODE: &str = "0193f601-2200-7000-8000-000000000012";

const CRC32C_NIBBLE: [u32; 16] = {
    let mut table = [0_u32; 16];
    let mut i = 0;
    while i < 16 {
        let mut crc = i as u32;
        let mut j = 0;
        while j < 4 {
            crc = if (crc & 1) != 0 {
                (crc >> 1) ^ 0x82F6_3B78
            } else {
                crc >> 1
            };
            j += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

fn crc32c_bytes(bytes: impl Iterator<Item = u8>) -> u32 {
    let mut crc = 0xFFFF_FFFF_u32;
    for byte in bytes {
        crc ^= u32::from(byte);
        crc = (crc >> 4) ^ CRC32C_NIBBLE[(crc & 0x0F) as usize];
        crc = (crc >> 4) ^ CRC32C_NIBBLE[(crc & 0x0F) as usize];
    }
    !crc
}

fn compute_container_hash(bytes: &[u8]) -> u32 {
    crc32c_bytes(
        bytes
            .iter()
            .enumerate()
            .map(|(i, &b)| if (60..64).contains(&i) { 0 } else { b }),
    )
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

/// Builds a spec-valid single-segment `PCLIP` v0.1 binary payload using raw `f32` rotation/translation.
fn build_pclip_bytes(
    frames: &[Vec<(Vec3, Quat)>],
    fps: u32,
    looping: bool,
    resident_mask_override: Option<u32>,
) -> Vec<u8> {
    const PCLIP_MAGIC: u32 = 0x504C_4350;
    const COMMON_HEADER_WORDS: usize = 16;
    const SECTION_COUNT: usize = 8;
    const FRONT_MATTER_WORDS: usize = COMMON_HEADER_WORDS + SECTION_COUNT * 2;
    const SEGMENT_DESC_WORDS: usize = 8;
    const SEGMENT_SHIFT_16: u8 = 4;
    const WIDTH_QUAT_F32: u8 = 30;
    const WIDTH_RAW: u8 = 31;
    const REQ_LOOP_WRAP: u32 = 1 << 0;
    const REQ_HAS_STRIPPED_FRAMES: u32 = 1 << 5;
    const OPT_ALL_STORED_SCALES_UNIT: u32 = 1 << 0;

    let logical_frames = frames.len() as u32;
    assert!((1..=16).contains(&logical_frames));
    let joint_count = frames[0].len();
    assert!(joint_count > 0);
    let full_mask = (1u32 << logical_frames) - 1;
    let resident_mask = resident_mask_override.unwrap_or(full_mask);
    let mut req_features = 0u32;
    if looping {
        req_features |= REQ_LOOP_WRAP;
    }
    if resident_mask != full_mask {
        req_features |= REQ_HAS_STRIPPED_FRAMES;
    }

    let mut words = vec![0u32; FRONT_MATTER_WORDS];
    let mut sections = [(0u32, 0u32); SECTION_COUNT];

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

    // Section [2]: Clip Ranges (raw escape hatch uses zeroed placeholders).
    let sec2_off = words.len() as u32;
    let range_words = 2 * joint_count * 4 + 2 * joint_count * 3;
    words.extend(std::iter::repeat_n(0u32, range_words));
    sections[2] = (sec2_off, range_words as u32);

    // Section [3]: Segment Directory.
    let sec3_off = words.len() as u32;
    words.extend(std::iter::repeat_n(0u32, SEGMENT_DESC_WORDS));
    sections[3] = (sec3_off, SEGMENT_DESC_WORDS as u32);

    // Section [4]: Transform Segment Payload.
    let sec4_off = words.len() as u32;
    let fmt_off = words.len() as u32;
    let mut fmt_bytes = Vec::with_capacity(joint_count * 2);
    fmt_bytes.extend(std::iter::repeat_n(WIDTH_QUAT_F32, joint_count));
    fmt_bytes.extend(std::iter::repeat_n(WIDTH_RAW, joint_count));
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
        for &(_, rot) in frame {
            for c in rot.normalize().to_array() {
                words.push(c.to_bits());
            }
        }
        for &(trans, _) in frame {
            for c in trans.to_array() {
                words.push(c.to_bits());
            }
        }
    }
    sections[4] = (sec4_off, words.len() as u32 - sec4_off);

    let s3 = sec3_off as usize;
    words[s3] = logical_frames;
    words[s3 + 1] = resident_mask;
    words[s3 + 2] = bits_per_frame;
    words[s3 + 3] = fmt_off;
    words[s3 + 4] = 0;
    words[s3 + 5] = prefix_off;
    words[s3 + 6] = anim_off;
    words[s3 + 7] = bits_per_frame * resident_mask.count_ones();

    while !words.len().is_multiple_of(4) {
        words.push(0);
    }
    let total_words = words.len() as u32;
    words[0] = PCLIP_MAGIC;
    words[1] = 1u32 << 16; // v0.1
    words[2] = total_words;
    words[3] = req_features;
    words[4] = OPT_ALL_STORED_SCALES_UNIT;
    words[5] = joint_count as u32;
    words[6] = logical_frames;
    words[7] = fps;
    words[8] = 1;
    words[9] = 1;
    words[10] = u32::from(SEGMENT_SHIFT_16);
    words[11] = 0x1234_5678;
    words[12] = 0x9ABC_DEF0;
    words[13] = (joint_count as u32) | ((joint_count as u32) << 16);

    for (i, (off, len)) in sections.into_iter().enumerate() {
        words[COMMON_HEADER_WORDS + i * 2] = off;
        words[COMMON_HEADER_WORDS + i * 2 + 1] = len;
    }

    let mut bytes = Vec::with_capacity(words.len() * 4);
    for w in words {
        bytes.extend_from_slice(&w.to_le_bytes());
    }
    let hash = compute_container_hash(&bytes);
    bytes[60..64].copy_from_slice(&hash.to_le_bytes());
    bytes
}

/// Builds a spec-valid `PDB0` streaming pose-database directory matching `hot_clip`.
fn build_pdb0_bytes(hot_clip: &SkeletalClipAsset, full_frames: &[Vec<(Vec3, Quat)>]) -> Vec<u8> {
    const WIDTH_QUAT_F32: u8 = 30;
    const WIDTH_RAW: u8 = 31;

    let logical_frames = full_frames.len() as u32;
    let joint_count = full_frames[0].len();
    let full_mask = (1u32 << logical_frames) - 1;
    let bits_per_frame = (joint_count as u32) * (128 + 96);

    let mut payload_words: Vec<u32> = Vec::new();
    payload_words.push(0); // first_global_segment
    payload_words.push(1); // record_count
    let base = 6u32;
    payload_words.push(base);
    payload_words.push((joint_count as u32) | ((joint_count as u32) << 16));
    payload_words.push(logical_frames << 18);
    payload_words.push(bits_per_frame);

    let fmt_off = payload_words.len() as u32;
    let mut fmt_bytes = Vec::with_capacity(joint_count * 2);
    fmt_bytes.extend(std::iter::repeat_n(WIDTH_QUAT_F32, joint_count));
    fmt_bytes.extend(std::iter::repeat_n(WIDTH_RAW, joint_count));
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
        for &(_, rot) in frame {
            for c in rot.normalize().to_array() {
                payload_words.push(c.to_bits());
            }
        }
        for &(trans, _) in frame {
            for c in trans.to_array() {
                payload_words.push(c.to_bits());
            }
        }
    }
    let anim_logical_bits = bits_per_frame * logical_frames;
    let payload_word_count = payload_words.len() as u32;

    let mut payload_bytes = Vec::with_capacity(payload_words.len() * 4);
    for &w in &payload_words {
        payload_bytes.extend_from_slice(&w.to_le_bytes());
    }
    let pbck_payload_hash = crc32c_bytes(payload_bytes.iter().copied());
    let pbck_total_words = (8 + payload_word_count).next_multiple_of(4);

    let mut db_words = vec![0u32; 36];
    db_words[0] = u32::from_le_bytes(*b"PDB0");
    db_words[1] = 1u32 << 16;
    db_words[2] = 36;
    db_words[4] = 1; // clips
    db_words[5] = 1; // chunks
    db_words[6] = 1; // segments
    db_words[7] = 16; // clip_table
    db_words[8] = 20; // chunk_table
    db_words[9] = 24; // segment_table
    // Clip 0
    db_words[16] = hot_clip.header().content_hash;
    db_words[17] = 0;
    db_words[18] = 1;
    // Chunk 0 (BulkTier::Medium == 1)
    db_words[20] = 0;
    db_words[21] = 1;
    db_words[22] = pbck_total_words;
    db_words[23] = pbck_payload_hash;
    // Segment 0
    db_words[24] = 0;
    db_words[25] = logical_frames;
    db_words[26] = full_mask;
    db_words[27] = bits_per_frame;
    db_words[28] = fmt_off;
    db_words[29] = 0;
    db_words[30] = prefix_off;
    db_words[31] = anim_off;
    db_words[32] = anim_logical_bits;

    let mut db_bytes = Vec::with_capacity(db_words.len() * 4);
    for w in db_words {
        db_bytes.extend_from_slice(&w.to_le_bytes());
    }
    let db_hash = compute_container_hash(&db_bytes);
    db_bytes[60..64].copy_from_slice(&db_hash.to_le_bytes());
    db_bytes
}

struct VrmFixture {
    model_ref: AssetProductRef,
    rig_ref: AssetProductRef,
    walk_ref: AssetProductRef,
    hot_ref: AssetProductRef,
    db_ref: AssetProductRef,
    shade_img_ref: AssetProductRef,
    rig: CharacterRigAsset,
    walk_bytes: Vec<u8>,
    db_bytes: Vec<u8>,
    source: RuntimeAssetSource,
}

fn build_vrm_fixture() -> VrmFixture {
    let source_id: AssetId = SOURCE_ID.parse().unwrap();
    let model_ref = AssetProductRef::primary(source_id);
    let mesh_ref = AssetProductRef::named(source_id, "mesh:body").unwrap();
    let skeleton_ref = AssetProductRef::named(source_id, "skeleton:body").unwrap();
    let material_ref = AssetProductRef::named(source_id, "material:mtoon").unwrap();
    let shade_img_ref = AssetProductRef::named(source_id, "image:shade").unwrap();
    let rig_ref = AssetProductRef::named(source_id, "character_rig:default").unwrap();
    let walk_ref = AssetProductRef::named(source_id, "skeletal_clip:name:Walk").unwrap();
    let hot_ref = AssetProductRef::named(source_id, "pose_database:hot:0").unwrap();
    let db_ref = AssetProductRef::named(source_id, "pose_database:default").unwrap();

    let avatar_id: EntityUuid = AVATAR_NODE.parse().unwrap();
    let hips_id: EntityUuid = HIPS_NODE.parse().unwrap();
    let spine_id: EntityUuid = SPINE_NODE.parse().unwrap();

    // 3-node scene with non-joint root ancestor "Avatar" (node 0) and 2 skin joints (nodes 1, 2).
    let nodes = vec![
        ModelNode {
            id: avatar_id,
            name: "Avatar".into(),
            parent: None,
            local_transform: Affine3A::from_translation(Vec3::new(0.0, 1.0, 0.0)),
            primitives: Vec::new(),
            skin: None,
            morph_weights: None,
            camera: None,
            light: None,
        },
        ModelNode {
            id: hips_id,
            name: "Hips".into(),
            parent: Some(0),
            local_transform: Affine3A::from_translation(Vec3::new(0.0, 0.5, 0.0)),
            primitives: Vec::new(),
            skin: None,
            morph_weights: None,
            camera: None,
            light: None,
        },
        ModelNode {
            id: spine_id,
            name: "Spine".into(),
            parent: Some(1),
            local_transform: Affine3A::from_translation(Vec3::new(0.0, 0.5, 0.0)),
            primitives: vec![ModelPrimitive {
                mesh: mesh_ref,
                material: Some(material_ref),
            }],
            skin: Some(ModelSkin {
                skeleton: skeleton_ref,
                joints: vec![1, 2],
            }),
            morph_weights: None,
            camera: None,
            light: None,
        },
    ];
    let model = ModelAsset::new(nodes)
        .unwrap()
        .with_character_rig(rig_ref)
        .unwrap()
        .with_typed_clips(vec![
            ModelTypedClip {
                product: walk_ref,
                kind: ModelClipKind::SkeletalClip,
            },
            ModelTypedClip {
                product: hot_ref,
                kind: ModelClipKind::SkeletalClip,
            },
            ModelTypedClip {
                product: db_ref,
                kind: ModelClipKind::PoseDatabase,
            },
        ])
        .unwrap();

    let mesh = MeshAsset::new(
        vec![Vec3::ZERO, Vec3::X, Vec3::Y],
        vec![0, 1, 2],
        MeshAttributes {
            skin: Some(vec![
                VertexSkin {
                    joints: [0, 1, 0, 0],
                    weights: [0.5, 0.5, 0.0, 0.0],
                };
                3
            ]),
            ..Default::default()
        },
    )
    .unwrap();

    let skeleton = SkeletonAsset::new(vec![
        SkeletonJoint {
            name: "Hips".into(),
            parent: None,
            local_transform: Affine3A::from_translation(Vec3::new(0.0, 0.5, 0.0)),
            inverse_bind: Affine3A::from_translation(Vec3::new(0.0, -1.5, 0.0)),
        },
        SkeletonJoint {
            name: "Spine".into(),
            parent: Some(0),
            local_transform: Affine3A::from_translation(Vec3::new(0.0, 0.5, 0.0)),
            inverse_bind: Affine3A::from_translation(Vec3::new(0.0, -2.0, 0.0)),
        },
    ])
    .unwrap();

    let shade_image = ImageAsset::new(
        ImageExtent::new(1, 1),
        ImageFormat::Rgba8,
        ImageColorSpace::Srgb,
        vec![128, 96, 160, 255],
    )
    .unwrap();

    let material = Material3dAsset::new(Material3dDescriptor {
        shading_model: ShadingModel3d::MToon,
        base_color: Color::rgb(0.95, 0.80, 0.72),
        mtoon: Some(Box::new(MToonDescriptor {
            shade_color: LinearRgb::new(0.42, 0.30, 0.48),
            shade_color_texture: Some(TextureBinding3d {
                texture: shade_img_ref.into(),
                sampler: Default::default(),
                uv_set: Default::default(),
                uv_transform: Default::default(),
            }),
            outline_width_mode: MToonOutlineWidthMode::WorldCoordinates,
            outline_width_factor: 0.02,
            ..Default::default()
        })),
        ..Default::default()
    })
    .unwrap();

    let rig = CharacterRigAsset {
        spec_version: CharacterRigSpecVersion::Vrm1,
        skeleton: vec![
            CharacterSkeletonBone {
                bone_index: 0,
                node_index: 0,
                entity_id: avatar_id,
                name: "Avatar".into(),
                parent_bone: None,
            },
            CharacterSkeletonBone {
                bone_index: 1,
                node_index: 1,
                entity_id: hips_id,
                name: "Hips".into(),
                parent_bone: Some(0),
            },
            CharacterSkeletonBone {
                bone_index: 2,
                node_index: 2,
                entity_id: spine_id,
                name: "Spine".into(),
                parent_bone: Some(1),
            },
        ],
        humanoid_bones: BTreeMap::from([("hips".into(), 1), ("spine".into(), 2)]),
        spring_bone: Some(SpringBoneRig {
            spec_version: "1.0".into(),
            colliders: Vec::new(),
            collider_groups: Vec::new(),
            springs: vec![SpringChain {
                name: Some("Hair".into()),
                center_bone: Some(0),
                collider_groups: Vec::new(),
                joints: vec![SpringJoint {
                    bone: 2,
                    hit_radius: 0.05,
                    stiffness: 1.0,
                    gravity_power: 0.25,
                    gravity_dir: [0.0, -1.0, 0.0],
                    drag_force: 0.4,
                }],
            }],
        }),
        node_constraints: Vec::new(),
        look_at: Some(LookAtRig {
            offset_from_head_bone: Some([0.0, 0.06, 0.0]),
            first_person_bone: Some(2),
            kind: Some(LookAtKind::Bone),
            ..Default::default()
        }),
        expressions: Some(CharacterExpressions {
            preset: BTreeMap::from([(
                "happy".into(),
                CharacterExpression {
                    morph_target_binds: vec![ExpressionMorphTargetBind {
                        bone: 2,
                        morph_index: 0,
                        weight: 1.0,
                    }],
                    ..Default::default()
                },
            )]),
            custom: BTreeMap::new(),
        }),
    };

    // 3-joint PCLIP targeting the unified full-scene DFS skeleton [Avatar, Hips, Spine].
    let rest_frame = vec![
        (Vec3::new(0.0, 1.0, 0.0), Quat::IDENTITY),
        (Vec3::new(0.0, 0.5, 0.0), Quat::IDENTITY),
        (Vec3::new(0.0, 0.5, 0.0), Quat::IDENTITY),
    ];
    let animated_frame = vec![
        (Vec3::new(0.0, 2.0, 0.0), Quat::IDENTITY),
        (Vec3::new(0.0, 0.5, 0.0), Quat::from_rotation_y(FRAC_PI_2)),
        (Vec3::new(0.0, 0.75, 0.25), Quat::IDENTITY),
    ];
    let walk_bytes = build_pclip_bytes(&[rest_frame.clone(), animated_frame], 10, false, None);

    let db_frames = vec![rest_frame.clone(); 5];
    let hot_bytes = build_pclip_bytes(&db_frames, 30, false, Some(0b10001));
    let hot_clip = SkeletalClipAsset::from_bytes(hot_bytes.clone()).unwrap();
    let raw_db_bytes = build_pdb0_bytes(&hot_clip, &db_frames);
    let db_bytes = PoseDatabaseAsset::from_bytes(raw_db_bytes)
        .unwrap()
        .with_hot_clips(vec![hot_ref])
        .unwrap()
        .encode_cooked()
        .unwrap();

    let products = [
        (
            model_ref,
            NpakEntryKind::Model,
            model.encode_cooked().unwrap(),
        ),
        (mesh_ref, NpakEntryKind::Mesh, mesh.encode_cooked().unwrap()),
        (
            skeleton_ref,
            NpakEntryKind::Skeleton,
            skeleton.encode_cooked().unwrap(),
        ),
        (
            material_ref,
            NpakEntryKind::Material3d,
            material.encode_cooked().unwrap(),
        ),
        (
            shade_img_ref,
            NpakEntryKind::Image,
            shade_image.encode_cooked().unwrap(),
        ),
        (
            rig_ref,
            NpakEntryKind::CharacterRig,
            rig.encode_cooked().unwrap(),
        ),
        (walk_ref, NpakEntryKind::SkeletalClip, walk_bytes.clone()),
        (hot_ref, NpakEntryKind::SkeletalClip, hot_bytes),
        (db_ref, NpakEntryKind::PoseDatabase, db_bytes.clone()),
    ];
    let inputs: Vec<_> = products
        .iter()
        .map(|(id, kind, bytes)| NpakInput::for_product(*id, *kind, bytes, NpakCompression::None))
        .collect();
    let archive = NpakArchive::from_bytes(encode_npak(&inputs).unwrap()).unwrap();
    VrmFixture {
        model_ref,
        rig_ref,
        walk_ref,
        hot_ref,
        db_ref,
        shade_img_ref,
        rig,
        walk_bytes,
        db_bytes,
        source: RuntimeAssetSource::from_npak_archive(Arc::new(archive)),
    }
}

fn model_scene_only_app(source: RuntimeAssetSource) -> App {
    // Deliberately omit AnimationPlugin to prove install_model_scenes installs all Wave 104 loaders.
    let mut app = App::new();
    app.add_plugins((AssetPlugin, SpatialPlugin, ModelScene3dPlugin))
        .unwrap();
    app.register_asset_loader(ImageAssetLoader).unwrap();
    app.set_asset_source(source).unwrap();
    app
}

fn update_until(app: &mut App, ready: impl Fn(&World) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        app.update_with_delta(Duration::from_millis(16)).unwrap();
        if ready(app.world()) {
            return;
        }
        assert!(Instant::now() < deadline, "model scene did not settle");
        thread::yield_now();
    }
}

#[test]
fn vrm_character_npak_instantiates_character_rig_skeletal_clips_mtoon_and_unified_dfs_skin() {
    let fixture = build_vrm_fixture();
    let mut app = model_scene_only_app(fixture.source);

    let (root, model_handle) = {
        let world = app.world_mut().unwrap();
        let model_handle = world
            .resource_mut::<AssetServer>()
            .load_product::<ModelAsset>(fixture.model_ref)
            .unwrap();
        let mut request = ModelScene3d::new(model_handle);
        request.overrides.collider = Some(MeshColliderMode::Bounds);
        let root = world.spawn(request).id();
        (root, model_handle)
    };

    update_until(&mut app, |world| {
        assert!(
            world.get::<ModelSceneFailure>(root).is_none(),
            "unexpected model scene failure: {:?}",
            world.get::<ModelSceneFailure>(root)
        );
        world.get::<ModelInstance3d>(root).is_some()
    });

    // Verify readiness, MToon material + linked shade texture, character rig, and typed clips.
    let (rig_handle, walk_handle, db_handle, original_nodes, primitive_entity) = {
        let world = app.world();
        let readiness = ModelSceneReadiness::get(world, root);
        assert!(readiness.hierarchy_ready);
        assert!(readiness.physics_ready);
        assert!(readiness.render_ready);

        let rig_component = *world.get::<ModelCharacterRig3d>(root).unwrap();
        let loaded_rig = world
            .resource::<Assets<CharacterRigAsset>>()
            .get(rig_component.handle())
            .unwrap();
        assert_eq!(loaded_rig, &fixture.rig);

        let clips = world.get::<ModelSkeletalClips3d>(root).unwrap();
        assert_eq!(clips.len(), 3);
        assert!(!clips.is_empty());
        let walk_handle = clips.named_skeletal("Walk").unwrap();
        assert!(clips.named_skeletal("walk").is_none());
        assert_eq!(
            clips.product(fixture.walk_ref),
            Some(ModelTypedClipHandle::SkeletalClip(walk_handle))
        );
        let skeletal_handles: Vec<_> = clips.skeletal_clips().collect();
        assert_eq!(skeletal_handles.len(), 2);
        assert_eq!(skeletal_handles[0], walk_handle);
        assert_eq!(
            clips.product(fixture.hot_ref),
            Some(ModelTypedClipHandle::SkeletalClip(skeletal_handles[1]))
        );
        let db_handles: Vec<_> = clips.pose_databases().collect();
        assert_eq!(db_handles.len(), 1);
        let db_handle = db_handles[0];
        assert_eq!(
            clips.product(fixture.db_ref),
            Some(ModelTypedClipHandle::PoseDatabase(db_handle))
        );
        let db = world
            .resource::<Assets<PoseDatabaseAsset>>()
            .get(db_handle)
            .unwrap();
        assert_eq!(db.clip_count(), 1);
        assert_eq!(db.chunk_count(), 1);

        let instance = world.get::<ModelInstance3d>(root).unwrap();
        let original_nodes = instance.nodes().to_vec();
        assert_eq!(original_nodes.len(), 3);
        let primitive_entity = instance
            .skin_entities()
            .find(|&entity| world.get::<Mesh3d>(entity).is_some())
            .unwrap();
        let material = world
            .get::<StandardMaterial>(primitive_entity)
            .unwrap()
            .0
            .inline_asset()
            .unwrap();
        assert_eq!(material.descriptor().shading_model, ShadingModel3d::MToon);
        let mtoon = material.descriptor().mtoon.as_deref().unwrap();
        assert_eq!(
            mtoon.outline_width_mode,
            MToonOutlineWidthMode::WorldCoordinates
        );
        assert!(nara_render_data_3d::resolve_image_product(world, fixture.shade_img_ref).is_some());

        (
            rig_component.handle(),
            walk_handle,
            db_handle,
            original_nodes,
            primitive_entity,
        )
    };

    // Verify unified full-scene DFS skin binding and direct PCLIP sampling through MeshSkin3d.
    {
        let world = app.world_mut().unwrap();
        let skin = world.get::<MeshSkin3d>(primitive_entity).unwrap().clone();
        let layout = skin
            .compiled_layout()
            .expect("ModelScene3d wires unified full-scene CompiledSkinLayout");
        assert_eq!(layout.bone_count(), 3);
        assert_eq!(layout.palette_len(), 2);

        let walk_clip = world
            .resource::<Assets<SkeletalClipAsset>>()
            .get(walk_handle)
            .unwrap()
            .clone();
        let binding = layout
            .resolve_clip_binding(walk_clip.joint_count())
            .expect("3-joint PCLIP binds directly via unified full-scene DFS layout");
        let mut buffer = SkinPoseBuffer3d::from_skin(&skin)
            .unwrap()
            .with_scene_entities(&original_nodes);
        buffer.sample_pclip(&walk_clip, 0.1, binding).unwrap();
        buffer.sync_selected_ecs_transforms(&skin, world);

        assert!(
            (world
                .get::<Transform>(original_nodes[0])
                .unwrap()
                .translation
                - Vec3::new(0.0, 2.0, 0.0))
            .length()
                < 1e-4
        );
        assert!(
            (world
                .get::<Transform>(original_nodes[2])
                .unwrap()
                .translation
                - Vec3::new(0.0, 0.75, 0.25))
            .length()
                < 1e-4
        );

        let mut matrices = Vec::new();
        assert!(skin.write_palette_from_buffer(&buffer, Affine3A::IDENTITY, &mut matrices));
        assert_eq!(matrices.len(), 2);
        // Frame 1: Avatar at (0, 2, 0), Hips local (0, 0.5, 0) rotated +90 deg around Y ->
        // Hips world = (0, 2.5, 0), rot_y(+90). Applying inv_bind (0, -1.5, 0) yields (0, 1.0, 0).
        let hips_world = Affine3A::from_rotation_translation(
            Quat::from_rotation_y(FRAC_PI_2),
            Vec3::new(0.0, 2.5, 0.0),
        );
        let expected_hips =
            Mat4::from(hips_world * Affine3A::from_translation(Vec3::new(0.0, -1.5, 0.0)));
        assert!((matrices[0].w_axis - expected_hips.w_axis).length() < 1e-4);
        // Spine local (0, 0.75, 0.25) rotated +90 deg around Y -> (+0.25, 0.75, 0) ->
        // Spine world = (0.25, 3.25, 0.0). Applying inv_bind (0, -2.0, 0) yields (0.25, 1.25, 0.0).
        let spine_world = Affine3A::from_rotation_translation(
            Quat::from_rotation_y(FRAC_PI_2),
            Vec3::new(0.25, 3.25, 0.0),
        );
        let expected_spine =
            Mat4::from(spine_world * Affine3A::from_translation(Vec3::new(0.0, -2.0, 0.0)));
        assert!((matrices[1].w_axis - expected_spine.w_axis).length() < 1e-4);
    }

    // Reimport / hot-reload: in-place resident edits patch without despawning live nodes.
    {
        let mut updated_rig = fixture.rig.clone();
        updated_rig.look_at.as_mut().unwrap().offset_from_head_bone = Some([0.0, 0.09, 0.0]);
        app.world_mut()
            .unwrap()
            .resource_mut::<Assets<CharacterRigAsset>>()
            .insert(rig_handle, updated_rig);
        app.update_with_delta(Duration::ZERO).unwrap();
        let world = app.world();
        assert!(
            world
                .get::<ModelReimportDiff>(root)
                .unwrap()
                .character_rig_changes
                .contains(&ProductChange::Resident(rig_handle.id()))
        );
        assert_eq!(
            world.get::<ModelInstance3d>(root).unwrap().nodes(),
            original_nodes
        );

        let updated_walk = SkeletalClipAsset::from_bytes(fixture.walk_bytes.clone()).unwrap();
        app.world_mut()
            .unwrap()
            .resource_mut::<Assets<SkeletalClipAsset>>()
            .insert(walk_handle, updated_walk);
        app.update_with_delta(Duration::ZERO).unwrap();
        let world = app.world();
        assert!(
            world
                .get::<ModelReimportDiff>(root)
                .unwrap()
                .animation_clip_changes
                .contains(&ProductChange::Resident(walk_handle.id()))
        );
        assert_eq!(
            world.get::<ModelInstance3d>(root).unwrap().nodes(),
            original_nodes
        );

        let updated_db = PoseDatabaseAsset::from_cooked(&fixture.db_bytes).unwrap();
        app.world_mut()
            .unwrap()
            .resource_mut::<Assets<PoseDatabaseAsset>>()
            .insert(db_handle, updated_db);
        app.update_with_delta(Duration::ZERO).unwrap();
        let world = app.world();
        assert!(
            world
                .get::<ModelReimportDiff>(root)
                .unwrap()
                .animation_clip_changes
                .contains(&ProductChange::Resident(db_handle.id()))
        );
        assert_eq!(
            world.get::<ModelInstance3d>(root).unwrap().nodes(),
            original_nodes
        );
    }

    // Reimport stripping character_rig and typed_clips patches root components non-destructively.
    let original_model = app
        .world()
        .resource::<Assets<ModelAsset>>()
        .get(model_handle)
        .unwrap()
        .clone();
    let stripped_model = ModelAsset::new(original_model.nodes().to_vec()).unwrap();
    let static_diff = ModelReimportDiff::between(&original_model, &stripped_model);
    assert!(
        static_diff
            .character_rig_changes
            .contains(&ProductChange::Reference(fixture.rig_ref))
    );
    assert!(
        static_diff
            .animation_clip_changes
            .contains(&ProductChange::Reference(fixture.walk_ref))
    );
    assert!(
        static_diff
            .animation_clip_changes
            .contains(&ProductChange::Reference(fixture.db_ref))
    );
    assert!(static_diff.topology_changes.is_empty());

    app.world_mut()
        .unwrap()
        .resource_mut::<Assets<ModelAsset>>()
        .insert(model_handle, stripped_model);
    app.update_with_delta(Duration::ZERO).unwrap();
    {
        let world = app.world();
        assert!(world.get::<ModelCharacterRig3d>(root).is_none());
        assert!(world.get::<ModelSkeletalClips3d>(root).is_none());
        assert_eq!(
            world.get::<ModelInstance3d>(root).unwrap().nodes(),
            original_nodes
        );
        let diff = world.get::<ModelReimportDiff>(root).unwrap();
        assert!(
            diff.character_rig_changes
                .contains(&ProductChange::Reference(fixture.rig_ref))
        );
        assert!(
            diff.animation_clip_changes
                .contains(&ProductChange::Reference(fixture.walk_ref))
        );
    }

    // Re-attach full model and then retire cleanly by removing ModelScene3d.
    app.world_mut()
        .unwrap()
        .resource_mut::<Assets<ModelAsset>>()
        .insert(model_handle, original_model);
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(app.world().get::<ModelCharacterRig3d>(root).is_some());
    assert!(app.world().get::<ModelSkeletalClips3d>(root).is_some());

    app.world_mut()
        .unwrap()
        .entity_mut(root)
        .remove::<ModelScene3d>();
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world();
    assert!(world.get::<ModelInstance3d>(root).is_none());
    assert!(world.get::<ModelAnimations>(root).is_none());
    assert!(world.get::<ModelCharacterRig3d>(root).is_none());
    assert!(world.get::<ModelSkeletalClips3d>(root).is_none());
    assert!(world.get::<ModelReimportDiff>(root).is_none());
    assert!(
        original_nodes
            .into_iter()
            .all(|entity| world.get_entity(entity).is_err())
    );
}

#[test]
fn immediate_instantiate_and_missing_wave104_products_never_hit_missing_kind_loader() {
    let fixture = build_vrm_fixture();
    let mut app = model_scene_only_app(fixture.source);

    // 1. Immediate sync instantiation resolves all 3 new product kinds cleanly.
    let (sync_root, model_handle) = {
        let world = app.world_mut().unwrap();
        let model_handle =
            nara_asset::load_asset_product_sync::<ModelAsset>(world, fixture.model_ref).unwrap();
        let root = world.spawn_empty().id();
        ModelScene3d::new(model_handle)
            .instantiate(world, root)
            .unwrap();
        assert!(world.get::<ModelCharacterRig3d>(root).is_some());
        assert!(world.get::<ModelSkeletalClips3d>(root).is_some());
        assert!(ModelSceneReadiness::get(world, root).render_ready);
        (root, model_handle)
    };

    // 2. Missing CharacterRig / SkeletalClip / PoseDatabase report FailedProduct (never MissingKindLoader).
    let source_id: AssetId = SOURCE_ID.parse().unwrap();
    let missing_rig = AssetProductRef::named(source_id, "character_rig:missing").unwrap();
    let missing_clip = AssetProductRef::named(source_id, "skeletal_clip:name:Missing").unwrap();
    let missing_db = AssetProductRef::named(source_id, "pose_database:missing").unwrap();
    let base_nodes = app
        .world()
        .resource::<Assets<ModelAsset>>()
        .get(model_handle)
        .unwrap()
        .nodes()
        .to_vec();

    let broken_models = [
        ModelAsset::new(base_nodes.clone())
            .unwrap()
            .with_character_rig(missing_rig)
            .unwrap(),
        ModelAsset::new(base_nodes.clone())
            .unwrap()
            .with_typed_clips(vec![ModelTypedClip {
                product: missing_clip,
                kind: ModelClipKind::SkeletalClip,
            }])
            .unwrap(),
        ModelAsset::new(base_nodes)
            .unwrap()
            .with_typed_clips(vec![ModelTypedClip {
                product: missing_db,
                kind: ModelClipKind::PoseDatabase,
            }])
            .unwrap(),
    ];

    for (idx, broken) in broken_models.into_iter().enumerate() {
        let root: Entity = {
            let world = app.world_mut().unwrap();
            let handle = world
                .resource_mut::<AssetServer>()
                .reserve_anonymous::<ModelAsset>()
                .unwrap();
            world
                .resource_mut::<Assets<ModelAsset>>()
                .insert(handle, broken);
            world.spawn(ModelScene3d::new(handle)).id()
        };
        update_until(&mut app, |world| {
            world.get::<ModelSceneFailure>(root).is_some()
        });
        assert!(
            matches!(
                app.world().get::<ModelSceneFailure>(root),
                Some(ModelSceneFailure(ModelSceneError::FailedProduct { .. }))
            ),
            "case {idx} expected FailedProduct, got {:?}",
            app.world().get::<ModelSceneFailure>(root)
        );
    }

    assert!(app.world().get::<ModelCharacterRig3d>(sync_root).is_some());
}

#[test]
fn animation_root_auto_installs_shared_skin_pose_buffer_and_preserves_caller_owned() {
    use nara_animation::prelude::{
        AnimationGraph, AnimationGraphPlayer, AnimationNode, AnimationPlugin, ClipNode,
        CompiledSkinLayout,
    };

    let fixture = build_vrm_fixture();
    let mut app = App::new();
    app.add_plugins((
        AssetPlugin,
        SpatialPlugin,
        ModelScene3dPlugin,
        AnimationPlugin,
    ))
    .unwrap();
    app.register_asset_loader(ImageAssetLoader).unwrap();
    app.set_asset_source(fixture.source).unwrap();

    let (root, model_handle) = {
        let world = app.world_mut().unwrap();
        let model_handle = world
            .resource_mut::<AssetServer>()
            .load_product::<ModelAsset>(fixture.model_ref)
            .unwrap();
        let root = world.spawn(ModelScene3d::new(model_handle)).id();
        (root, model_handle)
    };

    update_until(&mut app, |world| {
        assert!(world.get::<ModelSceneFailure>(root).is_none());
        world.get::<ModelInstance3d>(root).is_some()
    });

    // Attach AnimationGraphPlayer directly to instance.animation_root() WITHOUT manually creating
    // SkinPoseBuffer3d: ModelScene3d must have installed and bound it automatically.
    let (animation_root, nodes) = {
        let world = app.world_mut().unwrap();
        let instance = world.get::<ModelInstance3d>(root).unwrap();
        let animation_root = instance.animation_root();
        let nodes = instance.nodes().to_vec();
        let installed = world
            .get::<SkinPoseBuffer3d>(animation_root)
            .expect("ModelScene3d must install shared SkinPoseBuffer3d on animation_root");
        let skin = instance
            .skin_entities()
            .find_map(|e| world.get::<MeshSkin3d>(e))
            .unwrap();
        assert_eq!(skin.pose_owner(), Some(animation_root));
        assert_eq!(installed.layout().palette_len(), skin.joints().len());
        assert_eq!(installed.layout().bone_count(), 3);
        assert_eq!(installed.scene_entities().unwrap().len(), 3);

        let walk_handle = world
            .get::<ModelSkeletalClips3d>(root)
            .unwrap()
            .named_skeletal("Walk")
            .unwrap();
        let graph =
            AnimationGraph::new_skeletal(AnimationNode::Clip(ClipNode::skeletal(walk_handle)), [])
                .unwrap();
        let graph_handle = world
            .resource_mut::<AssetServer>()
            .reserve_anonymous::<AnimationGraph>()
            .unwrap();
        world
            .resource_mut::<Assets<AnimationGraph>>()
            .insert(graph_handle, graph);
        world
            .entity_mut(animation_root)
            .insert(AnimationGraphPlayer::new(graph_handle));
        (animation_root, nodes)
    };

    // Advance >= 100ms across two updates so 60 Hz FixedUpdate reaches the 0.1s Once clip end.
    for _ in 0..2 {
        app.update_with_delta(Duration::from_millis(60)).unwrap();
    }
    {
        let world = app.world();
        // Non-joint ancestor Avatar (node 0) moved from (0, 1, 0) to (0, 2, 0).
        let avatar_tf = world.get::<Transform>(nodes[0]).unwrap();
        assert!(
            (avatar_tf.translation - Vec3::new(0.0, 2.0, 0.0)).length() < 1e-3,
            "non-joint ancestor Avatar should animate via shared SkinPoseBuffer3d, got {:?}",
            avatar_tf.translation
        );
        // Palette joint Hips (node 1) rotated +90 deg around Y.
        let hips_tf = world.get::<Transform>(nodes[1]).unwrap();
        assert!(
            hips_tf.rotation.dot(Quat::from_rotation_y(FRAC_PI_2)).abs() > 0.999,
            "palette joint Hips should animate via shared SkinPoseBuffer3d, got {:?}",
            hips_tf.rotation
        );
        // Palette joint Spine (node 2) translated to (0, 0.75, 0.25).
        let spine_tf = world.get::<Transform>(nodes[2]).unwrap();
        assert!(
            (spine_tf.translation - Vec3::new(0.0, 0.75, 0.25)).length() < 1e-3,
            "palette joint Spine should animate via shared SkinPoseBuffer3d, got {:?}",
            spine_tf.translation
        );
    }

    // Retiring ModelScene3d cleanly removes the model-owned SkinPoseBuffer3d.
    app.world_mut()
        .unwrap()
        .entity_mut(root)
        .remove::<ModelScene3d>();
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(
        app.world()
            .get::<SkinPoseBuffer3d>(animation_root)
            .is_none(),
        "retire must remove model-owned SkinPoseBuffer3d"
    );

    // Caller-owned SkinPoseBuffer3d inserted before ModelScene3d is preserved across publish/patch/retire.
    let (caller_root, caller_layout) = {
        let world = app.world_mut().unwrap();
        let custom_skel = SkeletonAsset::new(vec![SkeletonJoint {
            name: "Custom".into(),
            parent: None,
            local_transform: Affine3A::IDENTITY,
            inverse_bind: Affine3A::IDENTITY,
        }])
        .unwrap();
        let custom_layout = Arc::new(CompiledSkinLayout::try_from_skeleton(&custom_skel).unwrap());
        let custom_buffer = SkinPoseBuffer3d::from_layout(Arc::clone(&custom_layout));
        let caller_root = world
            .spawn((custom_buffer, ModelScene3d::new(model_handle)))
            .id();
        (caller_root, custom_layout)
    };
    update_until(&mut app, |world| {
        world.get::<ModelInstance3d>(caller_root).is_some()
    });
    assert!(Arc::ptr_eq(
        app.world()
            .get::<SkinPoseBuffer3d>(caller_root)
            .unwrap()
            .layout_arc(),
        &caller_layout
    ));
    app.world_mut()
        .unwrap()
        .entity_mut(caller_root)
        .remove::<ModelScene3d>();
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(
        Arc::ptr_eq(
            app.world()
                .get::<SkinPoseBuffer3d>(caller_root)
                .unwrap()
                .layout_arc(),
            &caller_layout
        ),
        "retire must preserve caller-owned SkinPoseBuffer3d"
    );
}

#[test]
fn multi_skin_model_shares_one_compiled_scene_skeleton_across_skins_and_animation_root() {
    let source_id: AssetId = SOURCE_ID.parse().unwrap();
    let model_ref = AssetProductRef::primary(source_id);
    let mesh_a = AssetProductRef::named(source_id, "mesh:a").unwrap();
    let mesh_b = AssetProductRef::named(source_id, "mesh:b").unwrap();
    let skel_ref = AssetProductRef::named(source_id, "skeleton:shared").unwrap();

    let avatar_id: EntityUuid = AVATAR_NODE.parse().unwrap();
    let hips_id: EntityUuid = HIPS_NODE.parse().unwrap();
    let spine_id: EntityUuid = SPINE_NODE.parse().unwrap();

    let model = ModelAsset::new(vec![
        ModelNode {
            id: avatar_id,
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
            id: hips_id,
            name: "Hips".into(),
            parent: Some(0),
            local_transform: Affine3A::IDENTITY,
            primitives: vec![ModelPrimitive {
                mesh: mesh_a,
                material: None,
            }],
            skin: Some(ModelSkin {
                skeleton: skel_ref,
                joints: vec![1, 2],
            }),
            morph_weights: None,
            camera: None,
            light: None,
        },
        ModelNode {
            id: spine_id,
            name: "Spine".into(),
            parent: Some(1),
            local_transform: Affine3A::IDENTITY,
            primitives: vec![ModelPrimitive {
                mesh: mesh_b,
                material: None,
            }],
            skin: Some(ModelSkin {
                skeleton: skel_ref,
                joints: vec![1, 2],
            }),
            morph_weights: None,
            camera: None,
            light: None,
        },
    ])
    .unwrap();

    let mesh = MeshAsset::new(
        vec![Vec3::ZERO, Vec3::X, Vec3::Y],
        vec![0, 1, 2],
        MeshAttributes {
            skin: Some(vec![
                VertexSkin {
                    joints: [0, 1, 0, 0],
                    weights: [0.5, 0.5, 0.0, 0.0],
                };
                3
            ]),
            ..Default::default()
        },
    )
    .unwrap();
    let skeleton = SkeletonAsset::new(vec![
        SkeletonJoint {
            name: "Hips".into(),
            parent: None,
            local_transform: Affine3A::IDENTITY,
            inverse_bind: Affine3A::IDENTITY,
        },
        SkeletonJoint {
            name: "Spine".into(),
            parent: Some(0),
            local_transform: Affine3A::IDENTITY,
            inverse_bind: Affine3A::IDENTITY,
        },
    ])
    .unwrap();
    let archive = NpakArchive::from_bytes(
        encode_npak(&[
            NpakInput::for_product(
                model_ref,
                NpakEntryKind::Model,
                &model.encode_cooked().unwrap(),
                NpakCompression::None,
            ),
            NpakInput::for_product(
                mesh_a,
                NpakEntryKind::Mesh,
                &mesh.encode_cooked().unwrap(),
                NpakCompression::None,
            ),
            NpakInput::for_product(
                mesh_b,
                NpakEntryKind::Mesh,
                &mesh.encode_cooked().unwrap(),
                NpakCompression::None,
            ),
            NpakInput::for_product(
                skel_ref,
                NpakEntryKind::Skeleton,
                &skeleton.encode_cooked().unwrap(),
                NpakCompression::None,
            ),
        ])
        .unwrap(),
    )
    .unwrap();

    let mut app = model_scene_only_app(RuntimeAssetSource::from_npak_archive(Arc::new(archive)));
    let world = app.world_mut().unwrap();
    let model_handle = nara_asset::load_asset_product_sync::<ModelAsset>(world, model_ref).unwrap();
    let root = world.spawn_empty().id();
    ModelScene3d::new(model_handle)
        .instantiate(world, root)
        .unwrap();

    let instance = world.get::<ModelInstance3d>(root).unwrap();
    let skins: Vec<_> = instance
        .skin_entities()
        .filter_map(|e| world.get::<MeshSkin3d>(e))
        .collect();
    assert_eq!(skins.len(), 2);
    assert!(
        skins
            .iter()
            .all(|s| s.pose_owner() == Some(instance.animation_root()))
    );
    let scene_a = skins[0].compiled_layout().unwrap().scene_skeleton();
    let scene_b = skins[1].compiled_layout().unwrap().scene_skeleton();
    let root_buf_scene = world
        .get::<SkinPoseBuffer3d>(instance.animation_root())
        .unwrap()
        .layout()
        .scene_skeleton();
    assert!(Arc::ptr_eq(scene_a, scene_b));
    assert!(Arc::ptr_eq(scene_a, root_buf_scene));

    // An animation player hosted on a scene node must not apply the node twice.
    use nara_render_data_3d::skinning::write_presentation_palette;
    use nara_scene::spatial::GlobalTransform;
    let mut scene = ModelScene3d::new(model_handle);
    scene.overrides.animation_root = Some(hips_id);
    scene.instantiate(world, root).unwrap();
    let instance = world.get::<ModelInstance3d>(root).unwrap();
    let owner = instance.animation_root();
    assert_ne!(root, owner);
    let skins: Vec<_> = instance
        .skin_entities()
        .filter_map(|e| world.get::<MeshSkin3d>(e).cloned())
        .collect();
    assert_eq!(skins.len(), 2);
    let translated = |x| GlobalTransform::from_transform(Transform::from_xyz(x, 0.0, 0.0));
    world.entity_mut(root).insert(translated(10.0));
    world.entity_mut(owner).insert(translated(12.0));
    {
        let mut pose = world.get_mut::<SkinPoseBuffer3d>(owner).unwrap();
        pose.clear_ecs_sync_joints();
        pose.pose_mut().mutate_locals_all(|locals| {
            locals[0].translation.x = 1.0;
            locals[1].translation.x = 1.0;
            locals[2].translation.x = 3.0;
        });
    }
    let mut palette = Vec::new();
    for skin in &skins {
        assert_eq!(skin.pose_owner(), Some(owner));
        write_presentation_palette(skin, world, Mat4::IDENTITY, &mut palette);
        assert_eq!(
            palette,
            [translated(12.0).matrix(), translated(15.0).matrix()]
        );
    }
    let hips = skins[0]
        .compiled_layout()
        .unwrap()
        .palette_to_dfs(0)
        .unwrap();
    world
        .get_mut::<SkinPoseBuffer3d>(owner)
        .unwrap()
        .mark_ecs_sync_bone(hips);
    world.entity_mut(owner).insert(translated(20.0));
    write_presentation_palette(&skins[1], world, Mat4::IDENTITY, &mut palette);
    assert_eq!(
        palette,
        [translated(20.0).matrix(), translated(23.0).matrix()]
    );

    // A detached player can outlive its model and host another pose in its own space.
    world.entity_mut(owner).remove::<nara_ecs::ChildOf>();
    world.entity_mut(root).remove::<ModelScene3d>();
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world_mut().unwrap();
    assert!(world.get::<SkinPoseBuffer3d>(owner).is_none());
    let mut replacement = SkinPoseBuffer3d::from_skin(&skins[0]).unwrap();
    replacement.clear_ecs_sync_joints();
    world
        .entity_mut(owner)
        .insert((translated(30.0), replacement));
    write_presentation_palette(&skins[0], world, Mat4::IDENTITY, &mut palette);
    assert_eq!(palette, [translated(30.0).matrix(); 2]);
}

#[test]
fn pdb0_only_model_loads_hot_clips_samples_without_pbck_tracks_reload_and_rejects_mismatch() {
    let source_id: AssetId = SOURCE_ID.parse().unwrap();
    let model_ref = AssetProductRef::primary(source_id);
    let db_ref = AssetProductRef::named(source_id, "pose_database:only").unwrap();
    let hot_ref = AssetProductRef::named(source_id, "pose_database:hot:0").unwrap();
    let wrong_clip_ref = AssetProductRef::named(source_id, "skeletal_clip:wrong").unwrap();
    let bad_db_ref = AssetProductRef::named(source_id, "pose_database:bad_pair").unwrap();

    let avatar_id: EntityUuid = AVATAR_NODE.parse().unwrap();
    let hips_id: EntityUuid = HIPS_NODE.parse().unwrap();
    let nodes = vec![
        ModelNode {
            id: avatar_id,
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
            id: hips_id,
            name: "Hips".into(),
            parent: Some(0),
            local_transform: Affine3A::from_translation(Vec3::new(0.0, 1.0, 0.0)),
            primitives: Vec::new(),
            skin: None,
            morph_weights: None,
            camera: None,
            light: None,
        },
    ];
    // Model lists ONLY the PoseDatabase (does NOT list hot_ref in typed_clips!).
    let pdb_only_model = ModelAsset::new(nodes.clone())
        .unwrap()
        .with_typed_clips(vec![ModelTypedClip {
            product: db_ref,
            kind: ModelClipKind::PoseDatabase,
        }])
        .unwrap();

    let f0 = vec![
        (Vec3::ZERO, Quat::IDENTITY),
        (Vec3::new(0.0, 1.0, 0.0), Quat::IDENTITY),
    ];
    let f1 = vec![
        (Vec3::ZERO, Quat::IDENTITY),
        (Vec3::new(0.0, 3.0, 0.0), Quat::IDENTITY),
    ];
    let db_frames = vec![f0.clone(), f0.clone(), f0.clone(), f0.clone(), f1];
    let hot_bytes = build_pclip_bytes(&db_frames, 30, false, Some(0b10001));
    let hot_clip = SkeletalClipAsset::from_bytes(hot_bytes.clone()).unwrap();
    let raw_db = build_pdb0_bytes(&hot_clip, &db_frames);
    let cooked_db = PoseDatabaseAsset::from_bytes(raw_db.clone())
        .unwrap()
        .with_hot_clips(vec![hot_ref])
        .unwrap()
        .encode_cooked()
        .unwrap();
    let bad_cooked_db = PoseDatabaseAsset::from_bytes(raw_db)
        .unwrap()
        .with_hot_clips(vec![wrong_clip_ref])
        .unwrap()
        .encode_cooked()
        .unwrap();
    let wrong_bytes = build_pclip_bytes(&[f0], 10, false, None);

    let archive = NpakArchive::from_bytes(
        encode_npak(&[
            NpakInput::for_product(
                model_ref,
                NpakEntryKind::Model,
                &pdb_only_model.encode_cooked().unwrap(),
                NpakCompression::None,
            ),
            NpakInput::for_product(
                db_ref,
                NpakEntryKind::PoseDatabase,
                &cooked_db,
                NpakCompression::None,
            ),
            NpakInput::for_product(
                hot_ref,
                NpakEntryKind::SkeletalClip,
                &hot_bytes,
                NpakCompression::None,
            ),
            NpakInput::for_product(
                bad_db_ref,
                NpakEntryKind::PoseDatabase,
                &bad_cooked_db,
                NpakCompression::None,
            ),
            NpakInput::for_product(
                wrong_clip_ref,
                NpakEntryKind::SkeletalClip,
                &wrong_bytes,
                NpakCompression::None,
            ),
        ])
        .unwrap(),
    )
    .unwrap();

    let mut app = model_scene_only_app(RuntimeAssetSource::from_npak_archive(Arc::new(archive)));
    let root = {
        let world = app.world_mut().unwrap();
        let model_handle = world
            .resource_mut::<AssetServer>()
            .load_product::<ModelAsset>(model_ref)
            .unwrap();
        world.spawn(ModelScene3d::new(model_handle)).id()
    };

    update_until(&mut app, |world| {
        assert!(
            world.get::<ModelSceneFailure>(root).is_none(),
            "unexpected failure: {:?}",
            world.get::<ModelSceneFailure>(root)
        );
        world.get::<ModelInstance3d>(root).is_some()
    });

    // Sample the PDB0 with ZERO PBCK chunks mounted using the auto-loaded hot fallback handle
    // and the auto-installed SkinPoseBuffer3d on animation_root!
    let (hot_handle, original_nodes) = {
        let world = app.world_mut().unwrap();
        let clips = world.get::<ModelSkeletalClips3d>(root).unwrap().clone();
        assert_eq!(clips.len(), 1);
        let db_handle = clips.pose_databases().next().unwrap();
        let hot_handles = clips.pose_database_hot_clips(db_handle).unwrap();
        assert_eq!(hot_handles.len(), 1);
        assert_eq!(
            clips.pose_database_hot_clips_by_product(db_ref),
            Some(hot_handles)
        );
        let hot_handle = hot_handles[0];
        let db = world
            .resource::<Assets<PoseDatabaseAsset>>()
            .get(db_handle)
            .unwrap()
            .clone();
        let hot = world
            .resource::<Assets<SkeletalClipAsset>>()
            .get(hot_handle)
            .unwrap()
            .clone();
        let instance = world.get::<ModelInstance3d>(root).unwrap();
        let anim_root = instance.animation_root();
        let original_nodes = instance.nodes().to_vec();
        let mut buffer = world.get::<SkinPoseBuffer3d>(anim_root).unwrap().clone();
        let layout = Arc::clone(buffer.layout_arc());
        let binding = layout.resolve_clip_binding(hot.joint_count()).unwrap();
        let tier = buffer
            .sample_pose_database(&db, 0, &hot, 4.0 / 30.0, binding, &())
            .unwrap();
        assert_eq!(tier, nara_animation::SkeletalSampleTier::HotFallback);
        buffer.sync_scene_entities_only(world);
        assert!(
            (world
                .get::<Transform>(original_nodes[1])
                .unwrap()
                .translation
                - Vec3::new(0.0, 3.0, 0.0))
            .length()
                < 1e-3
        );
        (hot_handle, original_nodes)
    };

    // Hot-clip reload is tracked in ModelReimportDiff without despawning live nodes.
    let updated_hot = SkeletalClipAsset::from_bytes(hot_bytes).unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<Assets<SkeletalClipAsset>>()
        .insert(hot_handle, updated_hot);
    app.update_with_delta(Duration::ZERO).unwrap();
    {
        let world = app.world();
        assert!(
            world
                .get::<ModelReimportDiff>(root)
                .unwrap()
                .animation_clip_changes
                .contains(&ProductChange::Resident(hot_handle.id()))
        );
        assert_eq!(
            world.get::<ModelInstance3d>(root).unwrap().nodes(),
            original_nodes
        );
    }

    // Mismatched hot clip pairing is rejected before publish with ModelSceneError::PoseDatabase.
    let bad_root = {
        let world = app.world_mut().unwrap();
        let bad_model = ModelAsset::new(nodes)
            .unwrap()
            .with_typed_clips(vec![ModelTypedClip {
                product: bad_db_ref,
                kind: ModelClipKind::PoseDatabase,
            }])
            .unwrap();
        let handle = world
            .resource_mut::<AssetServer>()
            .reserve_anonymous::<ModelAsset>()
            .unwrap();
        world
            .resource_mut::<Assets<ModelAsset>>()
            .insert(handle, bad_model);
        world.spawn(ModelScene3d::new(handle)).id()
    };
    update_until(&mut app, |world| {
        world.get::<ModelSceneFailure>(bad_root).is_some()
    });
    assert!(
        matches!(
            app.world().get::<ModelSceneFailure>(bad_root),
            Some(ModelSceneFailure(ModelSceneError::PoseDatabase { .. }))
        ),
        "expected PoseDatabase pairing mismatch error, got {:?}",
        app.world().get::<ModelSceneFailure>(bad_root)
    );
    assert!(app.world().get::<ModelInstance3d>(bad_root).is_none());
}

#[test]
fn mismatched_character_rig_is_rejected_before_publish_and_named_skeletal_rejects_duplicates() {
    let fixture = build_vrm_fixture();
    let source_a: AssetId = SOURCE_ID.parse().unwrap();
    let source_b: AssetId = "0193f601-2200-7000-8000-000000000002".parse().unwrap();
    let walk_a = AssetProductRef::named(source_a, "skeletal_clip:name:Walk").unwrap();
    let walk_b = AssetProductRef::named(source_b, "skeletal_clip:name:Walk").unwrap();
    let idle_a = AssetProductRef::named(source_a, "skeletal_clip:name:Idle").unwrap();

    // 1. Mismatched NCHR paired with a different ModelAsset fails ModelScene3d before publish.
    let mut app = model_scene_only_app(fixture.source);
    let bad_rig_root = {
        let world = app.world_mut().unwrap();
        let mismatched_model = ModelAsset::new(vec![ModelNode {
            id: "0193f601-2200-7000-8000-000000000099".parse().unwrap(),
            name: "Unrelated".into(),
            parent: None,
            local_transform: Affine3A::IDENTITY,
            primitives: Vec::new(),
            skin: None,
            morph_weights: None,
            camera: None,
            light: None,
        }])
        .unwrap()
        .with_character_rig(fixture.rig_ref)
        .unwrap();
        let handle = world
            .resource_mut::<AssetServer>()
            .reserve_anonymous::<ModelAsset>()
            .unwrap();
        world
            .resource_mut::<Assets<ModelAsset>>()
            .insert(handle, mismatched_model);
        world.spawn(ModelScene3d::new(handle)).id()
    };
    update_until(&mut app, |world| {
        world.get::<ModelSceneFailure>(bad_rig_root).is_some()
    });
    assert!(
        matches!(
            app.world().get::<ModelSceneFailure>(bad_rig_root),
            Some(ModelSceneFailure(ModelSceneError::CharacterRig { product, .. }))
                if *product == fixture.rig_ref
        ),
        "expected CharacterRig mismatch error, got {:?}",
        app.world().get::<ModelSceneFailure>(bad_rig_root)
    );
    assert!(app.world().get::<ModelInstance3d>(bad_rig_root).is_none());

    // 2. Duplicate named skeletal clips across distinct source IDs return None regardless of order.
    let model_ref_ab = AssetProductRef::primary(source_a);
    let model_ref_ba = AssetProductRef::primary(source_b);
    let node_row = ModelNode {
        id: AVATAR_NODE.parse().unwrap(),
        name: "Avatar".into(),
        parent: None,
        local_transform: Affine3A::IDENTITY,
        primitives: Vec::new(),
        skin: None,
        morph_weights: None,
        camera: None,
        light: None,
    };
    let model_ab = ModelAsset::new(vec![node_row.clone()])
        .unwrap()
        .with_typed_clips(vec![
            ModelTypedClip {
                product: walk_a,
                kind: ModelClipKind::SkeletalClip,
            },
            ModelTypedClip {
                product: walk_b,
                kind: ModelClipKind::SkeletalClip,
            },
            ModelTypedClip {
                product: idle_a,
                kind: ModelClipKind::SkeletalClip,
            },
        ])
        .unwrap();
    let model_ba = ModelAsset::new(vec![node_row])
        .unwrap()
        .with_typed_clips(vec![
            ModelTypedClip {
                product: walk_b,
                kind: ModelClipKind::SkeletalClip,
            },
            ModelTypedClip {
                product: walk_a,
                kind: ModelClipKind::SkeletalClip,
            },
            ModelTypedClip {
                product: idle_a,
                kind: ModelClipKind::SkeletalClip,
            },
        ])
        .unwrap();
    let dup_archive = NpakArchive::from_bytes(
        encode_npak(&[
            NpakInput::for_product(
                model_ref_ab,
                NpakEntryKind::Model,
                &model_ab.encode_cooked().unwrap(),
                NpakCompression::None,
            ),
            NpakInput::for_product(
                model_ref_ba,
                NpakEntryKind::Model,
                &model_ba.encode_cooked().unwrap(),
                NpakCompression::None,
            ),
            NpakInput::for_product(
                walk_a,
                NpakEntryKind::SkeletalClip,
                &fixture.walk_bytes,
                NpakCompression::None,
            ),
            NpakInput::for_product(
                walk_b,
                NpakEntryKind::SkeletalClip,
                &fixture.walk_bytes,
                NpakCompression::None,
            ),
            NpakInput::for_product(
                idle_a,
                NpakEntryKind::SkeletalClip,
                &fixture.walk_bytes,
                NpakCompression::None,
            ),
        ])
        .unwrap(),
    )
    .unwrap();
    let mut dup_app =
        model_scene_only_app(RuntimeAssetSource::from_npak_archive(Arc::new(dup_archive)));
    for model_ref in [model_ref_ab, model_ref_ba] {
        let world = dup_app.world_mut().unwrap();
        let handle = nara_asset::load_asset_product_sync::<ModelAsset>(world, model_ref).unwrap();
        let root = world.spawn_empty().id();
        ModelScene3d::new(handle).instantiate(world, root).unwrap();
        let clips = world.get::<ModelSkeletalClips3d>(root).unwrap();
        assert_eq!(
            clips.named_skeletal("Walk"),
            None,
            "duplicate cross-source skeletal clip name must return None"
        );
        assert!(clips.named_skeletal("Idle").is_some());
        let a_handle = clips.product(walk_a).unwrap();
        let b_handle = clips.product(walk_b).unwrap();
        assert_ne!(a_handle, b_handle);
    }
}

#[test]
fn presentation_follows_buffer_and_selective_overrides_in_world_space() {
    use nara_render_data::CameraPresentationPoses;
    use nara_render_data_3d::skinning::{
        presentation_joint_worlds, write_presentation_palette,
        write_presentation_palette_with_scratch,
    };
    use nara_scene::spatial::GlobalTransform;

    let mut world = World::new();
    let translation = |x| Affine3A::from_translation(Vec3::X * x);
    let spawn = |world: &mut World, x| {
        world
            .spawn(GlobalTransform::from_affine(translation(x)))
            .id()
    };
    let owner = spawn(&mut world, 10.0);
    let mesh = spawn(&mut world, 8.0);
    let shoulder = spawn(&mut world, 11.0);
    let hand = spawn(&mut world, 14.0);
    let skeleton = SkeletonAsset::new(vec![
        SkeletonJoint {
            name: "hand".into(),
            parent: Some(1),
            local_transform: translation(2.0),
            inverse_bind: translation(-3.0),
        },
        SkeletonJoint {
            name: "shoulder".into(),
            parent: None,
            local_transform: translation(1.0),
            inverse_bind: translation(-1.0),
        },
    ])
    .unwrap();
    let local = MeshSkin3d::new(Arc::new(skeleton), [hand, shoulder]).unwrap();
    let skin = local.clone().with_pose_owner(owner);
    let mut buffer = SkinPoseBuffer3d::from_skin(&skin).unwrap();
    buffer
        .pose_mut()
        .mutate_locals_all(|locals| locals[1].translation = Vec3::X * 3.0);
    world.entity_mut(owner).insert(buffer.clone());
    let mut scratch = Vec::new();
    let mut palette = Vec::new();
    let mut full = Vec::new();
    for presented in [false, true] {
        if presented {
            let mut poses = CameraPresentationPoses::default();
            for (entity, x) in [(owner, 20.0), (mesh, 17.0), (shoulder, 21.0), (hand, 24.0)] {
                poses.insert_pose(entity, translation(x));
            }
            world.insert_resource(poses);
        }
        let mesh_from_world = Mat4::from(translation(if presented { -17.0 } else { -8.0 }));
        world
            .get_mut::<SkinPoseBuffer3d>(owner)
            .unwrap()
            .set_full_ecs_sync(true);
        write_presentation_palette(&skin, &world, mesh_from_world, &mut full);
        let offset = if presented { 3.0 } else { 2.0 };
        assert_eq!(
            full,
            [
                Mat4::from(translation(offset + 1.0)),
                Mat4::from(translation(offset))
            ]
        );
        world
            .get_mut::<SkinPoseBuffer3d>(owner)
            .unwrap()
            .clear_ecs_sync_joints();
        write_presentation_palette_with_scratch(
            &skin,
            &world,
            Some(mesh),
            mesh_from_world,
            &mut scratch,
            &mut palette,
        );
        assert_eq!(palette, full);
    }
    // Leave stale presentation data on the child. Only the mirrored shoulder can override FK.
    let selective = buffer.clone().with_ecs_sync_palette_joints([1]);
    world.entity_mut(owner).insert(selective);
    let ik = Affine3A::from_rotation_translation(Quat::from_rotation_z(FRAC_PI_2), Vec3::Y * 6.0);
    world
        .resource_mut::<CameraPresentationPoses>()
        .insert_pose(shoulder, ik);
    {
        let joint = presentation_joint_worlds(&skin, &world, Some(mesh), &mut scratch);
        assert_eq!(joint(1), Some(ik));
        assert_eq!(joint(0), Some(ik * translation(3.0)));
    }
    world.remove_resource::<CameraPresentationPoses>();
    world
        .entity_mut(shoulder)
        .insert(GlobalTransform::from_affine(translation(40.0)));
    write_presentation_palette(&skin, &world, Mat4::IDENTITY, &mut palette);
    assert_eq!(
        palette,
        [Mat4::from(translation(40.0)), Mat4::from(translation(39.0))]
    );
    // A failed authoritative pose cannot be reconstructed from partially synced ECS joints.
    world
        .get_mut::<SkinPoseBuffer3d>(owner)
        .unwrap()
        .pose_mut()
        .mutate_locals_all(|locals| locals[1].translation.x = f32::NAN);
    write_presentation_palette(&skin, &world, Mat4::IDENTITY, &mut palette);
    assert!(palette.is_empty());
    {
        let joint = presentation_joint_worlds(&skin, &world, Some(mesh), &mut scratch);
        assert_eq!((joint(0), joint(1)), (None, None));
    }
    world
        .entity_mut(owner)
        .insert(buffer.clone().with_ecs_sync_palette_joints([1]));
    world.entity_mut(shoulder).remove::<GlobalTransform>();
    let mut stale = CameraPresentationPoses::default();
    stale.insert_pose(shoulder, ik);
    world.insert_resource(stale);
    write_presentation_palette(&skin, &world, Mat4::IDENTITY, &mut palette);
    assert_eq!(
        palette,
        [Mat4::from(translation(11.0)), Mat4::from(translation(10.0))]
    );

    // Manual same-entity binding, no ECS joints, and a second frame with only the buffer changed.
    world.despawn(hand);
    buffer.clear_ecs_sync_joints();
    world.entity_mut(mesh).insert(buffer);
    for x in [4.0, 6.0] {
        world
            .get_mut::<SkinPoseBuffer3d>(mesh)
            .unwrap()
            .pose_mut()
            .mutate_locals_all(|locals| locals[1].translation.x = x);
        crate::DECODE_ALLOCATIONS.with(|count| count.set(Some(0)));
        write_presentation_palette_with_scratch(
            &local,
            &world,
            Some(mesh),
            Mat4::from(translation(-8.0)),
            &mut scratch,
            &mut palette,
        );
        let allocations = crate::DECODE_ALLOCATIONS.with(|count| count.take());
        assert_eq!(allocations, Some(0));
        assert_eq!(palette, [Mat4::from(translation(x - 2.0)), Mat4::IDENTITY]);
    }
}

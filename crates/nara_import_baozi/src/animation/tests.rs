use super::*;
use nara_core::{Quat, Vec3};

fn glb(json: &[u8], mut bin: Vec<u8>) -> Vec<u8> {
    let mut json = json.to_vec();
    json.resize(json.len().next_multiple_of(4), b' ');
    bin.resize(bin.len().next_multiple_of(4), 0);
    let mut out = b"glTF".to_vec();
    out.extend(2_u32.to_le_bytes());
    out.extend(((28 + json.len() + bin.len()) as u32).to_le_bytes());
    for (kind, chunk) in [(b"JSON", json), (b"BIN\0", bin)] {
        out.extend((chunk.len() as u32).to_le_bytes());
        out.extend(kind);
        out.extend(chunk);
    }
    out
}

fn test_meta() -> nara_asset::AssetMeta {
    nara_asset::AssetMeta::from_ron(
        r#"(id: "036d94a6-5967-11ed-aebe-0242ac120002", importer: "nara.baozi", settings: ())"#,
    )
    .unwrap()
}

/// Builds a skinned + morphed glTF 2.0 GLB whose animated joint moves along glTF `+Z`
/// (`[0, 0, 2.0]`, which `ConvertSpace::wgpu()` rotates to WGPU `-Z` `[0, 0, -2.0]`) and
/// animates morph target 0 from `0.0 -> 0.75`.
fn skinned_morphed_plus_z_glb(two_clips: bool, with_negative_scale: bool) -> Vec<u8> {
    let mut bin = Vec::new();
    // View 0: POSITION (36 B)
    for v in [[0.0_f32, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]] {
        bin.extend(v.into_iter().flat_map(f32::to_le_bytes));
    }
    // View 1: NORMAL (36 B)
    for n in [[0.0_f32, 0.0, 1.0]; 3] {
        bin.extend(n.into_iter().flat_map(f32::to_le_bytes));
    }
    // View 2: JOINTS_0 (12 B)
    bin.extend([0_u8, 1, 0, 0].repeat(3));
    // View 3: WEIGHTS_0 (48 B)
    for w in [[0.5_f32, 0.5, 0.0, 0.0]; 3] {
        bin.extend(w.into_iter().flat_map(f32::to_le_bytes));
    }
    // View 4: Morph delta POSITION (36 B)
    for d in [[0.0_f32, 0.25, 0.0]; 3] {
        bin.extend(d.into_iter().flat_map(f32::to_le_bytes));
    }
    // View 5: Skin IBMs (2 * 64 = 128 B)
    for offset in [[0.0_f32, 0.0, 0.0], [0.0, -1.0, 0.0]] {
        let m = nara_core::Mat4::from_translation(Vec3::from_array(offset));
        bin.extend(m.to_cols_array().into_iter().flat_map(f32::to_le_bytes));
    }
    // View 6: times (3 keys: 0.0, 0.5, 1.0 -> 12 B)
    for t in [0.0_f32, 0.5, 1.0] {
        bin.extend(t.to_le_bytes());
    }
    // View 7: Clip 0 translation along glTF +Z (36 B) -> WGPU [0, 0, -2.0] at t=1.0
    for p in [[0.0_f32, 0.0, 0.0], [0.0, 0.0, 1.0], [0.0, 0.0, 2.0]] {
        bin.extend(p.into_iter().flat_map(f32::to_le_bytes));
    }
    // View 8: Clip 0 morph weight (12 B): 0.0 -> 0.375 -> 0.75
    for w in [0.0_f32, 0.375, 0.75] {
        bin.extend(w.to_le_bytes());
    }
    // View 9: Clip 1 translation along glTF +X (36 B) -> WGPU [-1.5, 0, 0] at t=1.0
    for p in [[0.0_f32, 0.0, 0.0], [0.75, 0.0, 0.0], [1.5, 0.0, 0.0]] {
        bin.extend(p.into_iter().flat_map(f32::to_le_bytes));
    }
    // View 10: Optional negative scale channel (36 B)
    let s_end = if with_negative_scale { -1.0_f32 } else { 1.0 };
    for s in [[1.0_f32, 1.0, 1.0], [1.0, 1.0, 1.0], [s_end, 1.0, 1.0]] {
        bin.extend(s.into_iter().flat_map(f32::to_le_bytes));
    }
    assert_eq!(bin.len(), 428);

    let scale_sampler = if with_negative_scale {
        r#",{"input":6,"output":10}"#
    } else {
        ""
    };
    let scale_channel = if with_negative_scale {
        r#",{"sampler":2,"target":{"node":1,"path":"scale"}}"#
    } else {
        ""
    };
    let clip_1 = if two_clips {
        r#",{"name":"Strafe","samplers":[{"input":6,"output":9}],"channels":[{"sampler":0,"target":{"node":1,"path":"translation"}}]}"#
    } else {
        ""
    };
    let json = format!(
        r#"{{
          "asset":{{"version":"2.0"}},
          "scene":0,
          "scenes":[{{"nodes":[0,1]}}],
          "nodes":[
            {{"name":"Avatar","mesh":0,"skin":0}},
            {{"name":"RootJoint","children":[2],"translation":[0,0,0]}},
            {{"name":"ChildJoint","translation":[0,1,0]}}
          ],
          "skins":[{{"name":"Rig","joints":[1,2],"inverseBindMatrices":5}}],
          "meshes":[{{
            "name":"Body",
            "weights":[0.0],
            "primitives":[{{
              "attributes":{{"POSITION":0,"NORMAL":1,"JOINTS_0":2,"WEIGHTS_0":3}},
              "targets":[{{"POSITION":4}}]
            }}]
          }}],
          "animations":[
            {{
              "name":"ForwardStep",
              "samplers":[{{"input":6,"output":7}},{{"input":6,"output":8}}{scale_sampler}],
              "channels":[
                {{"sampler":0,"target":{{"node":1,"path":"translation"}}}},
                {{"sampler":1,"target":{{"node":0,"path":"weights"}}}}{scale_channel}
              ]
            }}{clip_1}
          ],
          "buffers":[{{"byteLength":428}}],
          "bufferViews":[
            {{"buffer":0,"byteOffset":0,"byteLength":36}},
            {{"buffer":0,"byteOffset":36,"byteLength":36}},
            {{"buffer":0,"byteOffset":72,"byteLength":12,"byteStride":4}},
            {{"buffer":0,"byteOffset":84,"byteLength":48}},
            {{"buffer":0,"byteOffset":132,"byteLength":36}},
            {{"buffer":0,"byteOffset":168,"byteLength":128}},
            {{"buffer":0,"byteOffset":296,"byteLength":12}},
            {{"buffer":0,"byteOffset":308,"byteLength":36}},
            {{"buffer":0,"byteOffset":344,"byteLength":12}},
            {{"buffer":0,"byteOffset":356,"byteLength":36}},
            {{"buffer":0,"byteOffset":392,"byteLength":36}}
          ],
          "accessors":[
            {{"bufferView":0,"componentType":5126,"count":3,"type":"VEC3","min":[0,0,0],"max":[1,1,0]}},
            {{"bufferView":1,"componentType":5126,"count":3,"type":"VEC3"}},
            {{"bufferView":2,"componentType":5121,"count":3,"type":"VEC4"}},
            {{"bufferView":3,"componentType":5126,"count":3,"type":"VEC4"}},
            {{"bufferView":4,"componentType":5126,"count":3,"type":"VEC3","min":[0,0.25,0],"max":[0,0.25,0]}},
            {{"bufferView":5,"componentType":5126,"count":2,"type":"MAT4"}},
            {{"bufferView":6,"componentType":5126,"count":3,"type":"SCALAR","min":[0],"max":[1]}},
            {{"bufferView":7,"componentType":5126,"count":3,"type":"VEC3"}},
            {{"bufferView":8,"componentType":5126,"count":3,"type":"SCALAR"}},
            {{"bufferView":9,"componentType":5126,"count":3,"type":"VEC3"}},
            {{"bufferView":10,"componentType":5126,"count":3,"type":"VEC3"}}
          ]
        }}"#
    );
    glb(json.as_bytes(), bin)
}

#[test]
fn skinned_gltf_emits_wgpu_minus_z_pclip_and_typed_clips_alongside_npan() {
    use nara_animation::SkeletalClipAsset;
    use nara_asset::{AssetSourcePath, model::ModelAsset};

    let bytes = skinned_morphed_plus_z_glb(false, false);
    let meta = test_meta();
    let path = AssetSourcePath::new("characters/runner.glb").unwrap();
    let ctx = ImportContext::new(&meta, "pc").with_source_path(&path);
    let report = crate::import_with_report(&bytes, &ctx).unwrap();

    let model = ModelAsset::from_cooked(&report.bundle.primary().bytes).unwrap();
    assert_eq!(model.animation_clips().len(), 1);
    assert_eq!(model.typed_clips().len(), 1);
    let typed = model.typed_clips()[0];
    assert_eq!(typed.kind, ModelClipKind::SkeletalClip);
    assert_eq!(report.animations[0].skeletal_clip, Some(typed.product));
    assert!(
        report
            .bundle
            .primary()
            .dependencies
            .contains(&typed.product)
    );

    let product = report.bundle.get(typed.product).unwrap();
    assert_eq!(product.kind, NpakEntryKind::SkeletalClip);

    // Decode with both prepose::ClipView and nara_animation::SkeletalClipAsset.
    let view = prepose::ClipView::parse(&product.bytes).unwrap();
    let asset = SkeletalClipAsset::from_bytes(product.bytes.clone()).unwrap();
    assert_eq!(asset.joint_count(), 3); // Avatar, RootJoint, ChildJoint in DFS pre-order
    assert_eq!(asset.scalar_count(), 1); // Morph target 0
    assert!((asset.duration_secs_f64() - 1.0).abs() < 1e-4);

    // Verify WGPU coordinate space (-Z forward, NOT flipped back to +Z!).
    // Build the skeleton bind pose in DFS preorder from the cooked ModelAsset nodes.
    let rest_transforms = [
        prepose::Transform::IDENTITY,
        prepose::Transform::IDENTITY,
        prepose::Transform::new(Vec3::new(0.0, 1.0, 0.0), Quat::IDENTITY, Vec3::ONE),
    ];
    let rest_pose = prepose::LocalPose::from_transforms(&rest_transforms);
    let mut posed = vec![afterpose::Transform::IDENTITY; asset.joint_count()];
    let binding = prepose::ClipBinding::Identity {
        joint_count: asset.joint_count(),
    };
    asset
        .sample_into_afterpose(1.0, binding.as_ref(), Some(rest_pose.as_ref()), &mut posed)
        .unwrap();
    assert!(
        (posed[1].translation - Vec3::new(0.0, 0.0, -2.0)).length() < 1e-2,
        "expected RootJoint at WGPU -Z (0, 0, -2), got {:?}",
        posed[1].translation
    );
    // Unkeyed ChildJoint retains its rest translation (0, 1, 0) from SkeletonBindPose.
    assert!(
        (posed[2].translation - Vec3::new(0.0, 1.0, 0.0)).length() < 1e-4,
        "expected ChildJoint to preserve bind pose (0, 1, 0), got {:?}",
        posed[2].translation
    );
    let direct = view
        .sample_joint(asset.sample_time(1.0).unwrap(), 1, Some(rest_transforms[1]))
        .unwrap();
    assert!(
        (direct.translation - Vec3::new(0.0, 0.0, -2.0)).length() < 1e-2,
        "expected direct ClipView sample at WGPU -Z (0, 0, -2), got {:?}",
        direct.translation
    );

    // Verify morph weight scalar track round-tripped into PCLIP Section [6].
    let morph_w = asset.sample_scalar(1.0, 0).unwrap();
    assert!(
        (morph_w - 0.75).abs() < 1e-2,
        "expected morph weight ~0.75 at t=1.0, got {morph_w}"
    );
}

#[test]
fn diagnose_clip_surfaces_negative_scale_warnings_in_import_report() {
    use nara_asset::AssetSourcePath;

    let bytes = skinned_morphed_plus_z_glb(false, true);
    let meta = test_meta();
    let path = AssetSourcePath::new("characters/mirrored.glb").unwrap();
    let ctx = ImportContext::new(&meta, "pc").with_source_path(&path);
    let report = crate::import_with_report(&bytes, &ctx).unwrap();

    assert!(
        report.warnings.iter().any(|w| {
            matches!(
                w,
                ModelImportWarning::AnimationDiagnostic {
                    code: "nara.model.skeletal_negative_scale",
                    ..
                }
            )
        }),
        "expected diagnose_clip negative-scale warning in report: {:?}",
        report.warnings
    );
}

#[test]
fn pose_database_cook_and_decode_round_trips_in_wgpu_space() {
    use nara_animation::{
        AfterposePoseWriter, BulkChunkAsset, MountedChunkProvider, PoseDatabaseAsset,
        SkeletalClipAsset,
    };
    use nara_asset::AssetSourcePath;

    let bytes = skinned_morphed_plus_z_glb(true, false);
    let meta = test_meta();
    let path = AssetSourcePath::new("characters/bank.glb").unwrap();
    let ctx = ImportContext::new(&meta, "pc").with_source_path(&path);

    let cooked = cook_pose_database(
        &bytes,
        &ctx,
        Some(PoseDatabaseBudget {
            max_resident_bytes: 64 * 1024,
        }),
    )
    .unwrap();
    assert_eq!(cooked.database_product.kind, NpakEntryKind::PoseDatabase);
    assert!(cooked.database_product.bytes.starts_with(b"PDB0"));
    assert!(cooked.plan.is_some());
    assert_eq!(cooked.hot_clip_products.len(), 2);
    assert_eq!(cooked.database_product.dependencies.len(), 2);

    let db = PoseDatabaseAsset::from_bytes(cooked.database_product.bytes.clone()).unwrap();
    assert_eq!(db.clip_count(), 2);
    let hot0 = SkeletalClipAsset::from_bytes(cooked.hot_clip_products[0].bytes.clone()).unwrap();
    let hot1 = SkeletalClipAsset::from_bytes(cooked.hot_clip_products[1].bytes.clone()).unwrap();
    let mut provider = MountedChunkProvider::new();
    for chunk in &cooked.chunks {
        provider.mount(BulkChunkAsset::from_bytes(chunk.bytes.clone()).unwrap());
    }

    let rest_transforms = [
        prepose::Transform::IDENTITY,
        prepose::Transform::IDENTITY,
        prepose::Transform::new(Vec3::new(0.0, 1.0, 0.0), Quat::IDENTITY, Vec3::ONE),
    ];
    let rest_pose = prepose::LocalPose::from_transforms(&rest_transforms);
    let binding = prepose::ClipBinding::Identity {
        joint_count: hot0.joint_count(),
    };
    let mut pose0 = vec![afterpose::Transform::IDENTITY; hot0.joint_count()];
    let mut writer0 = AfterposePoseWriter(&mut pose0);
    db.view()
        .sample_pose_writer(
            0,
            hot0.view(),
            hot0.sample_time(1.0).unwrap(),
            binding.as_ref(),
            Some(rest_pose.as_ref()),
            &provider,
            &mut writer0,
        )
        .unwrap();
    assert!(
        (pose0[1].translation - Vec3::new(0.0, 0.0, -2.0)).length() < 2e-2,
        "expected PDB0 clip 0 RootJoint at WGPU -Z (0, 0, -2), got {:?}",
        pose0[1].translation
    );

    let mut pose1 = vec![afterpose::Transform::IDENTITY; hot1.joint_count()];
    let mut writer1 = AfterposePoseWriter(&mut pose1);
    db.view()
        .sample_pose_writer(
            1,
            hot1.view(),
            hot1.sample_time(1.0).unwrap(),
            binding.as_ref(),
            Some(rest_pose.as_ref()),
            &provider,
            &mut writer1,
        )
        .unwrap();
    assert!(
        (pose1[1].translation - Vec3::new(-1.5, 0.0, 0.0)).length() < 2e-2,
        "expected PDB0 clip 1 RootJoint at WGPU -X (-1.5, 0, 0), got {:?}",
        pose1[1].translation
    );

    // Also verify hot-anchor fallback with zero mounted bulk chunks still decodes cleanly.
    let empty_provider = MountedChunkProvider::new();
    let mut fallback_pose = vec![afterpose::Transform::IDENTITY; hot0.joint_count()];
    let mut fallback_writer = AfterposePoseWriter(&mut fallback_pose);
    db.view()
        .sample_pose_writer(
            0,
            hot0.view(),
            hot0.sample_time(1.0).unwrap(),
            binding.as_ref(),
            Some(rest_pose.as_ref()),
            &empty_provider,
            &mut fallback_writer,
        )
        .unwrap();
    assert!(
        (fallback_pose[1].translation - Vec3::new(0.0, 0.0, -2.0)).length() < 5e-2,
        "expected PDB0 hot fallback RootJoint near WGPU -Z, got {:?}",
        fallback_pose[1].translation
    );

    // Also verify default-config cooking without an explicit budget.
    let unbudgeted = cook_pose_database(&bytes, &ctx, None).unwrap();
    assert!(unbudgeted.plan.is_none());
    assert_eq!(
        PoseDatabaseAsset::from_bytes(unbudgeted.database_product.bytes)
            .unwrap()
            .clip_count(),
        2
    );
}

fn two_key_skinned_glb(end_time: f32, interpolation: &str, end_y: f32) -> Vec<u8> {
    let mut bin = Vec::new();
    // View 0: POSITION (36 B)
    for v in [[0.0_f32, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]] {
        bin.extend(v.into_iter().flat_map(f32::to_le_bytes));
    }
    // View 1: NORMAL (36 B)
    for n in [[0.0_f32, 0.0, 1.0]; 3] {
        bin.extend(n.into_iter().flat_map(f32::to_le_bytes));
    }
    // View 2: JOINTS_0 (12 B)
    bin.extend([0_u8, 0, 0, 0].repeat(3));
    // View 3: WEIGHTS_0 (48 B)
    for w in [[1.0_f32, 0.0, 0.0, 0.0]; 3] {
        bin.extend(w.into_iter().flat_map(f32::to_le_bytes));
    }
    // View 4: IBM (64 B)
    bin.extend(
        nara_core::Mat4::IDENTITY
            .to_cols_array()
            .into_iter()
            .flat_map(f32::to_le_bytes),
    );
    // View 5: times (8 B)
    for t in [0.0_f32, end_time] {
        bin.extend(t.to_le_bytes());
    }
    // View 6: translations (24 B)
    for p in [[0.0_f32, 0.0, 0.0], [0.0, end_y, 0.0]] {
        bin.extend(p.into_iter().flat_map(f32::to_le_bytes));
    }
    assert_eq!(bin.len(), 228);

    let json = format!(
        r#"{{
          "asset":{{"version":"2.0"}},
          "scene":0,
          "scenes":[{{"nodes":[0,1]}}],
          "nodes":[
            {{"name":"Mesh","mesh":0,"skin":0}},
            {{"name":"Root","translation":[0,0,0]}}
          ],
          "skins":[{{"name":"Rig","joints":[1],"inverseBindMatrices":4}}],
          "meshes":[{{"primitives":[{{"attributes":{{"POSITION":0,"NORMAL":1,"JOINTS_0":2,"WEIGHTS_0":3}}}}]}}],
          "animations":[{{
            "name":"ShortClip",
            "samplers":[{{"input":5,"output":6,"interpolation":"{interpolation}"}}],
            "channels":[{{"sampler":0,"target":{{"node":1,"path":"translation"}}}}]
          }}],
          "buffers":[{{"byteLength":228}}],
          "bufferViews":[
            {{"buffer":0,"byteOffset":0,"byteLength":36}},
            {{"buffer":0,"byteOffset":36,"byteLength":36}},
            {{"buffer":0,"byteOffset":72,"byteLength":12,"byteStride":4}},
            {{"buffer":0,"byteOffset":84,"byteLength":48}},
            {{"buffer":0,"byteOffset":132,"byteLength":64}},
            {{"buffer":0,"byteOffset":196,"byteLength":8}},
            {{"buffer":0,"byteOffset":204,"byteLength":24}}
          ],
          "accessors":[
            {{"bufferView":0,"componentType":5126,"count":3,"type":"VEC3","min":[0,0,0],"max":[1,1,0]}},
            {{"bufferView":1,"componentType":5126,"count":3,"type":"VEC3"}},
            {{"bufferView":2,"componentType":5121,"count":3,"type":"VEC4"}},
            {{"bufferView":3,"componentType":5126,"count":3,"type":"VEC4"}},
            {{"bufferView":4,"componentType":5126,"count":1,"type":"MAT4"}},
            {{"bufferView":5,"componentType":5126,"count":2,"type":"SCALAR","min":[0],"max":[{end_time}]}},
            {{"bufferView":6,"componentType":5126,"count":2,"type":"VEC3"}}
          ]
        }}"#
    );
    glb(json.as_bytes(), bin)
}

#[test]
fn step_final_key_at_f32_point_one_sec_is_not_truncated_by_30hz_grid() {
    use nara_animation::{
        AfterposePoseWriter, BulkChunkAsset, MountedChunkProvider, PoseDatabaseAsset,
        SkeletalClipAsset,
    };
    use nara_asset::{AssetSourcePath, model::ModelAsset};

    // glTF FLOAT 0.1_f32 widens to 0.10000000149011612_f64, which exceeds 3/30 = 0.1_f64.
    let bytes = two_key_skinned_glb(0.1_f32, "STEP", 1.0);
    let meta = test_meta();
    let path = AssetSourcePath::new("characters/step_0_1.glb").unwrap();
    let ctx = ImportContext::new(&meta, "pc").with_source_path(&path);

    let report = crate::import_with_report(&bytes, &ctx).unwrap();
    let model = ModelAsset::from_cooked(&report.bundle.primary().bytes).unwrap();
    let pclip_ref = model.typed_clips()[0].product;
    let clip =
        SkeletalClipAsset::from_bytes(report.bundle.get(pclip_ref).unwrap().bytes.clone()).unwrap();
    let rest = prepose::LocalPose::from_transforms(&[
        prepose::Transform::IDENTITY,
        prepose::Transform::IDENTITY,
    ]);
    let binding = prepose::ClipBinding::Identity { joint_count: 2 };
    let mut posed = vec![afterpose::Transform::IDENTITY; 2];
    clip.sample_into_afterpose(
        clip.duration_secs_f64(),
        binding.as_ref(),
        Some(rest.as_ref()),
        &mut posed,
    )
    .unwrap();
    assert!(
        (posed[1].translation - Vec3::new(0.0, 1.0, 0.0)).length() < 1e-3,
        "STEP final key at 0.1_f32 must not be dropped, got {:?}",
        posed[1].translation
    );

    // Verify the same STEP final key survives PDB0 cooking as well.
    let cooked = cook_pose_database(&bytes, &ctx, None).unwrap();
    let db = PoseDatabaseAsset::from_bytes(cooked.database_product.bytes).unwrap();
    let hot = SkeletalClipAsset::from_bytes(cooked.hot_clip_products[0].bytes.clone()).unwrap();
    let mut provider = MountedChunkProvider::new();
    for chunk in &cooked.chunks {
        provider.mount(BulkChunkAsset::from_bytes(chunk.bytes.clone()).unwrap());
    }
    let mut db_posed = vec![afterpose::Transform::IDENTITY; 2];
    let mut writer = AfterposePoseWriter(&mut db_posed);
    db.view()
        .sample_pose_writer(
            0,
            hot.view(),
            hot.sample_time(hot.duration_secs_f64()).unwrap(),
            binding.as_ref(),
            Some(rest.as_ref()),
            &provider,
            &mut writer,
        )
        .unwrap();
    assert!(
        (db_posed[1].translation - Vec3::new(0.0, 1.0, 0.0)).length() < 1e-3,
        "PDB0 STEP final key at 0.1_f32 must not be dropped, got {:?}",
        db_posed[1].translation
    );
}

#[test]
fn short_0_01s_linear_clip_preserves_two_or_more_frames_and_exact_end_pose() {
    use nara_animation::SkeletalClipAsset;
    use nara_asset::{AssetSourcePath, model::ModelAsset};

    let bytes = two_key_skinned_glb(0.01_f32, "LINEAR", 1.0);
    let meta = test_meta();
    let path = AssetSourcePath::new("characters/short_10ms.glb").unwrap();
    let ctx = ImportContext::new(&meta, "pc").with_source_path(&path);

    let report = crate::import_with_report(&bytes, &ctx).unwrap();
    let model = ModelAsset::from_cooked(&report.bundle.primary().bytes).unwrap();
    let pclip_ref = model.typed_clips()[0].product;
    let clip =
        SkeletalClipAsset::from_bytes(report.bundle.get(pclip_ref).unwrap().bytes.clone()).unwrap();
    assert!(
        clip.logical_frames() >= 2,
        "0.01s clip must not collapse to 1 frame, got {}",
        clip.logical_frames()
    );
    assert!(
        (clip.duration_secs_f64() - 0.01).abs() < 1e-5,
        "expected ~0.01s duration, got {}",
        clip.duration_secs_f64()
    );

    let rest = prepose::LocalPose::from_transforms(&[
        prepose::Transform::IDENTITY,
        prepose::Transform::IDENTITY,
    ]);
    let binding = prepose::ClipBinding::Identity { joint_count: 2 };
    let mut posed = vec![afterpose::Transform::IDENTITY; 2];
    clip.sample_into_afterpose(0.01, binding.as_ref(), Some(rest.as_ref()), &mut posed)
        .unwrap();
    assert!(
        (posed[1].translation - Vec3::new(0.0, 1.0, 0.0)).length() < 1e-3,
        "expected exact end pose (0, 1, 0) at t=0.01s, got {:?}",
        posed[1].translation
    );
}

#[test]
fn multi_mesh_morph_clips_share_canonical_scalar_indices_across_pclip_and_pdb0() {
    use nara_animation::{PoseDatabaseAsset, SkeletalClipAsset};
    use nara_asset::{AssetSourcePath, model::ModelAsset};

    // 2 morphed mesh instances:
    //   Instance 0 ("Face"): 2 morph targets (default weights [0.1, 0.2]) -> canonical slots 0, 1
    //   Instance 1 ("Body"): 1 morph target  (default weight  [0.3])      -> canonical slot  2
    // Clip A ("FaceThenBody"): channels [Face, Body]
    // Clip B ("BodyThenFace"): channels [Body, Face] (reversed authoring order!)
    // Clip C ("BodyOnly"):     channels [Body]       (Face omitted -> must hold rest [0.1, 0.2])
    let mut bin = Vec::new();
    // View 0: POSITION (36 B)
    for v in [[0.0_f32, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]] {
        bin.extend(v.into_iter().flat_map(f32::to_le_bytes));
    }
    // View 1: NORMAL (36 B)
    for n in [[0.0_f32, 0.0, 1.0]; 3] {
        bin.extend(n.into_iter().flat_map(f32::to_le_bytes));
    }
    // View 2: JOINTS_0 (12 B)
    bin.extend([0_u8, 0, 0, 0].repeat(3));
    // View 3: WEIGHTS_0 (48 B)
    for w in [[1.0_f32, 0.0, 0.0, 0.0]; 3] {
        bin.extend(w.into_iter().flat_map(f32::to_le_bytes));
    }
    // View 4: Morph delta POSITION (36 B)
    for d in [[0.0_f32, 0.1, 0.0]; 3] {
        bin.extend(d.into_iter().flat_map(f32::to_le_bytes));
    }
    // View 5: IBM (64 B)
    bin.extend(
        nara_core::Mat4::IDENTITY
            .to_cols_array()
            .into_iter()
            .flat_map(f32::to_le_bytes),
    );
    // View 6: times [0.0, 1.0] (8 B)
    for t in [0.0_f32, 1.0] {
        bin.extend(t.to_le_bytes());
    }
    // View 7: Face weights (2 targets * 2 keys = 16 B): [0.1, 0.2] -> [0.8, 0.4]
    for w in [0.1_f32, 0.2, 0.8, 0.4] {
        bin.extend(w.to_le_bytes());
    }
    // View 8: Body weights (1 target * 2 keys = 8 B): [0.3] -> [0.9]
    for w in [0.3_f32, 0.9] {
        bin.extend(w.to_le_bytes());
    }
    assert_eq!(bin.len(), 264);

    let json = br#"{
      "asset":{"version":"2.0"},
      "scene":0,
      "scenes":[{"nodes":[0,1,2]}],
      "nodes":[
        {"name":"FaceNode","mesh":0,"skin":0},
        {"name":"BodyNode","mesh":1,"skin":0},
        {"name":"RootJoint"}
      ],
      "skins":[{"name":"Rig","joints":[2],"inverseBindMatrices":5}],
      "meshes":[
        {
          "name":"Face",
          "weights":[0.1,0.2],
          "primitives":[{
            "attributes":{"POSITION":0,"NORMAL":1,"JOINTS_0":2,"WEIGHTS_0":3},
            "targets":[{"POSITION":4},{"POSITION":4}]
          }]
        },
        {
          "name":"Body",
          "weights":[0.3],
          "primitives":[{
            "attributes":{"POSITION":0,"NORMAL":1,"JOINTS_0":2,"WEIGHTS_0":3},
            "targets":[{"POSITION":4}]
          }]
        }
      ],
      "animations":[
        {
          "name":"FaceThenBody",
          "samplers":[{"input":6,"output":7},{"input":6,"output":8}],
          "channels":[
            {"sampler":0,"target":{"node":0,"path":"weights"}},
            {"sampler":1,"target":{"node":1,"path":"weights"}}
          ]
        },
        {
          "name":"BodyThenFace",
          "samplers":[{"input":6,"output":8},{"input":6,"output":7}],
          "channels":[
            {"sampler":0,"target":{"node":1,"path":"weights"}},
            {"sampler":1,"target":{"node":0,"path":"weights"}}
          ]
        },
        {
          "name":"BodyOnly",
          "samplers":[{"input":6,"output":8}],
          "channels":[
            {"sampler":0,"target":{"node":1,"path":"weights"}}
          ]
        }
      ],
      "buffers":[{"byteLength":264}],
      "bufferViews":[
        {"buffer":0,"byteOffset":0,"byteLength":36},
        {"buffer":0,"byteOffset":36,"byteLength":36},
        {"buffer":0,"byteOffset":72,"byteLength":12,"byteStride":4},
        {"buffer":0,"byteOffset":84,"byteLength":48},
        {"buffer":0,"byteOffset":132,"byteLength":36},
        {"buffer":0,"byteOffset":168,"byteLength":64},
        {"buffer":0,"byteOffset":232,"byteLength":8},
        {"buffer":0,"byteOffset":240,"byteLength":16},
        {"buffer":0,"byteOffset":256,"byteLength":8}
      ],
      "accessors":[
        {"bufferView":0,"componentType":5126,"count":3,"type":"VEC3","min":[0,0,0],"max":[1,1,0]},
        {"bufferView":1,"componentType":5126,"count":3,"type":"VEC3"},
        {"bufferView":2,"componentType":5121,"count":3,"type":"VEC4"},
        {"bufferView":3,"componentType":5126,"count":3,"type":"VEC4"},
        {"bufferView":4,"componentType":5126,"count":3,"type":"VEC3","min":[0,0.1,0],"max":[0,0.1,0]},
        {"bufferView":5,"componentType":5126,"count":1,"type":"MAT4"},
        {"bufferView":6,"componentType":5126,"count":2,"type":"SCALAR","min":[0],"max":[1]},
        {"bufferView":7,"componentType":5126,"count":4,"type":"SCALAR"},
        {"bufferView":8,"componentType":5126,"count":2,"type":"SCALAR"}
      ]
    }"#;
    let bytes = glb(json, bin);
    let meta = test_meta();
    let path = AssetSourcePath::new("characters/multi_morph.glb").unwrap();
    let ctx = ImportContext::new(&meta, "pc").with_source_path(&path);

    let report = crate::import_with_report(&bytes, &ctx).unwrap();
    let model = ModelAsset::from_cooked(&report.bundle.primary().bytes).unwrap();
    assert_eq!(model.typed_clips().len(), 3);

    let expected = [
        ("FaceThenBody", [0.8_f32, 0.4, 0.9]),
        ("BodyThenFace", [0.8_f32, 0.4, 0.9]),
        ("BodyOnly", [0.1_f32, 0.2, 0.9]),
    ];
    for (idx, (label, expected_weights)) in expected.iter().enumerate() {
        let pclip_ref = model.typed_clips()[idx].product;
        let clip =
            SkeletalClipAsset::from_bytes(report.bundle.get(pclip_ref).unwrap().bytes.clone())
                .unwrap();
        assert_eq!(
            clip.scalar_count(),
            3,
            "{label} must expose all 3 canonical morph slots"
        );
        let mut out = [0.0_f32; 3];
        clip.sample_scalars(1.0, &mut out).unwrap();
        for slot in 0..3 {
            assert!(
                (out[slot] - expected_weights[slot]).abs() < 1e-2,
                "{label} slot {slot}: expected {}, got {}",
                expected_weights[slot],
                out[slot]
            );
        }
    }

    // Verify identical canonical scalar layout across all 3 clips in PDB0 as well.
    let cooked = cook_pose_database(&bytes, &ctx, None).unwrap();
    let db = PoseDatabaseAsset::from_bytes(cooked.database_product.bytes).unwrap();
    assert_eq!(db.clip_count(), 3);
    for (idx, (label, expected_weights)) in expected.iter().enumerate() {
        let hot =
            SkeletalClipAsset::from_bytes(cooked.hot_clip_products[idx].bytes.clone()).unwrap();
        assert_eq!(hot.scalar_count(), 3);
        let mut out = [0.0_f32; 3];
        hot.sample_scalars(1.0, &mut out).unwrap();
        for slot in 0..3 {
            assert!(
                (out[slot] - expected_weights[slot]).abs() < 1e-2,
                "PDB0 {label} slot {slot}: expected {}, got {}",
                expected_weights[slot],
                out[slot]
            );
        }
    }
}

#[test]
fn pclip_joint_indices_align_with_model_asset_dfs_preorder_and_multi_skin_palettes() {
    use nara_animation::SkeletalClipAsset;
    use nara_asset::{AssetSourcePath, model::ModelAsset};

    // Construct a multi-skin scene with non-DFS glTF node ordering AND a non-joint ancestor
    // (`Avatar` -> `Spacer` -> `RootJoint` -> `ChildJoint`, plus second skin on `CapeMesh`
    // referencing `[RootJoint, ChildJoint]`):
    //   glTF node 0: ChildJoint (child of 1, animated translation [0, 2, 0] -> [0, 3, 0])
    //   glTF node 1: RootJoint  (child of 2, animated translation [0, 1, 0] -> [0, 1, 2] -> WGPU [0, 1, -2])
    //   glTF node 2: Spacer     (child of 3, non-joint ancestor!)
    //   glTF node 3: Avatar     (root)
    //   glTF node 4: BodyMesh   (root, skin 0)
    //   glTF node 5: CapeMesh   (root, skin 1)
    let mut bin = Vec::new();
    // View 0: POSITION (36 B)
    for v in [[0.0_f32, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]] {
        bin.extend(v.into_iter().flat_map(f32::to_le_bytes));
    }
    // View 1: NORMAL (36 B)
    for n in [[0.0_f32, 0.0, 1.0]; 3] {
        bin.extend(n.into_iter().flat_map(f32::to_le_bytes));
    }
    // View 2: JOINTS_0 (12 B)
    bin.extend([0_u8, 1, 0, 0].repeat(3));
    // View 3: WEIGHTS_0 (48 B)
    for w in [[0.5_f32, 0.5, 0.0, 0.0]; 3] {
        bin.extend(w.into_iter().flat_map(f32::to_le_bytes));
    }
    // View 4: IBMs (2 * 64 = 128 B)
    for y in [-1.0_f32, -3.0] {
        let m = nara_core::Mat4::from_translation(Vec3::new(0.0, y, 0.0));
        bin.extend(m.to_cols_array().into_iter().flat_map(f32::to_le_bytes));
    }
    // View 5: times [0.0, 1.0] (8 B)
    for t in [0.0_f32, 1.0] {
        bin.extend(t.to_le_bytes());
    }
    // View 6: RootJoint translation (24 B): [0, 1, 0] -> [0, 1, 2] (WGPU [0, 1, -2])
    for p in [[0.0_f32, 1.0, 0.0], [0.0, 1.0, 2.0]] {
        bin.extend(p.into_iter().flat_map(f32::to_le_bytes));
    }
    // View 7: ChildJoint translation (24 B): [0, 2, 0] -> [0, 3, 0]
    for p in [[0.0_f32, 2.0, 0.0], [0.0, 3.0, 0.0]] {
        bin.extend(p.into_iter().flat_map(f32::to_le_bytes));
    }
    assert_eq!(bin.len(), 316);

    let json = br#"{
      "asset":{"version":"2.0"},
      "scene":0,
      "scenes":[{"nodes":[3,4,5]}],
      "nodes":[
        {"name":"ChildJoint","translation":[0,2,0]},
        {"name":"RootJoint","children":[0],"translation":[0,1,0]},
        {"name":"Spacer","children":[1],"translation":[0,0.5,0]},
        {"name":"Avatar","children":[2]},
        {"name":"BodyMesh","mesh":0,"skin":0},
        {"name":"CapeMesh","mesh":0,"skin":1}
      ],
      "skins":[
        {"name":"BodySkin","skeleton":3,"joints":[1,0],"inverseBindMatrices":4},
        {"name":"CapeSkin","joints":[1,0],"inverseBindMatrices":4}
      ],
      "meshes":[{"primitives":[{"attributes":{"POSITION":0,"NORMAL":1,"JOINTS_0":2,"WEIGHTS_0":3}}]}],
      "animations":[{
        "name":"MultiSkinMove",
        "samplers":[{"input":5,"output":6},{"input":5,"output":7}],
        "channels":[
          {"sampler":0,"target":{"node":1,"path":"translation"}},
          {"sampler":1,"target":{"node":0,"path":"translation"}}
        ]
      }],
      "buffers":[{"byteLength":316}],
      "bufferViews":[
        {"buffer":0,"byteOffset":0,"byteLength":36},
        {"buffer":0,"byteOffset":36,"byteLength":36},
        {"buffer":0,"byteOffset":72,"byteLength":12,"byteStride":4},
        {"buffer":0,"byteOffset":84,"byteLength":48},
        {"buffer":0,"byteOffset":132,"byteLength":128},
        {"buffer":0,"byteOffset":260,"byteLength":8},
        {"buffer":0,"byteOffset":268,"byteLength":24},
        {"buffer":0,"byteOffset":292,"byteLength":24}
      ],
      "accessors":[
        {"bufferView":0,"componentType":5126,"count":3,"type":"VEC3","min":[0,0,0],"max":[1,1,0]},
        {"bufferView":1,"componentType":5126,"count":3,"type":"VEC3"},
        {"bufferView":2,"componentType":5121,"count":3,"type":"VEC4"},
        {"bufferView":3,"componentType":5126,"count":3,"type":"VEC4"},
        {"bufferView":4,"componentType":5126,"count":2,"type":"MAT4"},
        {"bufferView":5,"componentType":5126,"count":2,"type":"SCALAR","min":[0],"max":[1]},
        {"bufferView":6,"componentType":5126,"count":2,"type":"VEC3"},
        {"bufferView":7,"componentType":5126,"count":2,"type":"VEC3"}
      ]
    }"#;
    let bytes = glb(json, bin);
    let meta = test_meta();
    let path = AssetSourcePath::new("characters/multi_skin.glb").unwrap();
    let ctx = ImportContext::new(&meta, "pc").with_source_path(&path);

    let report = crate::import_with_report(&bytes, &ctx).unwrap();
    let model = ModelAsset::from_cooked(&report.bundle.primary().bytes).unwrap();
    let pclip_ref = model.typed_clips()[0].product;
    let pclip =
        SkeletalClipAsset::from_bytes(report.bundle.get(pclip_ref).unwrap().bytes.clone()).unwrap();

    // Compute DFS preorder directly from ModelAsset::nodes() (matching scene.nodes_preorder()).
    let nodes = model.nodes();
    let mut children = vec![Vec::<usize>::new(); nodes.len()];
    let mut roots = Vec::<usize>::new();
    for (row, node) in nodes.iter().enumerate() {
        match node.parent {
            Some(parent) => children[parent as usize].push(row),
            None => roots.push(row),
        }
    }
    let mut dfs_preorder = Vec::with_capacity(nodes.len());
    let mut stack = Vec::new();
    for &root in roots.iter().rev() {
        stack.push(root);
    }
    while let Some(row) = stack.pop() {
        dfs_preorder.push(row);
        for &child in children[row].iter().rev() {
            stack.push(child);
        }
    }
    let mut node_to_pclip_joint = HashMap::new();
    for (joint_idx, &node_row) in dfs_preorder.iter().enumerate() {
        node_to_pclip_joint.insert(node_row as u32, joint_idx);
    }

    assert_eq!(pclip.joint_count(), dfs_preorder.len());
    let dfs_names: Vec<&str> = dfs_preorder
        .iter()
        .map(|&row| nodes[row].name.as_str())
        .collect();
    assert_eq!(
        dfs_names,
        [
            "Avatar",
            "Spacer",
            "RootJoint",
            "ChildJoint",
            "BodyMesh",
            "CapeMesh"
        ]
    );

    // Verify every ModelSkin::joints() entry maps unambiguously into PCLIP DFS joint indices.
    let body_skin = nodes
        .iter()
        .find(|n| n.name == "BodyMesh")
        .unwrap()
        .skin
        .as_ref()
        .unwrap();
    let cape_skin = nodes
        .iter()
        .find(|n| n.name == "CapeMesh")
        .unwrap()
        .skin
        .as_ref()
        .unwrap();
    for skin in [body_skin, cape_skin] {
        for &node_row in &skin.joints {
            assert!(node_to_pclip_joint.contains_key(&node_row));
        }
    }
    let root_node_row = nodes.iter().position(|n| n.name == "RootJoint").unwrap() as u32;
    let child_node_row = nodes.iter().position(|n| n.name == "ChildJoint").unwrap() as u32;
    assert!(body_skin.joints.contains(&root_node_row));
    assert!(body_skin.joints.contains(&child_node_row));
    assert!(cape_skin.joints.contains(&root_node_row));
    assert!(cape_skin.joints.contains(&child_node_row));

    // Sample PCLIP using the ModelAsset DFS rest pose and assert exact animated joint values
    // at the mapped PCLIP indices for RootJoint and ChildJoint.
    let rest_transforms: Vec<prepose::Transform> = dfs_preorder
        .iter()
        .map(|&row| {
            let (s, r, t) = nodes[row].local_transform.to_scale_rotation_translation();
            prepose::Transform::new(t, r, s)
        })
        .collect();
    let rest_pose = prepose::LocalPose::from_transforms(&rest_transforms);
    let binding = prepose::ClipBinding::Identity {
        joint_count: pclip.joint_count(),
    };
    let mut posed = vec![afterpose::Transform::IDENTITY; pclip.joint_count()];
    pclip
        .sample_into_afterpose(1.0, binding.as_ref(), Some(rest_pose.as_ref()), &mut posed)
        .unwrap();

    let root_joint = node_to_pclip_joint[&root_node_row];
    let child_joint = node_to_pclip_joint[&child_node_row];
    assert!(
        (posed[root_joint].translation - Vec3::new(0.0, 1.0, -2.0)).length() < 1e-2,
        "expected RootJoint at WGPU (0, 1, -2), got {:?}",
        posed[root_joint].translation
    );
    assert!(
        (posed[child_joint].translation - Vec3::new(0.0, 3.0, 0.0)).length() < 1e-2,
        "expected ChildJoint at (0, 3, 0), got {:?}",
        posed[child_joint].translation
    );
}

#[test]
fn non_ascending_sibling_children_preserve_scene_preorder_in_model_and_pclip() {
    use nara_animation::{CompiledSkinLayout, SkeletalClipAsset, SkinPoseBuffer3d};
    use nara_asset::{AssetSourcePath, model::ModelAsset};

    // Reproduces RiggedSimple.glb's non-ascending child order:
    // node 0: Root -> [1 (Armature)]
    // node 1: Armature -> [3 (Bone), 2 (Mesh)]  (non-ascending!)
    // node 2: Mesh (skinned with joints [3, 4])
    // node 3: Bone -> [4 (Bone.001)]
    // node 4: Bone.001 (ONLY node animated, translating +4m on +Y)
    // `scene.nodes_preorder()` is [0, 1, 3, 4, 2] so PCLIP track 3 is Bone.001 (NOT Bone!).
    let mut bin = Vec::new();
    for v in [[0.0_f32, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]] {
        for f in v {
            bin.extend(f.to_le_bytes());
        }
    }
    for n in [[0.0_f32, 0.0, 1.0]; 3] {
        for f in n {
            bin.extend(f.to_le_bytes());
        }
    }
    for j in [[0u8, 1, 0, 0]; 3] {
        bin.extend(j);
    }
    for w in [[0.5_f32, 0.5, 0.0, 0.0]; 3] {
        for f in w {
            bin.extend(f.to_le_bytes());
        }
    }
    let identity_mat: [f32; 16] = [
        1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
    ];
    for _ in 0..2 {
        for f in identity_mat {
            bin.extend(f.to_le_bytes());
        }
    }
    for t in [0.0_f32, 1.0] {
        bin.extend(t.to_le_bytes());
    }
    for p in [[0.0_f32, 1.0, 0.0], [0.0, 5.0, 0.0]] {
        for f in p {
            bin.extend(f.to_le_bytes());
        }
    }
    assert_eq!(bin.len(), 292);

    let json = br#"{
      "asset":{"version":"2.0"},
      "scene":0,
      "scenes":[{"nodes":[0]}],
      "nodes":[
        {"name":"Root","children":[1]},
        {"name":"Armature","children":[3,2]},
        {"name":"Mesh","mesh":0,"skin":0},
        {"name":"Bone","children":[4],"translation":[0,0.5,0]},
        {"name":"Bone.001","translation":[0,1,0]}
      ],
      "meshes":[{
        "name":"SimpleMesh",
        "primitives":[{"attributes":{"POSITION":0,"NORMAL":1,"JOINTS_0":2,"WEIGHTS_0":3}}]
      }],
      "skins":[{"joints":[3,4],"inverseBindMatrices":4}],
      "animations":[{
        "name":"LiftTip",
        "samplers":[{"input":5,"interpolation":"LINEAR","output":6}],
        "channels":[{"sampler":0,"target":{"node":4,"path":"translation"}}]
      }],
      "buffers":[{"byteLength":292}],
      "bufferViews":[
        {"buffer":0,"byteOffset":0,"byteLength":36},
        {"buffer":0,"byteOffset":36,"byteLength":36},
        {"buffer":0,"byteOffset":72,"byteLength":12,"byteStride":4},
        {"buffer":0,"byteOffset":84,"byteLength":48},
        {"buffer":0,"byteOffset":132,"byteLength":128},
        {"buffer":0,"byteOffset":260,"byteLength":8},
        {"buffer":0,"byteOffset":268,"byteLength":24}
      ],
      "accessors":[
        {"bufferView":0,"componentType":5126,"count":3,"type":"VEC3","min":[0,0,0],"max":[1,1,0]},
        {"bufferView":1,"componentType":5126,"count":3,"type":"VEC3"},
        {"bufferView":2,"componentType":5121,"count":3,"type":"VEC4"},
        {"bufferView":3,"componentType":5126,"count":3,"type":"VEC4"},
        {"bufferView":4,"componentType":5126,"count":2,"type":"MAT4"},
        {"bufferView":5,"componentType":5126,"count":2,"type":"SCALAR","min":[0],"max":[1]},
        {"bufferView":6,"componentType":5126,"count":2,"type":"VEC3"}
      ]
    }"#;
    let bytes = glb(json, bin);
    let meta = test_meta();
    let path = AssetSourcePath::new("characters/non_ascending_siblings.glb").unwrap();
    let ctx = ImportContext::new(&meta, "pc").with_source_path(&path);

    let report = crate::import_with_report(&bytes, &ctx).unwrap();
    let model = ModelAsset::from_cooked(&report.bundle.primary().bytes).unwrap();
    let names: Vec<&str> = model.nodes().iter().map(|n| n.name.as_str()).collect();
    assert_eq!(names, ["Root", "Armature", "Bone", "Bone.001", "Mesh"]);
    assert_eq!(model.nodes()[2].parent, Some(1));
    assert_eq!(model.nodes()[3].parent, Some(2));
    assert_eq!(model.nodes()[4].parent, Some(1));

    let mesh_skin = model.nodes()[4].skin.as_ref().unwrap();
    assert_eq!(mesh_skin.joints, [2, 3]);
    let skeleton = nara_asset::model::SkeletonAsset::from_cooked(
        &report.bundle.get(mesh_skin.skeleton).unwrap().bytes,
    )
    .unwrap();
    let pclip_ref = model.typed_clips()[0].product;
    let pclip =
        SkeletalClipAsset::from_bytes(report.bundle.get(pclip_ref).unwrap().bytes.clone()).unwrap();

    let layout =
        std::sync::Arc::new(CompiledSkinLayout::try_from_model_skin(&model, 0, &skeleton).unwrap());
    assert_eq!(layout.bone_count(), 5);
    for i in 0..5 {
        assert_eq!(layout.scene_node_to_dfs(i).unwrap().index(), i);
    }

    // Sample PCLIP into SkinPoseBuffer3d and verify Bone.001 (NOT Bone) moves.
    let mut buffer = SkinPoseBuffer3d::from_layout(std::sync::Arc::clone(&layout));
    let binding = layout.resolve_clip_binding(pclip.joint_count()).unwrap();
    buffer.sample_pclip(&pclip, 1.0, binding).unwrap();

    let bone_dfs = layout.scene_node_to_dfs(2).unwrap();
    let tip_dfs = layout.scene_node_to_dfs(3).unwrap();
    let bone_pos = buffer.pose().local(bone_dfs).translation;
    let tip_pos = buffer.pose().local(tip_dfs).translation;
    assert!(
        (bone_pos - Vec3::new(0.0, 0.5, 0.0)).length() < 1e-3,
        "Bone must remain at rest (0, 0.5, 0), got {bone_pos:?}"
    );
    assert!(
        (tip_pos - Vec3::new(0.0, 5.0, 0.0)).length() < 1e-2,
        "Bone.001 must receive animated translation (0, 5, 0), got {tip_pos:?}"
    );
}

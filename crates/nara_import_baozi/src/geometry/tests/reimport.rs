use nara_animation::PropertyAnimationClip;
use nara_asset::{
    AssetMeta,
    model::{Material3dAsset, named_animation_product, named_material_product},
};

use super::*;

const ALBEDO: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGNoaPj/HwAGggL/s75RMwAAAABJRU5ErkJggg==";
const DECOY: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGNQnnLvPwAFCAKV3I+Q+wAAAABJRU5ErkJggg==";
const BUFFER: &str = concat!(
    "AAAAAAAAAAAAAAAAAACAPwAAAAAAAAAAAAAAAAAAgD8AAAAAAAAAAAAAAAAAAIA/AAAAAAAAAAAAAIA/",
    "AAEAAAABAAAAAQAAAABAPwAAgD4AAAAAAAAAAAAAQD8AAIA+AAAAAAAAAAAAAEA/AACAPgAAAAAAAAAAAAAAAAAAgD8",
    "AAAAAAAAAAAAAAAAAAIA/AAAAQAAAQEA="
);

fn blender_gltf(reexport: bool) -> String {
    let shift = usize::from(reexport);
    let [root, armature, hips, spine, body_node, helmet_node, stand] =
        std::array::from_fn(|index| index + 2 * shift);
    let [position, uv, joints, weights, time, translation] =
        std::array::from_fn(|index| index + shift);
    let visor = shift + 1;
    let prepend = |entries: &str| {
        if reexport {
            format!("{entries},")
        } else {
            String::new()
        }
    };
    let buffer =
        format!(r#"{{"byteLength":152,"uri":"data:application/octet-stream;base64,{BUFFER}"}}"#);
    let decoy_scene = prepend(r#"{"nodes":[0]}"#);
    let decoy_root = if reexport { "0," } else { "" };
    let decoy_nodes =
        prepend(r#"{"name":"DecoyRoot","children":[1]},{"name":"DecoyChild","mesh":0,"skin":0}"#);
    let decoy_mesh = prepend(&format!(
        r#"{{"name":"DecoyMesh","primitives":[{{"attributes":{{"POSITION":0,"TEXCOORD_0":{uv},"JOINTS_0":{joints},"WEIGHTS_0":{weights}}},"material":0}}]}}"#,
    ));
    let decoy_clip = prepend(&format!(
        r#"{{"name":"DecoyClip","samplers":[{{"input":{time},"output":{translation}}}],
        "channels":[{{"sampler":0,"target":{{"node":0,"path":"translation"}}}}]}}"#,
    ));
    let decoy_skin = prepend(r#"{"name":"DecoySkin","skeleton":0,"joints":[0,1]}"#);
    let decoy_material =
        prepend(r#"{"name":"DecoyMat","pbrMetallicRoughness":{"baseColorTexture":{"index":0}}}"#);
    let decoy_image = prepend(&format!(
        r#"{{"name":"decoy.png","uri":"data:image/png;base64,{DECOY}"}}"#,
    ));
    let decoy_texture = prepend(r#"{"source":0,"sampler":0}"#);
    let decoy_sampler = prepend(r#"{"magFilter":9728}"#);
    let decoy_buffer = prepend(&buffer);
    let decoy_view = prepend(r#"{"buffer":0,"byteLength":36}"#);
    let decoy_accessor = prepend(
        r#"{"bufferView":0,"componentType":5126,"count":3,"type":"VEC3","min":[0,0,0],"max":[1,1,0]}"#,
    );
    format!(
        r#"{{
          "asset":{{"version":"2.0","generator":"Blender re-export fixture"}},
          "scene":{shift},"scenes":[{decoy_scene}{{"nodes":[{decoy_root}{root}]}}],
          "nodes":[{decoy_nodes}
            {{"name":"Root","children":[{armature},{body_node},{helmet_node},{stand}]}},
            {{"name":"Armature","children":[{hips}]}},
            {{"name":"Hips","children":[{spine}]}},
            {{"name":"Spine"}},
            {{"name":"BodyNode","mesh":{shift},"skin":{shift}}},
            {{"name":"HelmetNode","mesh":{visor}}},
            {{"name":"BodyStand","mesh":{shift}}}
          ],
          "meshes":[{decoy_mesh}
            {{"name":"Body","primitives":[{{"attributes":{{"POSITION":{position},"TEXCOORD_0":{uv},"JOINTS_0":{joints},"WEIGHTS_0":{weights}}},"material":{shift}}}]}},
            {{"name":"Helmet","primitives":[{{"attributes":{{"POSITION":{position},"TEXCOORD_0":{uv}}},"material":{visor}}}]}}
          ],
          "skins":[{decoy_skin}{{"name":"Rig","skeleton":{armature},"joints":[{hips},{spine}]}}],
          "animations":[{decoy_clip}
            {{"name":"Run","samplers":[{{"input":{time},"output":{translation}}}],
             "channels":[{{"sampler":0,"target":{{"node":{hips},"path":"translation"}}}}]}}
          ],
          "materials":[{decoy_material}
            {{"name":"Armor","pbrMetallicRoughness":{{"baseColorTexture":{{"index":{shift}}}}}}},
            {{"name":"Visor","pbrMetallicRoughness":{{"baseColorFactor":[0.25,0.5,1,1],"baseColorTexture":{{"index":{shift}}}}}}}
          ],
          "images":[{decoy_image}{{"name":"albedo.png","uri":"data:image/png;base64,{ALBEDO}"}}],
          "textures":[{decoy_texture}{{"source":{shift},"sampler":{shift}}}],
          "samplers":[{decoy_sampler}{{"magFilter":9729}}],
          "buffers":[{decoy_buffer}{buffer}],
          "bufferViews":[{decoy_view}
            {{"buffer":{shift},"byteLength":36}},
            {{"buffer":{shift},"byteOffset":36,"byteLength":24}},
            {{"buffer":{shift},"byteOffset":60,"byteLength":12,"byteStride":4}},
            {{"buffer":{shift},"byteOffset":72,"byteLength":48}},
            {{"buffer":{shift},"byteOffset":120,"byteLength":8}},
            {{"buffer":{shift},"byteOffset":128,"byteLength":24}}
          ],
          "accessors":[{decoy_accessor}
            {{"bufferView":{position},"componentType":5126,"count":3,"type":"VEC3","min":[0,0,0],"max":[1,1,0]}},
            {{"bufferView":{uv},"componentType":5126,"count":3,"type":"VEC2"}},
            {{"bufferView":{joints},"componentType":5121,"count":3,"type":"VEC4"}},
            {{"bufferView":{weights},"componentType":5126,"count":3,"type":"VEC4"}},
            {{"bufferView":{time},"componentType":5126,"count":2,"type":"SCALAR","min":[0],"max":[1]}},
            {{"bufferView":{translation},"componentType":5126,"count":2,"type":"VEC3"}}
          ]
        }}"#,
    )
}

fn import_blender(gltf: &str) -> ImportedBundle {
    import_model("assets/blender.gltf", gltf.as_bytes()).unwrap()
}

#[test]
fn sidecar_remaps_material_and_texture_without_baking_the_replaced_image() {
    const MATERIAL: &str = "0193a100-1111-7000-8000-000000000021";
    const IMAGE: &str = "0193a100-1111-7000-8000-000000000022";
    let meta = AssetMeta::from_ron(format!(
        r#"AssetMeta(id: "0193a100-1111-7000-8000-000000000001", importer: "nara.baozi", settings: (
            material_overrides: {{
                "material:name:Armor": (source: "{MATERIAL}", product: (kind: "primary")),
                "material:name:Renamed": (source: "{MATERIAL}", product: (kind: "primary")),
            }},
            texture_overrides: {{
                "image:srgb:name:albedo.png": (source: "{IMAGE}", product: (kind: "primary")),
                "image:srgb:name:renamed.png": (source: "{IMAGE}", product: (kind: "primary")),
            }},
        ))"#,
    ))
    .unwrap();
    let path = nara_asset::AssetSourcePath::new("assets/blender.gltf").unwrap();
    let ctx = ImportContext::new(&meta, "test").with_source_path(&path);
    let gltf = blender_gltf(false).replace(ALBEDO, "QUJDRA==");
    let report = crate::import_with_report(gltf.as_bytes(), &ctx).unwrap();
    let material_ref = AssetProductRef::primary(MATERIAL.parse().unwrap());
    let image_ref = AssetProductRef::primary(IMAGE.parse().unwrap());
    assert_eq!(report.material_slots["material:name:Armor"], material_ref);
    assert_eq!(
        report.texture_slots["image:srgb:name:albedo.png"],
        image_ref
    );
    assert!(
        report
            .warnings
            .contains(&ModelImportWarning::UnusedMaterialOverride {
                slot: "material:name:Renamed".into(),
            })
    );
    assert!(
        report
            .warnings
            .contains(&ModelImportWarning::UnusedTextureOverride {
                slot: "image:srgb:name:renamed.png".into(),
            })
    );
    let source = ctx.source_id();
    let visor = named_material_product(source, "Visor").unwrap();
    let model = ModelAsset::from_cooked(&report.bundle.primary().bytes).unwrap();
    for (node, material) in [("BodyNode", material_ref), ("HelmetNode", visor)] {
        let node = model.nodes().iter().find(|row| row.name == node).unwrap();
        assert_eq!(node.primitives[0].material, Some(material));
    }
    let visor = report.bundle.get(visor).unwrap();
    assert_eq!(visor.dependencies, [image_ref]);
    assert_eq!(
        Material3dAsset::from_cooked(&visor.bytes)
            .unwrap()
            .descriptor()
            .base_color_texture
            .as_ref()
            .unwrap()
            .texture
            .product_ref()
            .unwrap(),
        image_ref
    );
    assert!(report.bundle.primary().dependencies.contains(&material_ref));
    assert!(
        report
            .bundle
            .get(named_material_product(source, "Armor").unwrap())
            .is_none()
    );
    assert!(
        report
            .bundle
            .subproducts()
            .iter()
            .all(|product| product.kind != NpakEntryKind::Image)
    );
}

#[test]
fn sidecar_rejects_invalid_override_settings_before_decoding_the_source() {
    const TARGET: &str =
        r#"(source: "0193a100-1111-7000-8000-000000000021", product: (kind: "primary"))"#;
    for (settings, message) in [
        ("(unknown_field: 1)".into(), "unknown_field"),
        (format!(r#"(material_overrides: {{"material:name:Paint": {TARGET}, "material:name:Paint": {TARGET}}})"#), "duplicate material override slot"),
        (format!(r#"(texture_overrides: {{"image:srgb:gltf:0": {TARGET}, "image:srgb:gltf:0": {TARGET}}})"#), "duplicate texture override slot"),
        (format!(r#"(material_overrides: {{"": {TARGET}}})"#), "invalid material override slot"),
        (format!(r#"(material_overrides: {{"material:gltf:01": {TARGET}}})"#), "invalid material override slot"),
        (format!(r#"(texture_overrides: {{"image:srgb:name:\n": {TARGET}}})"#), "invalid texture override slot"),
        (format!(r#"(texture_overrides: {{"image:typo:name:albedo.png": {TARGET}}})"#), "invalid texture override slot"),
        (r#"(texture_overrides: {"image:srgb:gltf:0": (source: "not-a-uuid", product: (kind: "primary"))})"#.into(), "canonical UUID"),
        (r#"(material_overrides: {"material:gltf:0": (source: "00000000-0000-0000-0000-000000000000", product: (kind: "primary"))})"#.into(), "non-nil source identity"),
    ] {
        let meta = AssetMeta::from_ron(format!(
            r#"AssetMeta(id: "0193a100-1111-7000-8000-000000000001", importer: "nara.baozi", settings: {settings})"#,
        )).unwrap();
        let error = crate::import_with_report(b"", &ImportContext::new(&meta, "test")).unwrap_err();
        assert!(matches!(error, ImportError::Adapter(_)));
        assert!(error.to_string().contains(message), "{settings}: {error}");
    }
}

#[test]
fn blender_reexport_preserves_every_named_product_node_and_animation_target() {
    let original = import_report("assets/blender.gltf", blender_gltf(false).as_bytes());
    assert!(!original.warnings.iter().any(|warning| matches!(
        warning,
        ModelImportWarning::DuplicateMaterialName { .. }
            | ModelImportWarning::DuplicateNodeName { .. }
    )));
    let original = original.bundle;
    let reexported = import_blender(&blender_gltf(true));
    let source = original.primary().reference.source_id();
    let armor = named_material_product(source, "Armor").unwrap();
    let visor = named_material_product(source, "Visor").unwrap();
    let body = named_mesh_product(source, "Body", 0).unwrap();
    let skinned_body = named_skinned_mesh_product(source, "Body", 0).unwrap();
    let helmet = named_mesh_product(source, "Helmet", 0).unwrap();
    let rig = named_skeleton_product(source, "Rig").unwrap();
    let run = named_animation_product(source, "Run").unwrap();
    let run_skeletal = AssetProductRef::named(source, "skeletal_clip:name:Run").unwrap();
    let albedo = AssetProductRef::named(source, "image:srgb:name:albedo.png").unwrap();
    let expected_products = [
        (armor, NpakEntryKind::Material3d),
        (visor, NpakEntryKind::Material3d),
        (body, NpakEntryKind::Mesh),
        (skinned_body, NpakEntryKind::Mesh),
        (helmet, NpakEntryKind::Mesh),
        (rig, NpakEntryKind::Skeleton),
        (run, NpakEntryKind::PropertyAnimation),
        (albedo, NpakEntryKind::Image),
    ];
    // Skinned models also emit one PCLIP (`NpakEntryKind::SkeletalClip`) per animation clip.
    assert_eq!(original.subproducts().len(), expected_products.len() + 1);
    assert_eq!(reexported.subproducts().len(), expected_products.len() + 7);
    assert_eq!(
        original.get(run_skeletal).unwrap().kind,
        NpakEntryKind::SkeletalClip
    );
    assert_eq!(
        reexported.get(run_skeletal).unwrap().kind,
        NpakEntryKind::SkeletalClip
    );
    for (reference, kind) in expected_products {
        let before = original
            .get(reference)
            .unwrap_or_else(|| panic!("missing {reference}"));
        let after = reexported
            .get(reference)
            .unwrap_or_else(|| panic!("lost {reference}"));
        assert_eq!((before.kind, after.kind), (kind, kind));
        assert_eq!(before.bytes, after.bytes, "payload changed for {reference}");
        assert_eq!(before.dependencies, after.dependencies);
    }

    let armature_path = ["Root", "Armature"];
    let hips_path = ["Root", "Armature", "Hips"];
    let spine_path = ["Root", "Armature", "Hips", "Spine"];
    let armature = named_node_id(source, &armature_path).unwrap();
    let hips = named_node_id(source, &hips_path).unwrap();
    let spine = named_node_id(source, &spine_path).unwrap();
    for (bundle, decoy_nodes) in [(&original, 0), (&reexported, 2)] {
        let model = ModelAsset::from_cooked(&bundle.primary().bytes).unwrap();
        let paths: [&[&str]; 7] = [
            &["Root"],
            &armature_path,
            &hips_path,
            &spine_path,
            &["Root", "BodyNode"],
            &["Root", "HelmetNode"],
            &["Root", "BodyStand"],
        ];
        assert_eq!(model.nodes().len(), paths.len() + decoy_nodes);
        let node = |name| model.nodes().iter().find(|node| node.name == name).unwrap();
        for path in paths {
            let row = node(*path.last().unwrap());
            assert_eq!(row.id, named_node_id(source, path).unwrap(), "{path:?}");
            assert_eq!(
                row.parent.map(|parent| model.nodes()[parent as usize].id),
                named_node_id(source, &path[..path.len() - 1]),
            );
        }
        for (name, mesh, material) in [
            ("BodyNode", skinned_body, armor),
            ("HelmetNode", helmet, visor),
            ("BodyStand", body, armor),
        ] {
            assert_eq!(
                node(name).primitives,
                [ModelPrimitive {
                    mesh,
                    material: Some(material)
                }]
            );
        }
        let skin = node("BodyNode").skin.as_ref().unwrap();
        assert_eq!(skin.skeleton, rig);
        assert_eq!(
            skin.joints
                .iter()
                .map(|&row| model.nodes()[row as usize].id)
                .collect::<Vec<_>>(),
            [armature, hips, spine],
        );
        assert!(model.animation_clips().contains(&run));
        let clip = PropertyAnimationClip::from_cooked(&bundle.get(run).unwrap().bytes).unwrap();
        let [track] = clip.tracks() else {
            panic!("expected one Run track");
        };
        assert_eq!(track.target_child, Some(hips));
        for reference in [armor, visor] {
            let material =
                Material3dAsset::from_cooked(&bundle.get(reference).unwrap().bytes).unwrap();
            assert_eq!(
                material
                    .descriptor()
                    .base_color_texture
                    .as_ref()
                    .unwrap()
                    .texture
                    .product_ref()
                    .unwrap(),
                albedo
            );
        }
    }
}

#[test]
fn gltf_duplicate_names_never_claim_named_identities() {
    let gltf = blender_gltf(true)
        .replace("\"Armor\"", "\"Metal\"")
        .replace("\"Visor\"", "\"Metal\"")
        .replace("\"DecoyMesh\"", "\"Body\"")
        .replace("\"DecoySkin\"", "\"Rig\"")
        .replace("\"decoy.png\"", "\"albedo.png\"")
        .replace("\"BodyNode\"", "\"Bone\"")
        .replace("\"HelmetNode\"", "\"Bone\"");
    let report = import_report("assets/blender.gltf", gltf.as_bytes());
    let bundle = report.bundle;
    assert_eq!(bundle, import_blender(&gltf));
    let source = bundle.primary().reference.source_id();
    for key in [
        "material:gltf:1",
        "material:gltf:2",
        "mesh:gltf:0:0:skinned",
        "mesh:gltf:1:0",
        "mesh:gltf:1:0:skinned",
        "skeleton:gltf:0",
        "skeleton:gltf:1",
        "image:srgb:gltf:0",
        "image:srgb:gltf:1",
    ] {
        assert!(
            bundle
                .get(AssetProductRef::named(source, key).unwrap())
                .is_some(),
            "{key}"
        );
    }
    for reference in [
        named_material_product(source, "Metal"),
        named_mesh_product(source, "Body", 0),
        named_skinned_mesh_product(source, "Body", 0),
        named_skeleton_product(source, "Rig"),
        AssetProductRef::named(source, "image:srgb:name:albedo.png"),
    ] {
        assert!(bundle.get(reference.unwrap()).is_none());
    }
    let model = ModelAsset::from_cooked(&bundle.primary().bytes).unwrap();
    let ambiguous = named_node_id(source, &["Root", "Bone"]).unwrap();
    assert!(model.nodes().iter().all(|node| node.id != ambiguous));
    let meta = meta();
    let ctx = ImportContext::new(&meta, "test");
    let duplicates: Vec<_> = report
        .warnings
        .into_iter()
        .filter(|warning| {
            matches!(
                warning,
                ModelImportWarning::DuplicateMaterialName { .. }
                    | ModelImportWarning::DuplicateNodeName { .. }
            )
        })
        .collect();
    let materials = [1, 2].map(|ordinal| ModelImportWarning::DuplicateMaterialName {
        name: "Metal".to_owned(),
        count: 2,
        ordinal,
        product: Some(
            ctx.named_subproduct(&format!("material:gltf:{ordinal}"))
                .unwrap(),
        ),
    });
    let nodes = [6, 7].map(|ordinal| ModelImportWarning::DuplicateNodeName {
        name: "Bone".to_owned(),
        count: 2,
        ordinal,
        node: crate::node_id(&ctx, &format!("node:gltf:{ordinal}")).unwrap(),
    });
    assert_eq!(duplicates, [materials, nodes].concat());
    let bones: Vec<_> = model
        .nodes()
        .iter()
        .filter(|node| node.name == "Bone")
        .map(|node| node.id)
        .collect();
    assert_eq!(
        bones,
        ["node:gltf:6", "node:gltf:7"].map(|key| crate::node_id(&ctx, key).unwrap())
    );
}

#[test]
fn gltf_renaming_a_material_removes_its_old_named_product() {
    let before = import_blender(&blender_gltf(false));
    let after = import_blender(&blender_gltf(true).replace("\"Visor\"", "\"VisorV2\""));
    let source = before.primary().reference.source_id();
    let original = named_material_product(source, "Visor").unwrap();
    let renamed = named_material_product(source, "VisorV2").unwrap();
    assert_eq!(
        before.get(original).unwrap().bytes,
        after.get(renamed).unwrap().bytes
    );
    assert!(after.get(original).is_none());
}

#[test]
fn gltf_long_utf8_names_keep_their_exact_named_products() {
    let name = "  護甲/🦀:".repeat(256);
    let gltf = blender_gltf(false)
        .replace("\"Armor\"", &format!("\"{name}\""))
        .replace("\"Body\"", &format!("\"{name}\""))
        .replace("\"Rig\"", &format!("\"{name}\""))
        .replace("\"albedo.png\"", &format!("\"{name}\""));
    let bundle = import_blender(&gltf);
    let source = bundle.primary().reference.source_id();
    for reference in [
        named_material_product(source, &name),
        named_mesh_product(source, &name, 0),
        named_skinned_mesh_product(source, &name, 0),
        named_skeleton_product(source, &name),
        AssetProductRef::named(source, &format!("image:srgb:name:{name}")),
    ] {
        assert!(bundle.get(reference.unwrap()).is_some());
    }
}

#[test]
fn gltf_extra_placements_follow_their_parent_not_the_global_node_count() {
    let meta = meta();
    let ctx = ImportContext::new(&meta, "test");
    let parent = named_node_id(ctx.source_id(), &["Root", "BodyNode"]).unwrap();
    let expected = [0, 1]
        .map(|ordinal| crate::node_id(&ctx, &format!("node:instance:{parent}:{ordinal}")).unwrap());
    for reexport in [false, true] {
        let mut scene = prepared("blender.gltf", blender_gltf(reexport));
        let id = scene
            .scene
            .nodes_iter()
            .find(|(_, node)| node.name.as_deref() == Some("BodyNode"))
            .unwrap()
            .0;
        let helmet = scene
            .scene
            .meshes_iter()
            .find(|(_, mesh)| mesh.name.as_deref() == Some("Helmet"))
            .unwrap()
            .0;
        scene.scene.add_mesh_instance(id, helmet).unwrap();
        scene.scene.add_mesh_instance(id, helmet).unwrap();
        scene.scene.validate().unwrap();
        let (model, _) = encode_scene(&scene, "gltf");
        assert_eq!(model.nodes()[id.index()].id, parent);
        let placements: Vec<_> = model
            .nodes()
            .iter()
            .filter(|node| node.parent == Some(id.0))
            .map(|node| node.id)
            .collect();
        assert_eq!(placements, expected);
    }
}

#[test]
fn gltf_ambiguous_ancestor_disqualifies_unique_descendant_paths() {
    let gltf = r#"{
      "asset": {"version": "2.0"},
      "scene": 0,
      "scenes": [{"nodes": [0, 4, 5]}],
      "nodes": [
        {"name": "Root", "children": [1, 2]},
        {"name": "Bone", "children": [3]},
        {"name": "Bone"},
        {"name": "Leaf"},
        {"name": "Twin", "children": [6]},
        {"name": "Twin"},
        {"name": "Child"}
      ]
    }"#;
    let report = import_report("assets/blender.gltf", gltf.as_bytes());
    let bundle = report.bundle;
    let source = bundle.primary().reference.source_id();
    let meta = meta();
    let ctx = ImportContext::new(&meta, "test");
    let model = ModelAsset::from_cooked(&bundle.primary().bytes).unwrap();
    let by_ordinal = [
        named_node_id(source, &["Root"]).unwrap(),
        crate::node_id(&ctx, "node:gltf:1").unwrap(),
        crate::node_id(&ctx, "node:gltf:2").unwrap(),
        crate::node_id(&ctx, "node:gltf:3").unwrap(),
        crate::node_id(&ctx, "node:gltf:4").unwrap(),
        crate::node_id(&ctx, "node:gltf:5").unwrap(),
        crate::node_id(&ctx, "node:gltf:6").unwrap(),
    ];
    // ModelNode rows follow `scene.nodes_preorder()` ([0, 1, 3, 2, 4, 6, 5]) while keeping
    // stable glTF ordinal UUIDs unchanged.
    let expected_preorder = [
        by_ordinal[0],
        by_ordinal[1],
        by_ordinal[3],
        by_ordinal[2],
        by_ordinal[4],
        by_ordinal[6],
        by_ordinal[5],
    ];
    let actual: Vec<_> = model.nodes().iter().map(|node| node.id).collect();
    assert_eq!(actual, expected_preorder);
    assert_ne!(
        actual[2],
        named_node_id(source, &["Root", "Bone", "Leaf"]).unwrap()
    );
    assert_ne!(
        actual[5],
        named_node_id(source, &["Twin", "Child"]).unwrap()
    );
    let fallbacks: Vec<_> = report
        .warnings
        .into_iter()
        .filter(|warning| matches!(warning, ModelImportWarning::NodePathFallback { .. }))
        .collect();
    assert_eq!(
        fallbacks,
        [("Leaf", 3, 1), ("Child", 6, 4)].map(|(name, ordinal, ancestor)| {
            ModelImportWarning::NodePathFallback {
                name: name.to_owned(),
                ordinal,
                node: by_ordinal[ordinal as usize],
                ancestor: by_ordinal[ancestor],
            }
        })
    );
}

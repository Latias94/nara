use nara_asset::{
    AssetImporter, AssetMeta, AssetSourcePath, ImportedBundle,
    model::{MeshAsset, ModelAsset, SkeletonAsset},
};
use nara_core::{Vec2, Vec3};

use crate::{ModelImportReport, import_with_report};

use super::*;

mod reimport;

fn meta() -> AssetMeta {
    AssetMeta::from_ron(
        r#"(id: "036d94a6-5967-11ed-aebe-0242ac120002", importer: "nara.baozi", settings: ())"#,
    )
    .unwrap()
}

fn prepared(path: &str, source: impl AsRef<[u8]>) -> PreparedScene {
    let import = baozi::Importer::default()
        .read_bytes(path, source.as_ref())
        .unwrap();
    prepare(import.scene, import.format.id, &mut Vec::new()).unwrap()
}

fn import_glb(bytes: &[u8]) -> Result<ImportedBundle, ImportError> {
    import_model("assets/model.glb", bytes)
}

fn import_model(path: &str, bytes: &[u8]) -> Result<ImportedBundle, ImportError> {
    let path = AssetSourcePath::new(path).unwrap();
    let meta = meta();
    super::super::BaoziImporter.import(
        bytes,
        &ImportContext::new(&meta, "test").with_source_path(&path),
    )
}

fn import_report(path: &str, bytes: &[u8]) -> ModelImportReport {
    let path = AssetSourcePath::new(path).unwrap();
    let meta = meta();
    import_with_report(
        bytes,
        &ImportContext::new(&meta, "test").with_source_path(&path),
    )
    .unwrap()
}

fn encode_scene(prepared: &PreparedScene, format: &str) -> (ModelAsset, Vec<ImportedProduct>) {
    let scene = &prepared.scene;
    let meta = meta();
    let ctx = ImportContext::new(&meta, "test");
    let mut materials = HashMap::new();
    for (mesh, source) in scene.meshes_iter() {
        for (index, primitive) in source.primitives.iter().enumerate() {
            if let Some(id) = primitive.material {
                let reference = ctx
                    .named_subproduct(&format!("material:{}", id.index()))
                    .unwrap();
                materials.insert((mesh, index), reference);
            }
        }
    }
    let mut products = Vec::new();
    let EncodedGeometry { nodes, .. } = encode(
        prepared,
        format,
        &ctx,
        &crate::appearance::EncodedAppearance {
            materials,
            ..Default::default()
        },
        &BaoziImportSettings::default(),
        &mut products,
        &mut Vec::new(),
    )
    .unwrap();
    assert!(nodes.len() >= scene.nodes.len());
    for (orig_id, node) in scene.nodes_preorder().into_iter().zip(&nodes) {
        assert_eq!(
            node.name,
            scene[orig_id].name.as_deref().unwrap_or_default()
        );
    }
    (ModelAsset::new(nodes).unwrap(), products)
}

fn product(products: &[ImportedProduct], reference: AssetProductRef) -> &[u8] {
    &products
        .iter()
        .find(|product| product.reference == reference)
        .unwrap()
        .bytes
}

#[test]
fn gltf_rejects_a_sheared_node_matrix() {
    let source = br#"{
        "asset": {"version": "2.0"},
        "scene": 0,
        "scenes": [{"nodes": [0]}],
        "nodes": [{"matrix": [1,0,0,0, 1,1,0,0, 0,0,1,0, 0,0,0,1]}]
    }"#;
    let error = import_model("assets/sheared.gltf", source).unwrap_err();
    let message = error.to_string();
    for text in ["assets/sheared.gltf", "node 0 matrix", "contains shear"] {
        assert!(message.contains(text), "{message}");
    }
}

#[test]
fn obj_uses_nara_space_and_keeps_uv_seams_and_corner_normals() {
    let scene = prepared(
        "seam.obj",
        b"v 0 0 0\nv 1 0 0\nv 1 1 0\nv 0 1 0\n\
          vt 0 0.25\nvt 0.5 0.25\nvt 0.5 0.75\nvt 0 0.75\nvt 0.75 0.5\n\
          vn 0 0 1\nvn 0 1 0\nf 1/1/1 2/2/1 3/3/1 4/4/1\nf 1/5/2 3/3/2 4/4/2\n",
    );
    assert_eq!(scene.scene.space, SceneSpace::WGPU);
    let (model, products) = encode_scene(&scene, "obj");
    let primitive = model
        .nodes()
        .iter()
        .flat_map(|node| &node.primitives)
        .next()
        .unwrap();
    let mesh = MeshAsset::from_cooked(product(&products, primitive.mesh)).unwrap();
    assert_eq!(mesh.indices().len(), 9);
    let origin_attributes: Vec<_> = mesh
        .positions()
        .iter()
        .zip(mesh.attributes().tex_coords_0.as_ref().unwrap())
        .zip(mesh.attributes().normals.as_ref().unwrap())
        .filter_map(|((&position, &uv), &normal)| (position == Vec3::ZERO).then_some((uv, normal)))
        .collect();
    assert!(origin_attributes.contains(&(Vec2::new(0.0, 0.75), Vec3::Z)));
    assert!(origin_attributes.contains(&(Vec2::new(0.75, 0.5), Vec3::Y)));
}

#[test]
fn obj_object_rows_cannot_reuse_legacy_group_keys() {
    let bundle = import_model(
        "assets/grouped.obj",
        b"v 0 0 0\nv 1 0 0\nv 0 1 0\nv 1 1 0\nv 2 0 0\nv 2 1 0\n\
          o First\ng A\nf 1 2 3\ng B\nf 2 4 3\no Second\ng C\nf 2 5 6\n",
    )
    .unwrap();
    let model = ModelAsset::from_cooked(&bundle.primary().bytes).unwrap();
    let [first, second] = model.nodes() else {
        panic!("expected two OBJ objects");
    };
    assert_eq!(
        (first.name.as_str(), second.name.as_str()),
        ("First", "Second")
    );
    let meta = meta();
    let ctx = ImportContext::new(&meta, "test");
    assert_eq!(
        second.id,
        super::super::node_id(&ctx, "node:obj:1").unwrap()
    );
    assert_eq!(
        second.primitives[0].mesh,
        ctx.named_subproduct("mesh:obj:1:0").unwrap()
    );
    for legacy in ["mesh:0:0", "mesh:1:0"] {
        assert!(bundle.get(ctx.named_subproduct(legacy).unwrap()).is_none());
    }
    assert_ne!(second.id, super::super::node_id(&ctx, "node:1").unwrap());
}

#[test]
fn stl_without_space_metadata_keeps_its_authored_axes_and_scale() {
    let scene = prepared(
        "facet.stl",
        b"solid facet\nfacet normal 0 -0.8 0.6\nouter loop\n\
          vertex 0 0 0\nvertex 2 0 0\nvertex 0 3 4\n\
          endloop\nendfacet\nendsolid facet\n",
    );
    assert_eq!(scene.scene.space, SceneSpace::WGPU);
    let (model, products) = encode_scene(&scene, "stl");
    let primitive = model
        .nodes()
        .iter()
        .flat_map(|node| &node.primitives)
        .next()
        .unwrap();
    let mesh = MeshAsset::from_cooked(product(&products, primitive.mesh)).unwrap();
    assert_eq!(
        mesh.positions(),
        [Vec3::ZERO, 2.0 * Vec3::X, Vec3::new(0.0, 3.0, 4.0)]
    );
}

#[test]
fn glb_cooks_a_shared_mesh_and_palette_in_converted_model_space() {
    let scene = prepared("skin.glb", skinned_glb());
    let (model, products) = encode_scene(&scene, "gltf");
    let node = model
        .nodes()
        .iter()
        .find(|node| node.name == "Draw")
        .unwrap();
    let rigid = model
        .nodes()
        .iter()
        .find(|node| node.name == "Rigid")
        .unwrap();
    assert_eq!(Vec3::from(node.local_transform.translation), -5.0 * Vec3::X);
    let skin = node.skin.as_ref().unwrap();
    let names: Vec<_> = skin
        .joints
        .iter()
        .map(|&row| model.nodes()[row as usize].name.as_str())
        .collect();
    assert_eq!(names, ["Armature", "Root", "Spacer", "Tip"]);
    let skeleton = SkeletonAsset::from_cooked(product(&products, skin.skeleton)).unwrap();
    let [armature, root, spacer, tip] = skeleton.joints() else {
        panic!("expected four parent < child palette entries after ReorderSkinPalette")
    };
    assert_eq!(armature.parent, None);
    assert_eq!(
        Vec3::from(armature.local_transform.translation),
        Vec3::new(-4.0, 0.0, 0.0)
    );
    assert_eq!(
        Vec3::from(armature.inverse_bind.translation),
        Vec3::new(-1.0, 0.0, 0.0)
    );
    assert_eq!(root.parent, Some(0));
    assert_eq!(
        Vec3::from(root.local_transform.translation),
        Vec3::new(0.0, 2.0, 0.0)
    );
    assert_eq!(
        Vec3::from(root.inverse_bind.translation),
        Vec3::new(-1.0, -2.0, 0.0)
    );
    assert_eq!(spacer.parent, Some(1));
    assert_eq!(
        Vec3::from(spacer.local_transform.translation),
        Vec3::new(0.0, 0.0, -3.0)
    );
    assert_eq!(
        Vec3::from(spacer.inverse_bind.translation),
        Vec3::new(-1.0, -2.0, 3.0)
    );
    assert_eq!(tip.parent, Some(2));
    assert_eq!(
        Vec3::from(tip.local_transform.translation),
        Vec3::new(-1.0, 0.0, 0.0)
    );
    assert_eq!(
        Vec3::from(tip.inverse_bind.translation),
        Vec3::new(0.0, -2.0, 3.0)
    );

    let mesh = MeshAsset::from_cooked(product(&products, node.primitives[0].mesh)).unwrap();
    let rigid_mesh = MeshAsset::from_cooked(product(&products, rigid.primitives[0].mesh)).unwrap();
    assert_ne!(node.primitives[0].mesh, rigid.primitives[0].mesh);
    assert!(rigid.skin.is_none() && rigid_mesh.attributes().skin.is_none());
    assert_eq!(mesh.positions(), [Vec3::ZERO, Vec3::NEG_X, Vec3::Y]);
    assert_eq!(mesh.positions(), rigid_mesh.positions());
    assert_eq!(
        mesh.attributes().tex_coords_0.as_ref().unwrap()[0],
        Vec2::new(0.125, 0.25)
    );
    assert_eq!(
        mesh.attributes().normals.as_ref().unwrap(),
        &[Vec3::NEG_Z; 3]
    );
    let tangents = mesh.attributes().tangents.as_ref().unwrap();
    assert_eq!(tangents[0], Vec3::NEG_X.extend(1.0));
    let weights = &mesh.attributes().skin.as_ref().unwrap()[0];
    // Original Tip(slot 0, weight 0.25) and Root(slot 1, weight 0.75) remap to slots 3 and 1.
    assert_eq!(weights.joints, [3, 1, 0, 0]);
    assert_eq!(weights.weights, [0.25, 0.75, 0.0, 0.0]);
    mesh.validate_skin(&skeleton).unwrap();
}

#[test]
fn gltf_keeps_the_previous_hierarchy_depth_limit() {
    const DEPTH: usize = 300;
    let mut nodes: Vec<_> = (1..DEPTH)
        .map(|child| format!(r#"{{"children":[{child}]}}"#))
        .collect();
    nodes.push(r#"{"name":"Leaf"}"#.into());
    let source = format!(
        r#"{{"asset":{{"version":"2.0"}},"scenes":[{{"nodes":[0]}}],"scene":0,"nodes":[{}]}}"#,
        nodes.join(",")
    );
    let bundle = import_model("assets/deep.gltf", source.as_bytes()).unwrap();
    let model = ModelAsset::from_cooked(&bundle.primary().bytes).unwrap();
    assert_eq!(model.nodes().len(), DEPTH);
    let leaf = model.nodes().last().unwrap();
    assert_eq!(leaf.name, "Leaf");
    assert_eq!(leaf.parent, Some(DEPTH as u32 - 2));
    let meta = meta();
    let ctx = ImportContext::new(&meta, "test");
    assert_eq!(
        leaf.id,
        super::super::node_id(&ctx, &format!("node:gltf:{}", DEPTH - 1)).unwrap()
    );
}

#[test]
fn gltf_node_and_mesh_keys_follow_the_source_object_through_scene_selection() {
    let json = r#"{
      "asset":{"version":"2.0"}, "scene":SceneIndex,
      "scenes":[{"nodes":[1]},{"nodes":[1,0]}],
      "nodes":[{"name":"Other","mesh":0},{"name":"Stable","mesh":1}],
      "meshes":[
        {"primitives":[{"attributes":{"POSITION":0}}]},
        {"primitives":[{"attributes":{"POSITION":0}}]}
      ],
      "buffers":[{"byteLength":36}], "bufferViews":[{"buffer":0,"byteLength":36}],
      "accessors":[{"bufferView":0,"componentType":5126,"count":3,"type":"VEC3","min":[0,0,0],"max":[1,1,0]}]
    }"#;
    let buffer: Vec<_> = [Vec3::ZERO, Vec3::X, Vec3::Y]
        .into_iter()
        .flat_map(|position| position.to_array())
        .flat_map(f32::to_le_bytes)
        .collect();
    let meta = meta();
    let ctx = ImportContext::new(&meta, "test");
    let schema_key = ctx.named_subproduct("mesh:gltf:1:0").unwrap();
    let legacy_key = ctx.named_subproduct("mesh:0:0").unwrap();
    let node_uuid = named_node_id(ctx.source_id(), &["Stable"]).unwrap();
    for selected in ["0", "1"] {
        let bytes = glb(
            json.replace("SceneIndex", selected).as_bytes(),
            buffer.clone(),
        );
        let bundle = import_glb(&bytes).unwrap();
        let model = ModelAsset::from_cooked(&bundle.primary().bytes).unwrap();
        let row = model
            .nodes()
            .iter()
            .find(|node| node.name == "Stable")
            .unwrap();
        assert_eq!((row.id, row.primitives[0].mesh), (node_uuid, schema_key));
        assert!(bundle.get(schema_key).is_some());
        assert!(bundle.get(legacy_key).is_none());
    }
}

#[test]
fn gltf_animation_keys_use_names_only_when_unique_in_the_document() {
    let json = r#"{
      "asset":{"version":"2.0"}, "scene":SceneIndex,
      "scenes":[{"nodes":[1]},{"nodes":[1,0]}], "nodes":[{},{}],
      "buffers":[{"byteLength":32}],
      "bufferViews":[{"buffer":0,"byteLength":8},{"buffer":0,"byteOffset":8,"byteLength":24}],
      "accessors":[
        {"bufferView":0,"componentType":5126,"count":2,"type":"SCALAR","min":[0],"max":[1]},
        {"bufferView":1,"componentType":5126,"count":2,"type":"VEC3"}
      ],
      "animations":[
        {"name":"Idle","samplers":[{"input":0,"output":1}],
         "channels":[{"sampler":0,"target":{"node":0,"path":"translation"}}]},
        {"name":"Idle","samplers":[{"input":0,"output":1}],
         "channels":[{"sampler":0,"target":{"node":1,"path":"translation"}}]},
        {"name":"Lift","samplers":[{"input":0,"output":1}],
         "channels":[{"sampler":0,"target":{"node":1,"path":"translation"}}]}
      ]
    }"#;
    let buffer: Vec<_> = [0.0_f32, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0]
        .into_iter()
        .flat_map(f32::to_le_bytes)
        .collect();
    let meta = meta();
    let ctx = ImportContext::new(&meta, "test");
    let duplicate = ctx.named_subproduct("animation:gltf:1").unwrap();
    let unique = ctx.named_subproduct("animation:name:Lift").unwrap();
    let legacy = ctx.named_subproduct("animation:name:Idle").unwrap();
    for selected in ["0", "1"] {
        let bytes = glb(
            json.replace("SceneIndex", selected).as_bytes(),
            buffer.clone(),
        );
        let bundle = import_glb(&bytes).unwrap();
        let model = ModelAsset::from_cooked(&bundle.primary().bytes).unwrap();
        assert!(model.animation_clips().ends_with(&[duplicate, unique]));
        assert!(bundle.get(legacy).is_none());
    }
}

#[test]
fn animated_glb_cache_reimports_the_transform_binding_and_reuses_the_new_bundle() {
    use nara_animation::PropertyAnimationClip;
    use nara_asset::{ImporterRegistry, NpakEntryKind, cook::ImportCache};
    use nara_reflect::{ComponentFieldPath, ComponentTypeId};

    let directory = tempfile::tempdir().unwrap();
    let cache = ImportCache::new(directory.path()).unwrap();

    let source = glb(
        br#"{
          "asset":{"version":"2.0"}, "scene":0, "scenes":[{"nodes":[0]}], "nodes":[{}],
          "buffers":[{"byteLength":32}],
          "bufferViews":[{"buffer":0,"byteLength":8},{"buffer":0,"byteOffset":8,"byteLength":24}],
          "accessors":[
            {"bufferView":0,"componentType":5126,"count":2,"type":"SCALAR","min":[0],"max":[1]},
            {"bufferView":1,"componentType":5126,"count":2,"type":"VEC3"}
          ],
          "animations":[{"name":"Lift","samplers":[{"input":0,"output":1}],
            "channels":[{"sampler":0,"target":{"node":0,"path":"translation"}}]}]
        }"#,
        [0.0_f32, 1.0, 0.0, 0.0, 0.0, 0.0, 2.0, 0.0]
            .into_iter()
            .flat_map(f32::to_le_bytes)
            .collect(),
    );
    let meta = meta();
    let path = AssetSourcePath::new("assets/animated.glb").unwrap();
    let context = ImportContext::new(&meta, "pc").with_source_path(&path);
    let animation = context.named_subproduct("animation:name:Lift").unwrap();
    let retired_id = ComponentTypeId::new(concat!("nara.Transform", "3d"));
    let mut previous = ImporterRegistry::default();
    previous
        .register_adapter(
            crate::IMPORTER_ID,
            "nara.baozi.v0+baozi-0.2.2",
            move |bytes, ctx| {
                let bundle = crate::BaoziImporter.import(bytes, ctx)?;
                let mut products = bundle.subproducts().to_vec();
                let product = products
                    .iter_mut()
                    .find(|product| product.reference == animation)
                    .unwrap();
                let clip = PropertyAnimationClip::from_cooked(&product.bytes).unwrap();
                let mut tracks = clip.tracks().to_vec();
                tracks[0].component = retired_id.clone();
                product.bytes =
                    PropertyAnimationClip::new(clip.duration(), clip.mode(), tracks, Vec::new())
                        .unwrap()
                        .encode_cooked()
                        .unwrap();
                ImportedBundle::new(bundle.primary().clone(), products)
            },
        )
        .unwrap();
    assert!(
        !cache
            .get_or_import_bundle(&previous, &source, &context)
            .unwrap()
            .1
    );
    let (stale, hit) = cache
        .get_or_import_bundle(&previous, &source, &context)
        .unwrap();
    assert!(hit);
    let stale_clip =
        PropertyAnimationClip::from_cooked(&stale.get(animation).unwrap().bytes).unwrap();
    assert_eq!(
        stale_clip.tracks()[0].component.as_str(),
        concat!("nara.Transform", "3d")
    );

    let mut current = ImporterRegistry::default();
    crate::register(&mut current).unwrap();
    let (cold, hit) = cache
        .get_or_import_bundle(&current, &source, &context)
        .unwrap();
    assert!(!hit);
    let (warm, hit) = cache
        .get_or_import_bundle(&current, &source, &context)
        .unwrap();
    assert!(hit);
    assert_eq!(cold, warm);
    for bundle in [&cold, &warm] {
        let product = bundle.get(animation).unwrap();
        assert_eq!(product.kind, NpakEntryKind::PropertyAnimation);
        let clip = PropertyAnimationClip::from_cooked(&product.bytes).unwrap();
        let [track] = clip.tracks() else {
            panic!("expected one translation track")
        };
        assert_eq!(track.component.as_str(), "nara.Transform");
        assert_eq!(track.path, ComponentFieldPath::from_fields(["translation"]));
    }
}

#[test]
fn gltf_without_normals_cooks_flat_faces_and_ignores_authored_tangents() {
    let mut buffer = Vec::new();
    for position in [Vec3::ZERO, Vec3::X, Vec3::Y, Vec3::Z] {
        buffer.extend(position.to_array().into_iter().flat_map(f32::to_le_bytes));
    }
    for _ in 0..4 {
        buffer.extend(
            [1.0_f32, 0.0, 0.0, 1.0]
                .into_iter()
                .flat_map(f32::to_le_bytes),
        );
    }
    buffer.extend(
        [0_u16, 1, 2, 0, 3, 1]
            .into_iter()
            .flat_map(u16::to_le_bytes),
    );
    let json = br#"{
      "asset":{"version":"2.0"}, "scene":0, "scenes":[{"nodes":[0]}],
      "nodes":[{"mesh":0}], "buffers":[{"byteLength":124}],
      "bufferViews":[
        {"buffer":0,"byteOffset":0,"byteLength":48},
        {"buffer":0,"byteOffset":48,"byteLength":64},
        {"buffer":0,"byteOffset":112,"byteLength":12}
      ],
      "accessors":[
        {"bufferView":0,"componentType":5126,"count":4,"type":"VEC3","min":[0,0,0],"max":[1,1,1]},
        {"bufferView":1,"componentType":5126,"count":4,"type":"VEC4"},
        {"bufferView":2,"componentType":5123,"count":6,"type":"SCALAR"}
      ],
      "meshes":[{"primitives":[{"attributes":{"POSITION":0,"\u0054ANGENT":1},"indices":2}]}]
    }"#;
    let report = import_report("assets/model.glb", &glb(json, buffer));
    assert_eq!(
        report.warnings,
        [
            GeometryRepairKind::IgnoredTangentsWithoutNormals,
            GeometryRepairKind::SynthesizedFlatNormals
        ]
        .map(|kind| ModelImportWarning::GeometryRepair {
            mesh_ordinal: 0,
            primitive: 0,
            kind,
        })
    );
    let bundle = report.bundle;
    let model = ModelAsset::from_cooked(&bundle.primary().bytes).unwrap();
    let mesh = MeshAsset::from_cooked(
        &bundle
            .get(model.nodes()[0].primitives[0].mesh)
            .unwrap()
            .bytes,
    )
    .unwrap();
    let normals = mesh.attributes().normals.as_deref().unwrap();
    assert_eq!(&normals[..3], &[Vec3::NEG_Z; 3]);
    assert_eq!(&normals[3..], &[Vec3::Y; 3]);
    assert!(mesh.attributes().tangents.is_none());
}

#[test]
fn tangent_generation_falls_back_per_primitive_and_keeps_authored_tangents() {
    let buffer: Vec<u8> = [
        &[0.0_f32, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0][..],
        &[0.0, 0.0, 1.0, 0.0, 0.0, 1.0, 0.0, 0.0, 1.0],
        &[0.0, 0.0, 1.0, 0.0, 0.0, 1.0],
        &[0.5; 6],
        &[
            0.0, 1.0, 0.0, -1.0, 0.0, 1.0, 0.0, -1.0, 0.0, 1.0, 0.0, -1.0,
        ],
        &[0.0, 0.0, 1.0, 0.0, 0.0, -1.0, 0.0, 0.0, 1.0],
    ]
    .into_iter()
    .flatten()
    .flat_map(|value| value.to_le_bytes())
    .collect();
    let json = br#"{
      "asset":{"version":"2.0"}, "scene":0, "scenes":[{"nodes":[0]}],
      "nodes":[{"mesh":0}], "buffers":[{"byteLength":204}],
      "bufferViews":[
        {"buffer":0,"byteLength":36},
        {"buffer":0,"byteOffset":36,"byteLength":36},
        {"buffer":0,"byteOffset":72,"byteLength":24},
        {"buffer":0,"byteOffset":96,"byteLength":24},
        {"buffer":0,"byteOffset":120,"byteLength":48},
        {"buffer":0,"byteOffset":168,"byteLength":36}
      ],
      "accessors":[
        {"bufferView":0,"componentType":5126,"count":3,"type":"VEC3","min":[0,0,0],"max":[1,1,0]},
        {"bufferView":1,"componentType":5126,"count":3,"type":"VEC3"},
        {"bufferView":2,"componentType":5126,"count":3,"type":"VEC2"},
        {"bufferView":3,"componentType":5126,"count":3,"type":"VEC2"},
        {"bufferView":4,"componentType":5126,"count":3,"type":"VEC4"},
        {"bufferView":5,"componentType":5126,"count":3,"type":"VEC3"}
      ],
      "images":[{"uri":"data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGNoaPj/HwAGggL/s75RMwAAAABJRU5ErkJggg=="}],
      "textures":[{"source":0}], "materials":[{"normalTexture":{"index":0}}],
      "meshes":[{"primitives":[
        {"attributes":{"POSITION":0,"NORMAL":1,"TEXCOORD_0":2},"material":0},
        {"attributes":{"POSITION":0,"NORMAL":1,"TEXCOORD_0":3},"material":0},
        {"attributes":{"POSITION":0,"NORMAL":5,"TEXCOORD_0":2},"material":0},
        {"attributes":{"POSITION":0,"NORMAL":1,"TEXCOORD_0":3,"TANGENT":4},"material":0},
        {"attributes":{"POSITION":0,"NORMAL":1,"TEXCOORD_0":2},"material":0}
      ]}]
    }"#;
    let tangents = |json| {
        let report = import_report("assets/model.glb", &glb(json, buffer.clone()));
        let bundle = report.bundle;
        let model = ModelAsset::from_cooked(&bundle.primary().bytes).unwrap();
        let tangents = model.nodes()[0]
            .primitives
            .iter()
            .map(|primitive| {
                let mesh =
                    MeshAsset::from_cooked(&bundle.get(primitive.mesh).unwrap().bytes).unwrap();
                mesh.attributes().tangents.clone()
            })
            .collect::<Vec<_>>();
        (tangents, report.warnings)
    };
    let generated = Vec3::NEG_X.extend(1.0);
    let authored = Vec3::Y.extend(-1.0);
    let (prepared, warnings) = tangents(json.as_slice());
    assert_eq!(
        prepared,
        [
            Some(vec![generated; 3]),
            None,
            None,
            Some(vec![authored; 3]),
            Some(vec![generated; 3])
        ]
    );
    use GeometryRepairKind::{DerivativeTangentBasis, GeneratedTangents};
    assert_eq!(
        warnings
            .into_iter()
            .filter(|w| matches!(w, ModelImportWarning::GeometryRepair { .. }))
            .collect::<Vec<_>>(),
        [
            (0, GeneratedTangents),
            (1, DerivativeTangentBasis),
            (2, DerivativeTangentBasis),
            (4, GeneratedTangents)
        ]
        .map(|(primitive, kind)| ModelImportWarning::GeometryRepair {
            mesh_ordinal: 0,
            primitive,
            kind
        })
    );

    let (header, _) = std::str::from_utf8(json)
        .unwrap()
        .split_once(r#""primitives":["#)
        .unwrap();
    let singleton = format!(
        r#"{header}"primitives":[{{"attributes":{{"POSITION":0,"NORMAL":1,"TEXCOORD_0":3}},"material":0}}]}}]}}"#,
    );
    assert_eq!(tangents(singleton.as_bytes()).0, [None]);
}

#[test]
fn reports_baozi_warnings_with_their_original_locations() {
    let report = import_report(
        "assets/triangle.obj",
        b"v 0 0 0\nv 1 0 0\nv 0 1 0\nusemtl MissingPaint\nf 1 2 3\n",
    );
    let warning = report
        .warnings
        .iter()
        .find(|warning| warning.code() == "obj.material_missing")
        .unwrap();
    let ModelImportWarning::Baozi(diagnostic) = warning else {
        panic!("expected the original Baozi diagnostic: {warning:?}");
    };
    assert!(diagnostic.message.contains("MissingPaint"));
    let location = diagnostic.location.as_ref().unwrap();
    assert_eq!(
        location.path.as_ref().unwrap().as_str(),
        "assets/triangle.obj"
    );
    assert_eq!(location.line, Some(4));
}

#[test]
fn geometry_narrowing_accepts_underflow_and_rejects_non_finite_results() {
    let tiny = f64::from(f32::from_bits(1)) / 4.0;
    assert_eq!(
        narrow(tiny, "position").unwrap().to_bits(),
        0.0_f32.to_bits()
    );
    assert_eq!(
        narrow(-tiny, "position").unwrap().to_bits(),
        (-0.0_f32).to_bits()
    );
    for value in [2.0 * f64::from(f32::MAX), f64::INFINITY, f64::NAN] {
        assert!(
            narrow(value, "position")
                .unwrap_err()
                .to_string()
                .contains("outside Nara's f32 range")
        );
    }
}

#[test]
fn gltf_animation_sanitizes_sub_nanosecond_keys_while_encoder_guards_clock_collisions() {
    let buffer = [0.0_f32, 0.25e-9, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0]
        .into_iter()
        .flat_map(f32::to_le_bytes)
        .collect();
    let json = br#"{
      "asset":{"version":"2.0"}, "scene":0, "scenes":[{"nodes":[0]}], "nodes":[{}],
      "buffers":[{"byteLength":32}],
      "bufferViews":[{"buffer":0,"byteLength":8},{"buffer":0,"byteOffset":8,"byteLength":24}],
      "accessors":[
        {"bufferView":0,"componentType":5126,"count":2,"type":"SCALAR","min":[0],"max":[2.5e-10]},
        {"bufferView":1,"componentType":5126,"count":2,"type":"VEC3"}
      ],
      "animations":[{"samplers":[{"input":0,"output":1}],
                     "channels":[{"sampler":0,"target":{"node":0,"path":"translation"}}]}]
    }"#;
    // SanitizeAnimations::for_character().with_min_key_interval_sec(1e-9) pre-merges the
    // sub-nanosecond pair during geometry::prepare so import succeeds cleanly.
    let bundle = import_glb(&glb(json, buffer)).unwrap();
    let model = ModelAsset::from_cooked(&bundle.primary().bytes).unwrap();
    let clip_ref = model.animation_clips()[0];
    let clip =
        nara_animation::PropertyAnimationClip::from_cooked(&bundle.get(clip_ref).unwrap().bytes)
            .unwrap();
    assert_eq!(clip.tracks()[0].keyframes().len(), 1);
}

#[test]
fn reorder_skin_palette_splits_shared_mesh_with_distinct_products_and_valid_skeletons() {
    let mut buffer = Vec::new();
    // 3 positions (36 B)
    buffer.extend(
        [0.0_f32, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0]
            .into_iter()
            .flat_map(f32::to_le_bytes),
    );
    // 3 normals (36 B)
    buffer.extend(
        [0.0_f32, 0.0, 1.0, 0.0, 0.0, 1.0, 0.0, 0.0, 1.0]
            .into_iter()
            .flat_map(f32::to_le_bytes),
    );
    // JOINTS_0 (12 B): vertex 0..3 reference joint slot 0 (weight 0.25) & slot 1 (weight 0.75)
    buffer.extend([0_u8, 1, 0, 0].repeat(3));
    // WEIGHTS_0 (48 B)
    buffer.extend(
        [0.25_f32, 0.75, 0.0, 0.0]
            .repeat(3)
            .into_iter()
            .flat_map(f32::to_le_bytes),
    );
    // Skin 0 IBMs (128 B): [ChildA, RootA] (reversed parent order -> reordered to [RootA, ChildA])
    for translation in [Vec3::new(0.0, -2.0, 0.0), Vec3::new(0.0, -1.0, 0.0)] {
        buffer.extend(
            Mat4::from_translation(translation)
                .to_cols_array()
                .into_iter()
                .flat_map(f32::to_le_bytes),
        );
    }
    // Skin 1 IBMs (128 B): [RootB, ChildB] (already DFS pre-order -> unchanged [0, 1])
    for translation in [Vec3::new(0.0, -1.0, 0.0), Vec3::new(0.0, -2.0, 0.0)] {
        buffer.extend(
            Mat4::from_translation(translation)
                .to_cols_array()
                .into_iter()
                .flat_map(f32::to_le_bytes),
        );
    }
    assert_eq!(buffer.len(), 388);
    let json = br#"{
      "asset":{"version":"2.0"}, "scene":0, "scenes":[{"nodes":[0,1,2,4]}],
      "nodes":[
        {"name":"DrawA","mesh":0,"skin":0},
        {"name":"DrawB","mesh":0,"skin":1},
        {"name":"RootA","children":[3],"translation":[0,1,0]},
        {"name":"ChildA","translation":[0,1,0]},
        {"name":"RootB","children":[5],"translation":[0,1,0]},
        {"name":"ChildB","translation":[0,1,0]}
      ],
      "buffers":[{"byteLength":388}],
      "bufferViews":[
        {"buffer":0,"byteOffset":0,"byteLength":36},
        {"buffer":0,"byteOffset":36,"byteLength":36},
        {"buffer":0,"byteOffset":72,"byteLength":12,"byteStride":4},
        {"buffer":0,"byteOffset":84,"byteLength":48},
        {"buffer":0,"byteOffset":132,"byteLength":128},
        {"buffer":0,"byteOffset":260,"byteLength":128}
      ],
      "accessors":[
        {"bufferView":0,"componentType":5126,"count":3,"type":"VEC3","min":[0,0,0],"max":[1,1,0]},
        {"bufferView":1,"componentType":5126,"count":3,"type":"VEC3"},
        {"bufferView":2,"componentType":5121,"count":3,"type":"VEC4"},
        {"bufferView":3,"componentType":5126,"count":3,"type":"VEC4"},
        {"bufferView":4,"componentType":5126,"count":2,"type":"MAT4"},
        {"bufferView":5,"componentType":5126,"count":2,"type":"MAT4"}
      ],
      "skins":[
        {"name":"SkinA","joints":[3,2],"inverseBindMatrices":4},
        {"name":"SkinB","joints":[4,5],"inverseBindMatrices":5}
      ],
      "meshes":[{"name":"SharedBody","primitives":[{"attributes":{"POSITION":0,"NORMAL":1,"JOINTS_0":2,"WEIGHTS_0":3}}]}]
    }"#;
    let report = import_report("assets/shared_split.glb", &glb(json, buffer));
    // Authored logical mesh is counted once even after ReorderSkinPalette splits it.
    assert_eq!(report.lod0_triangles, 1);
    assert!(
        !report
            .warnings
            .iter()
            .any(|w| matches!(w, ModelImportWarning::DuplicateGeometry { .. })),
        "split clones of one authored mesh must not trigger DuplicateGeometry: {:?}",
        report.warnings
    );

    let model = ModelAsset::from_cooked(&report.bundle.primary().bytes).unwrap();
    let draw_a = model.nodes().iter().find(|n| n.name == "DrawA").unwrap();
    let draw_b = model.nodes().iter().find(|n| n.name == "DrawB").unwrap();
    let mesh_ref_a = draw_a.primitives[0].mesh;
    let mesh_ref_b = draw_b.primitives[0].mesh;
    assert_ne!(
        mesh_ref_a, mesh_ref_b,
        "diverging skin remaps must produce distinct cooked mesh products"
    );
    let mesh_a = MeshAsset::from_cooked(&report.bundle.get(mesh_ref_a).unwrap().bytes).unwrap();
    let mesh_b = MeshAsset::from_cooked(&report.bundle.get(mesh_ref_b).unwrap().bytes).unwrap();
    let skel_a = SkeletonAsset::from_cooked(
        &report
            .bundle
            .get(draw_a.skin.as_ref().unwrap().skeleton)
            .unwrap()
            .bytes,
    )
    .unwrap();
    let skel_b = SkeletonAsset::from_cooked(
        &report
            .bundle
            .get(draw_b.skin.as_ref().unwrap().skeleton)
            .unwrap()
            .bytes,
    )
    .unwrap();
    for (name, skel) in [("SkinA", &skel_a), ("SkinB", &skel_b)] {
        for (idx, joint) in skel.joints().iter().enumerate() {
            assert!(
                joint.parent.is_none_or(|parent| (parent as usize) < idx),
                "{name} joint {idx} violates parent < child: {joint:?}"
            );
        }
    }
    // SkinA reversed [ChildA, RootA] -> [RootA, ChildA], swapping vertex joint indices [0, 1] -> [1, 0].
    assert_eq!(
        mesh_a.attributes().skin.as_ref().unwrap()[0].joints,
        [1, 0, 0, 0]
    );
    // SkinB kept [RootB, ChildB], preserving vertex joint indices [0, 1].
    assert_eq!(
        mesh_b.attributes().skin.as_ref().unwrap()[0].joints,
        [0, 1, 0, 0]
    );
    mesh_a.validate_skin(&skel_a).unwrap();
    mesh_b.validate_skin(&skel_b).unwrap();
}

#[test]
fn skin_encode_folds_non_direct_ancestors_under_preserve_and_external_root() {
    use baozi::scene::{AuthoredTransform, Node, Skin};

    let mut scene = Scene::default();
    let mut push_node = |name: &str, parent: Option<NodeId>, translation: [f32; 3]| -> NodeId {
        let id = NodeId::new(scene.nodes.len() as u32);
        let mut node = Node::default();
        node.name = Some(name.into());
        node.parent = parent;
        node.transform = AuthoredTransform::Trs {
            translation: baozi::Vec3::new(translation[0], translation[1], translation[2]),
            rotation: baozi::Quat::IDENTITY,
            scale: baozi::Vec3::ONE,
        };
        scene.nodes.push(node);
        id
    };
    let ext = push_node("ExternalRoot", None, [10.0, 0.0, 0.0]);
    let root = push_node("JointRoot", Some(ext), [0.0, 2.0, 0.0]);
    let spacer = push_node("NonJointSpacer", Some(root), [0.0, 0.0, 3.0]);
    let tip = push_node("JointTip", Some(spacer), [1.0, 0.0, 0.0]);
    let mut skin = Skin::default();
    skin.name = Some("PreserveRig".into());
    skin.joints = vec![root, tip];
    skin.inverse_bind_matrices = vec![baozi::Mat4::IDENTITY, baozi::Mat4::IDENTITY];
    let meta = meta();
    let ctx = ImportContext::new(&meta, "test");
    let nodes: Vec<ModelNode> = scene
        .nodes_iter()
        .map(|(id, node)| ModelNode {
            id: super::super::node_id(&ctx, &format!("node:{}", id.index())).unwrap(),
            name: node.name.clone().unwrap_or_default(),
            parent: node.parent.map(|p| p.0),
            local_transform: affine(node.transform.to_matrix()).unwrap(),
            primitives: Vec::new(),
            skin: None,
            morph_weights: None,
            camera: None,
            light: None,
        })
        .collect();
    let mut products = Vec::new();
    let reference = ctx.named_subproduct("skeleton:preserve").unwrap();
    let node_to_model: Vec<u32> = (0..nodes.len() as u32).collect();
    let encoded = skin::encode(
        &scene,
        &skin,
        reference,
        &nodes,
        &node_to_model,
        &mut products,
    )
    .unwrap();
    let [j_root, j_tip] = encoded.asset.joints() else {
        panic!("expected two joints");
    };
    assert_eq!(j_root.parent, None);
    assert_eq!(
        Vec3::from(j_root.local_transform.translation),
        Vec3::new(10.0, 2.0, 0.0)
    );
    assert_eq!(j_tip.parent, Some(0));
    assert_eq!(
        Vec3::from(j_tip.local_transform.translation),
        Vec3::new(1.0, 0.0, 3.0)
    );
}

#[test]
fn gltf_skin_rejects_a_fifth_positive_influence_without_emitting_products() {
    let mut buffer = Vec::new();
    for position in [Vec3::ZERO, Vec3::X, Vec3::Y] {
        buffer.extend(position.to_array().into_iter().flat_map(f32::to_le_bytes));
    }
    for (joints, weights) in [
        ([0, 1, 2, 3], [0.125_f32, 0.25, 0.125, 0.25]),
        ([4, 0, 0, 0], [0.25, 0.0, 0.0, 0.0]),
    ] {
        buffer.extend(joints.repeat(3));
        buffer.extend(weights.repeat(3).into_iter().flat_map(f32::to_le_bytes));
    }
    let json = br#"{
      "asset":{"version":"2.0"}, "scene":0, "scenes":[{"nodes":[0]}],
      "nodes":[{"children":[1,2,3,4,5,6]},{"mesh":0,"skin":0},{},{},{},{},{}],
      "skins":[{"joints":[2,3,4,5,6]}],
      "buffers":[{"byteLength":156}],
      "bufferViews":[
        {"buffer":0,"byteOffset":0,"byteLength":36},
        {"buffer":0,"byteOffset":36,"byteLength":12,"byteStride":4},
        {"buffer":0,"byteOffset":48,"byteLength":48},
        {"buffer":0,"byteOffset":96,"byteLength":12,"byteStride":4},
        {"buffer":0,"byteOffset":108,"byteLength":48}
      ],
      "accessors":[
        {"bufferView":0,"componentType":5126,"count":3,"type":"VEC3","min":[0,0,0],"max":[1,1,0]},
        {"bufferView":1,"componentType":5121,"count":3,"type":"VEC4"},
        {"bufferView":2,"componentType":5126,"count":3,"type":"VEC4"},
        {"bufferView":3,"componentType":5121,"count":3,"type":"VEC4"},
        {"bufferView":4,"componentType":5126,"count":3,"type":"VEC4"}
      ],
      "meshes":[{"primitives":[{"attributes":{"POSITION":0,"JOINTS_0":1,"WEIGHTS_0":2,"JOINTS_1":3,"WEIGHTS_1":4}}]}]
    }"#;
    let bytes = glb(json, buffer);
    let source = meta();
    let path = AssetSourcePath::new("five-influences.glb").unwrap();
    let ctx = ImportContext::new(&source, "test").with_source_path(&path);
    let report = crate::preflight_gltf_bytes(&bytes, &ctx).unwrap();
    assert!(report.findings.iter().any(|f| f.subject == "WEIGHTS_1"
        && f.disposition == crate::PreflightDisposition::Convert
        && f.detail.contains("renormalize")
        && f.primitive_index == 0
        && f.material_slot == "material:gltf:default"));
    assert!(
        import_glb(&bytes)
            .unwrap_err()
            .to_string()
            .contains("four positive")
    );
    let scene = prepared("five-influences.glb", bytes);
    let meta = meta();
    let ctx = ImportContext::new(&meta, "test");
    let mut products = Vec::new();
    let error = encode(
        &scene,
        "gltf",
        &ctx,
        &Default::default(),
        &BaoziImportSettings::default(),
        &mut products,
        &mut Vec::new(),
    )
    .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("more than four positive joint influences"),
        "{error}"
    );
    assert!(products.is_empty());
}

fn skinned_glb() -> Vec<u8> {
    let mut buffer = Vec::new();
    let mut floats = |values: &[f32]| {
        buffer.extend(values.iter().flat_map(|value| value.to_le_bytes()));
    };
    floats(&[0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0]);
    floats(&[0.125, 0.25, 0.875, 0.25, 0.125, 0.75]);
    buffer.extend([0, 1, 1, 1].repeat(3));
    buffer.extend(
        [0.25_f32, 0.75, 0.0, 0.0]
            .repeat(3)
            .into_iter()
            .flat_map(f32::to_le_bytes),
    );
    for translation in [Vec3::new(0.0, -2.0, -3.0), Vec3::new(1.0, -2.0, 0.0)] {
        buffer.extend(
            Mat4::from_translation(translation)
                .to_cols_array()
                .into_iter()
                .flat_map(f32::to_le_bytes),
        );
    }
    assert_eq!(buffer.len(), 248);
    let json = br#"{
      "asset":{"version":"2.0"}, "scene":0, "scenes":[{"nodes":[0,1,5]}],
      "nodes":[
        {"name":"Draw","mesh":0,"skin":0,"translation":[5,0,0]},
        {"name":"Armature","children":[2],"translation":[4,0,0]},
        {"name":"Root","children":[3],"translation":[0,2,0]},
        {"name":"Spacer","children":[4],"translation":[0,0,3]},
        {"name":"Tip","translation":[1,0,0]},
        {"name":"Rigid","mesh":0}
      ],
      "buffers":[{"byteLength":248}],
      "bufferViews":[
        {"buffer":0,"byteOffset":0,"byteLength":36},
        {"buffer":0,"byteOffset":36,"byteLength":24},
        {"buffer":0,"byteOffset":60,"byteLength":12,"byteStride":4},
        {"buffer":0,"byteOffset":72,"byteLength":48},
        {"buffer":0,"byteOffset":120,"byteLength":128}
      ],
      "accessors":[
        {"bufferView":0,"componentType":5126,"count":3,"type":"VEC3","min":[0,0,0],"max":[1,1,0]},
        {"bufferView":1,"componentType":5126,"count":3,"type":"VEC2"},
        {"bufferView":2,"componentType":5121,"count":3,"type":"VEC4"},
        {"bufferView":3,"componentType":5126,"count":3,"type":"VEC4"},
        {"bufferView":4,"componentType":5126,"count":2,"type":"MAT4"}
      ],
      "images":[{"uri":"data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGNoaPj/HwAGggL/s75RMwAAAABJRU5ErkJggg=="}],
      "textures":[{"source":0}],
      "materials":[{"normalTexture":{"index":0}}],
      "skins":[{"joints":[4,2],"skeleton":1,"inverseBindMatrices":4}],
      "meshes":[{"primitives":[{"attributes":{"POSITION":0,"TEXCOORD_0":1,"JOINTS_0":2,"WEIGHTS_0":3},"material":0}]}]
    }"#;
    glb(json, buffer)
}

fn glb(json: &[u8], buffer: Vec<u8>) -> Vec<u8> {
    let mut json = json.to_vec();
    json.resize(json.len().next_multiple_of(4), b' ');
    let mut glb = b"glTF".to_vec();
    glb.extend(2_u32.to_le_bytes());
    glb.extend(((28 + json.len() + buffer.len()) as u32).to_le_bytes());
    for (kind, chunk) in [(b"JSON", json), (b"BIN\0", buffer)] {
        glb.extend((chunk.len() as u32).to_le_bytes());
        glb.extend(kind);
        glb.extend(chunk);
    }
    glb
}

#[test]
fn glb_checklist_attributes_images_extensions_and_explicit_downgrades() {
    use crate::{PreflightDisposition::*, preflight_gltf_bytes};
    let make = |format: u32| {
        let mut buffer = Vec::new();
        for v in [Vec3::ZERO, Vec3::X, Vec3::Y] {
            buffer.extend(v.to_array().into_iter().flat_map(f32::to_le_bytes));
        }
        for v in [Vec2::ZERO, Vec2::X, Vec2::Y] {
            buffer.extend(v.to_array().into_iter().flat_map(f32::to_le_bytes));
        }
        buffer.extend(crate::appearance::images::KTX2);
        for v in [format, 1, 1, 1, 0, 0, 1, 1, 0, 104, 92, 0, 0, 0, 0, 0, 0] {
            buffer.extend(v.to_le_bytes());
        }
        for v in [196u64, 4, 4] {
            buffer.extend(v.to_le_bytes());
        }
        for v in [
            92u32,
            0,
            0x0058_0002,
            if format == 37 {
                0x0001_0101
            } else {
                0x0002_0101
            },
            0,
            4,
            0,
        ] {
            buffer.extend(v.to_le_bytes());
        }
        for (channel, offset) in [(0, 0), (1, 8), (2, 16), (0x1f, 24)] {
            buffer.extend([offset, 0, 7, channel, 0, 0, 0, 0, 0, 0, 0, 0, 255, 0, 0, 0]);
        }
        buffer.extend([32, 64, 96, 128]);
        glb(br#"{
            "asset":{"version":"2.0"},"scene":0,"scenes":[{"nodes":[0]}],"nodes":[{"name":"Robot","mesh":0}],
            "buffers":[{"byteLength":260}],"bufferViews":[{"buffer":0,"byteLength":36},{"buffer":0,"byteOffset":36,"byteLength":24},{"buffer":0,"byteOffset":60,"byteLength":200}],
            "accessors":[{"bufferView":0,"componentType":5126,"count":3,"type":"VEC3","min":[0,0,0],"max":[1,1,0]},{"bufferView":1,"componentType":5126,"count":3,"type":"VEC2"}],
            "meshes":[{"primitives":[{"attributes":{"POSITION":0}},{"attributes":{"POSITION":0,"TEXCOORD_0":1,"TEXCOORD_1":1},"material":0}]}],
            "extensionsUsed":["KHR_materials_iridescence"],
            "materials":[{"name":"Panel","extensions":{"KHR_materials_iridescence":{"iridescenceFactor":0.5}},"alphaMode":"MASK","pbrMetallicRoughness":{"baseColorTexture":{"index":0}},"normalTexture":{"index":1,"texCoord":1}}],
            "textures":[{"source":0},{"source":1}],"images":[{"bufferView":2,"mimeType":"image/ktx2"},{"uri":"data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGNoaPj/HwAGggL/s75RMwAAAABJRU5ErkJggg=="}]
        }"#,buffer)
    };
    let source = meta();
    let path = AssetSourcePath::new("robot.glb").unwrap();
    let ctx = ImportContext::new(&source, "pc").with_source_path(&path);
    let bytes = make(43);
    let report = preflight_gltf_bytes(&bytes, &ctx).unwrap();
    assert_eq!(report.model, "robot.glb");
    for (subject, status, detail) in [
        ("TEXCOORD_1", Ready, "UV"),
        ("AlphaMode::Mask", Ready, "cutout"),
        ("KTX2", Ready, "BaseColor sRGB"),
        ("PNG", Ready, "Normal linear"),
        (
            "KHR_materials_iridescence",
            DegradeExplicitly,
            "unsupported",
        ),
    ] {
        assert!(
            report.findings.iter().any(|f| f.primitive_index == 1
                && f.node_name == "Robot"
                && f.material_slot == "material:name:Panel"
                && f.subject == subject
                && f.disposition == status
                && f.detail.contains(detail)),
            "{report:?}"
        );
    }
    let error = import_with_report(&bytes, &ctx).unwrap_err().to_string();
    for s in [
        "robot.glb",
        "primitive 1",
        "material:name:Panel",
        "KHR_materials_iridescence",
    ] {
        assert!(error.contains(s), "{error}");
    }
    let allowed=AssetMeta::from_ron(r#"(id:"036d94a6-5967-11ed-aebe-0242ac120002",importer:"nara.baozi",settings:(compatibility:AllowExplicitDegradation(extensions:["KHR_materials_iridescence"])))"#).unwrap();
    let ctx = ImportContext::new(&allowed, "pc").with_source_path(&path);
    let imported = import_with_report(&bytes, &ctx).unwrap();
    assert_eq!(imported.preflight.applied_degradations.len(), 1);
    assert!(imported.bundle.subproducts().iter().any(|p| {
        p.kind == NpakEntryKind::Image
            && nara_asset::image::ImageAsset::from_cooked(&p.bytes)
                .unwrap()
                .pixels()
                == [32, 64, 96, 128]
    }));
    let linear = preflight_gltf_bytes(&make(37), &ctx).unwrap();
    assert!(linear.findings.iter().any(|f| f.subject == "KTX2"
        && f.disposition == Convert
        && f.detail.contains("BaseColor sRGB")));
    let blocked = preflight_gltf_bytes(&make(0), &ctx).unwrap();
    assert!(blocked.findings.iter().any(|f| f.subject == "KTX2"
        && f.disposition == Blocked
        && f.detail.contains("transcoding")));
    assert!(import_with_report(&make(0), &ctx).is_err());
    let bytes = make(0);
    let (json, bin) = crate::gltf_diagnostics::gltf_parts(&bytes).unwrap();
    let json=std::str::from_utf8(json).unwrap().replace(r#""extensionsUsed":["#,r#""extensionsRequired":["KHR_texture_basisu"],"extensionsUsed":["KHR_texture_basisu","#).replace(r#"{"source":0}"#,r#"{"extensions":{"KHR_texture_basisu":{"source":0}}}"#);
    let basis = glb(json.as_bytes(), bin.unwrap().to_vec());
    let report = preflight_gltf_bytes(&basis, &ctx).unwrap();
    assert!(report.findings.iter().any(|f| f.disposition == Blocked
        && f.subject == "KHR_texture_basisu"
        && f.primitive_index == 1
        && f.material_slot == "material:name:Panel"));
    assert!(
        import_with_report(&basis, &ctx)
            .unwrap_err()
            .to_string()
            .contains("target delivery")
    );
}

#[test]
fn repaired_lod0_budget_and_mesh_hygiene_use_source_primitives() {
    let json=br#"{
      "asset":{"version":"2.0"},"scene":0,"scenes":[{"nodes":[1]}],
      "nodes":[{"mesh":0,"translation":[0,3,0]},{"children":[0],"translation":[2,0,0]}],
      "buffers":[{"byteLength":60}],"bufferViews":[{"buffer":0,"byteLength":36},{"buffer":0,"byteOffset":36,"byteLength":24}],
      "accessors":[{"bufferView":0,"componentType":5126,"count":3,"type":"VEC3","min":[0,0,0],"max":[1,1,0]},{"bufferView":1,"componentType":5126,"count":3,"type":"VEC2"}],
      "images":[{"uri":"data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGNoaPj/HwAGggL/s75RMwAAAABJRU5ErkJggg=="}],
      "textures":[{"source":0}],"materials":[{"name":"Blank","pbrMetallicRoughness":{}},{"pbrMetallicRoughness":{"baseColorTexture":{"index":0,"texCoord":1}}}],
      "meshes":[{"primitives":[{"attributes":{"POSITION":0,"TEXCOORD_0":1},"material":0},{"attributes":{"POSITION":0,"TEXCOORD_0":1},"material":1}]}]
    }"#;
    let bytes = glb(
        json,
        [0., 0., 0., 1., 0., 0., 0., 1., 0., 0., 0., 0., 0., 0., 0.]
            .into_iter()
            .flat_map(f32::to_le_bytes)
            .collect(),
    );
    let path = AssetSourcePath::new("assets/mesh.glb").unwrap();
    let import = |limit| {
        let meta = AssetMeta::from_ron(meta().as_ron().replace(
            "settings: ()",
            &format!("settings: (max_lod0_triangles:Some({limit}))"),
        ))
        .unwrap();
        import_with_report(
            &bytes,
            &ImportContext::new(&meta, "test").with_source_path(&path),
        )
    };
    let report = import(2).unwrap();
    assert_eq!(report.lod0_triangles, 2);
    let b = report.rest_bounds.unwrap();
    assert_eq!(b.min(), Vec3::new(-3., 3., 0.));
    assert_eq!(b.max(), Vec3::new(-2., 4., 0.));
    let ImportError::Adapter(error) = import(1).unwrap_err() else {
        panic!()
    };
    assert!(matches!(
        error.downcast_ref::<crate::ModelImportError>(),
        Some(crate::ModelImportError::Lod0TriangleBudgetExceeded {
            actual: 2,
            limit: 1
        })
    ));
    use ModelImportWarning::*;
    assert!(report.warnings.contains(&MissingBaseColorTexture {
        slot: "material:name:Blank".into(),
        material_ordinal: 0,
        material_name: "Blank".into()
    }));
    assert!(report.warnings.contains(&MissingTexcoordAttribute {
        mesh_ordinal: 0,
        primitive: 1,
        expected_set: 1
    }));
    assert!(report.warnings.contains(&DegenerateUvTriangles {
        mesh_ordinal: 0,
        primitive: 0,
        degenerate_count: 1,
        total_triangles: 1
    }));
    let hash = |report: &ModelImportReport| {
        report
            .warnings
            .iter()
            .find_map(|w| match w {
                DuplicateGeometry {
                    primary_mesh_ordinal: 0,
                    primary_primitive: 0,
                    duplicate_mesh_ordinal: 0,
                    duplicate_primitive: 1,
                    geometry_hash,
                } => Some(geometry_hash.clone()),
                _ => None,
            })
            .unwrap()
    };
    assert_eq!(hash(&report).len(), 64);
    assert_eq!(hash(&report), hash(&import(2).unwrap()));
}

#[test]
fn mixamo_joint_animation_tracks_world_bounds_and_root_motion() {
    let bytes = skinned_glb();
    let (json, bin) = crate::gltf_diagnostics::gltf_parts(&bytes).unwrap();
    let mut bin = bin.unwrap().to_vec();
    bin.extend(
        [0., 1., 2., 0., 2., 0., 0., 20., 0., 0., 4., 0.]
            .into_iter()
            .flat_map(f32::to_le_bytes),
    );
    let json=std::str::from_utf8(json).unwrap().replace("Root","mixamorig:Hips").replace("Tip","mixamorig:Spine")
        .replace("248","296")
        .replace(r#""byteLength":128}"#,r#""byteLength":128},{"buffer":0,"byteOffset":248,"byteLength":12},{"buffer":0,"byteOffset":260,"byteLength":36}"#)
        .replace(r#""type":"MAT4"}"#,r#""type":"MAT4"},{"bufferView":5,"componentType":5126,"count":3,"type":"SCALAR","min":[0],"max":[2]},{"bufferView":6,"componentType":5126,"count":3,"type":"VEC3"}"#)
        .replace(r#""skins":"#,r#""animations":[{"samplers":[{"input":5,"output":6}],"channels":[{"sampler":0,"target":{"node":2,"path":"translation"}}]}],"skins":"#);
    let report = import_report("assets/rig.glb", &glb(json.as_bytes(), bin));
    assert_eq!(report.lod0_triangles, 1);
    let rig = report.rig.unwrap();
    assert_eq!(rig.detected_convention, crate::RigNamingConvention::Mixamo);
    assert_eq!(
        (rig.skeleton_count, rig.joint_count, rig.unbound_skin_nodes),
        (1, 4, 1)
    );
    assert_eq!(rig.matched_humanoid_bones, ["hips", "spine"]);
    assert_eq!(rig.missing_core_humanoid_bones.len(), 14);
    assert!(
        report
            .warnings
            .contains(&ModelImportWarning::RigIncompleteHumanoid {
                missing_bones: rig.missing_core_humanoid_bones
            })
    );
    let clip = &report.animations[0];
    assert_eq!(clip.duration_secs, 2.);
    assert_eq!(clip.root_motion_displacement, Some([0., 2., 0.]));
    assert_eq!(report.rest_bounds.unwrap().max().y, 1.);
    assert_eq!(clip.sampled_bounds.unwrap().max().y, 19.);
    assert!(clip.bounds_drift_ratio.unwrap() > 2.);
}

#[test]
fn rest_and_animated_bounds_apply_morphs_before_skinning() {
    let mut bin = Vec::new();
    bin.extend(
        [0_f32, 0., 0., 1., 0., 0., 0., 1., 0.]
            .into_iter()
            .flat_map(f32::to_le_bytes),
    );
    bin.extend([0_u8; 12]);
    bin.extend(
        [1_f32, 0., 0., 0.]
            .repeat(3)
            .into_iter()
            .flat_map(f32::to_le_bytes),
    );
    bin.extend(
        [0_f32, 4., 0.]
            .repeat(3)
            .into_iter()
            .flat_map(f32::to_le_bytes),
    );
    let json = r#"{
        "asset":{"version":"2.0"},"scene":0,"scenes":[{"nodes":[0,1,2]}],
        "nodes":[{"mesh":0,"skin":0,"weights":[0.75],"translation":[2,0,0]},
                 {"translation":[5,0,0]}, {"mesh":0}],
        "skins":[{"joints":[1]}], "buffers":[{"byteLength":132}],
        "bufferViews":[{"buffer":0,"byteLength":36},
            {"buffer":0,"byteOffset":36,"byteLength":12,"byteStride":4},
            {"buffer":0,"byteOffset":48,"byteLength":48},
            {"buffer":0,"byteOffset":96,"byteLength":36}],
        "accessors":[{"bufferView":0,"componentType":5126,"count":3,"type":"VEC3","min":[0,0,0],"max":[1,1,0]},
            {"bufferView":1,"componentType":5121,"count":3,"type":"VEC4"},
            {"bufferView":2,"componentType":5126,"count":3,"type":"VEC4"},
            {"bufferView":3,"componentType":5126,"count":3,"type":"VEC3","min":[0,4,0],"max":[0,4,0]}],
        "meshes":[{"weights":[0.25],"primitives":[{"attributes":{"POSITION":0,"JOINTS_0":1,"WEIGHTS_0":2},"targets":[{"POSITION":3}]}]}]
    }"#;
    let rest = import_report("assets/posed.glb", &glb(json.as_bytes(), bin.clone()));
    let expected = nara_core::Aabb3d::new(Vec3::new(-6., 1., 0.), Vec3::new(0., 4., 0.)).unwrap();
    assert_eq!(rest.rest_bounds, Some(expected));
    assert!(rest.animations.is_empty());
    // Two joint keys and an independent middle morph peak.
    bin.extend(
        [0., 1., 2., 0.75, 1., 0.75, 0., 2., 5., 0., 0., 7., 0., 0.]
            .into_iter()
            .flat_map(f32::to_le_bytes),
    );
    let animated = json.replace("132", "188")
        .replace(r#""byteOffset":96,"byteLength":36}"#, r#""byteOffset":96,"byteLength":36},
            {"buffer":0,"byteOffset":132,"byteLength":12}, {"buffer":0,"byteOffset":144,"byteLength":12},
            {"buffer":0,"byteOffset":156,"byteLength":8}, {"buffer":0,"byteOffset":164,"byteLength":24}"#)
        .replace(r#""max":[0,4,0]}"#,r#""max":[0,4,0]},
            {"bufferView":4,"componentType":5126,"count":3,"type":"SCALAR","min":[0],"max":[2]},
            {"bufferView":5,"componentType":5126,"count":3,"type":"SCALAR"},
            {"bufferView":6,"componentType":5126,"count":2,"type":"SCALAR","min":[0],"max":[2]},
            {"bufferView":7,"componentType":5126,"count":2,"type":"VEC3"}"#)
        .replace(r#""meshes":"#,r#""animations":[{"samplers":[{"input":4,"output":5},{"input":6,"output":7}],
            "channels":[{"sampler":0,"target":{"node":0,"path":"weights"}},
            {"sampler":1,"target":{"node":1,"path":"translation"}}]}],"meshes":"#);
    let report = import_report("assets/animated.glb", &glb(animated.as_bytes(), bin));
    assert_eq!(report.rest_bounds, Some(expected));
    let b = report.animations[0].sampled_bounds.unwrap();
    assert_eq!(b.min(), Vec3::new(-8., 1., 0.));
    assert_eq!(b.max(), Vec3::new(0., 5., 0.));
}

mod admission;

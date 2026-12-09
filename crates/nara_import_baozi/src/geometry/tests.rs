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

fn prepared(path: &str, source: impl AsRef<[u8]>) -> Scene {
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

fn encode_scene(scene: &Scene, format: &str) -> (ModelAsset, Vec<ImportedProduct>) {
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
        scene,
        format,
        &ctx,
        &materials,
        &BaoziImportSettings::default(),
        &mut products,
        &mut Vec::new(),
    )
    .unwrap();
    assert!(nodes.len() >= scene.nodes.len());
    for ((_, source), node) in scene.nodes_iter().zip(&nodes) {
        assert_eq!(node.name, source.name.as_deref().unwrap_or_default());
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
    assert_eq!(scene.space, SceneSpace::WGPU);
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
    assert_eq!(scene.space, SceneSpace::WGPU);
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
    assert_eq!(names, ["Tip", "Root"]);
    let skeleton = SkeletonAsset::from_cooked(product(&products, skin.skeleton)).unwrap();
    let [tip, root] = skeleton.joints() else {
        panic!("expected two palette entries")
    };
    assert_eq!(tip.parent, Some(1));
    assert_eq!(
        Vec3::from(tip.local_transform.translation),
        Vec3::new(-1.0, 0.0, -3.0)
    );
    assert_eq!(
        Vec3::from(tip.inverse_bind.translation),
        Vec3::new(0.0, -2.0, 3.0)
    );
    assert_eq!(root.parent, None);
    assert_eq!(
        Vec3::from(root.local_transform.translation),
        Vec3::new(-4.0, 2.0, 0.0)
    );
    assert_eq!(
        Vec3::from(root.inverse_bind.translation),
        Vec3::new(-1.0, -2.0, 0.0)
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
    assert_eq!(weights.joints, [0, 1, 0, 0]);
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
        warnings,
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
fn gltf_animation_reports_times_that_round_to_the_same_nanosecond() {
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
    let error = import_glb(&glb(json, buffer)).unwrap_err().to_string();
    assert!(
        error.contains("translation keyframe 1 rounds to the same nanosecond"),
        "{error}"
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
    let scene = prepared("five-influences.glb", glb(json, buffer));
    let meta = meta();
    let ctx = ImportContext::new(&meta, "test");
    let mut products = Vec::new();
    let error = encode(
        &scene,
        "gltf",
        &ctx,
        &HashMap::new(),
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

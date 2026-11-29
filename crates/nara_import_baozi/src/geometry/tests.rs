use nara_asset::{
    AssetImporter, AssetMeta, AssetSourcePath, ImportedBundle,
    model::{MeshAsset, ModelAsset, SkeletonAsset},
};
use nara_core::{Vec2, Vec3};

use super::*;

fn meta() -> AssetMeta {
    AssetMeta::from_ron(
        r#"(id: "036d94a6-5967-11ed-aebe-0242ac120002", importer: "nara.baozi", settings: ())"#,
    )
    .unwrap()
}

fn prepared(path: &str, source: impl AsRef<[u8]>) -> ValidatedScene {
    let import = baozi::Importer::new()
        .unwrap()
        .read_bytes(path, source)
        .unwrap();
    prepare(import.into_parts().0).unwrap()
}

fn import_glb(bytes: &[u8]) -> Result<ImportedBundle, ImportError> {
    let path = AssetSourcePath::new("assets/model.glb").unwrap();
    let meta = meta();
    super::super::BaoziImporter.import(
        bytes,
        &ImportContext::new(&meta, "test").with_source_path(&path),
    )
}

fn encode_scene(scene: &ValidatedScene) -> (ModelAsset, Vec<ImportedProduct>) {
    let meta = meta();
    let ctx = ImportContext::new(&meta, "test");
    let materials = scene
        .materials()
        .enumerate()
        .map(|(index, material)| {
            (
                material.id(),
                ctx.named_subproduct(&format!("material:{index}")).unwrap(),
            )
        })
        .collect();
    let mut products = Vec::new();
    let nodes = encode(scene, &ctx, &materials, &mut products).unwrap();
    assert!(nodes.len() >= scene.node_count());
    for (index, (source, node)) in scene.nodes().zip(&nodes).enumerate() {
        assert_eq!(node.id, super::super::node_id(&ctx, index).unwrap());
        assert_eq!(node.name, source.name().unwrap_or_default());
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
fn obj_uses_nara_space_and_keeps_uv_seams_and_corner_normals() {
    let scene = prepared(
        "seam.obj",
        b"v 0 0 0\nv 1 0 0\nv 1 1 0\nv 0 1 0\n\
          vt 0 0.25\nvt 0.5 0.25\nvt 0.5 0.75\nvt 0 0.75\nvt 0.75 0.5\n\
          vn 0 0 1\nvn 0 1 0\nf 1/1/1 2/2/1 3/3/1 4/4/1\nf 1/5/2 3/3/2 4/4/2\n",
    );
    assert_eq!(scene.space().front_axis, baozi::Axis::NegativeZ);
    assert_eq!(scene.space().unit_scale_to_meters, Some(1.0));
    let (model, products) = encode_scene(&scene);
    let primitive = model
        .nodes()
        .iter()
        .flat_map(|node| &node.primitives)
        .next()
        .unwrap();
    let mesh = MeshAsset::from_cooked(product(&products, primitive.mesh)).unwrap();
    assert_eq!(
        mesh.indices().iter().collect::<Vec<_>>(),
        (0..9).collect::<Vec<_>>()
    );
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
fn stl_without_space_metadata_keeps_its_authored_axes_and_scale() {
    let scene = prepared(
        "facet.stl",
        b"solid facet\nfacet normal 0 -0.8 0.6\nouter loop\n\
          vertex 0 0 0\nvertex 2 0 0\nvertex 0 3 4\n\
          endloop\nendfacet\nendsolid facet\n",
    );
    assert_eq!(scene.space().front_axis, baozi::Axis::NegativeZ);
    assert_eq!(scene.space().unit_scale_to_meters, Some(1.0));
    let (model, products) = encode_scene(&scene);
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
    let (model, products) = encode_scene(&scene);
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
      "meshes":[{"primitives":[{"attributes":{"POSITION":0,"TANGENT":1},"indices":2}]}]
    }"#;
    let scene = prepared("crease.glb", glb(json, buffer));
    let (model, products) = encode_scene(&scene);
    let mesh =
        MeshAsset::from_cooked(product(&products, model.nodes()[0].primitives[0].mesh)).unwrap();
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
        let bundle = import_glb(&glb(json, buffer.clone())).unwrap();
        let model = ModelAsset::from_cooked(&bundle.primary().bytes).unwrap();
        model.nodes()[0]
            .primitives
            .iter()
            .map(|primitive| {
                let mesh =
                    MeshAsset::from_cooked(&bundle.get(primitive.mesh).unwrap().bytes).unwrap();
                mesh.attributes().tangents.clone()
            })
            .collect::<Vec<_>>()
    };
    let generated = Vec3::NEG_X.extend(1.0);
    let authored = Vec3::Y.extend(-1.0);
    assert_eq!(
        tangents(json.as_slice()),
        [
            Some(vec![generated; 3]),
            None,
            None,
            Some(vec![authored; 3]),
            Some(vec![generated; 3])
        ]
    );

    let (header, _) = std::str::from_utf8(json)
        .unwrap()
        .split_once(r#""primitives":["#)
        .unwrap();
    let singleton = format!(
        r#"{header}"primitives":[{{"attributes":{{"POSITION":0,"NORMAL":1,"TEXCOORD_0":3}},"material":0}}]}}]}}"#,
    );
    assert_eq!(tangents(singleton.as_bytes()), [None]);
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
    let error = encode(&scene, &ctx, &HashMap::new(), &mut products).unwrap_err();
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

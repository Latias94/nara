use std::fmt::Write;

use nara_asset::model::{AlphaMode, Indices, Material3dAsset, MeshAsset, ModelAsset};
use nara_asset::{AssetMeta, AssetSourcePath, ImportContext, ImportedBundle};
use nara_core::Vec3;
use nara_import_baozi::{import_with_report, optimize};

#[path = "geometry_optimization/fixtures.rs"]
mod fixtures;
#[path = "geometry_optimization/qem.rs"]
mod qem;
#[path = "geometry_optimization/vhacd.rs"]
mod vhacd;
use fixtures::{BOX_FACES, box_vertices, contains, grid};

#[test]
fn blend_and_external_materials_keep_the_cooked_triangle_order() {
    let (mut positions, mut faces) = grid(8);
    positions.push(Vec3::splat(50.0));
    let count = faces.len();
    faces = (0..count).map(|i| faces[(i * 73) % count]).collect();
    let indices: Vec<_> = faces.into_iter().flatten().collect();
    let opaque = glb(&positions, &[&indices], "OPAQUE");
    let blend = glb(&positions, &[&indices], "BLEND");

    let authored = first_mesh(&import_model(&opaque, "()"));
    let settings = "(geometry:(vertex_cache:true))";
    let reordered = first_mesh(&import_model(&opaque, settings));
    assert_ne!(
        triangle_positions(&authored),
        triangle_positions(&reordered)
    );

    let blended = import_model(&blend, settings);
    let model = ModelAsset::from_cooked(&blended.primary().bytes).unwrap();
    let material = model.nodes()[0].primitives[0].material.unwrap();
    let material = Material3dAsset::from_cooked(&blended.get(material).unwrap().bytes).unwrap();
    assert_eq!(
        material.descriptor().alpha_mode,
        AlphaMode::Blend(nara_asset::BlendMode::Premultiplied)
    );

    let remapped = import_model(
        &opaque,
        r#"(geometry:(vertex_cache:true),material_overrides:{
        "material:gltf:0":(source:"0193f300-657f-7000-8000-000000000106",product:(kind:"primary"))})"#,
    );
    let model = ModelAsset::from_cooked(&remapped.primary().bytes).unwrap();
    assert_ne!(
        model.nodes()[0].primitives[0].material.unwrap().source_id(),
        remapped.source_id()
    );
    for bundle in [blended, remapped] {
        let mesh = first_mesh(&bundle);
        assert_eq!(triangle_positions(&mesh), triangle_positions(&authored));
        assert_eq!(mesh.positions().len(), 81);
        assert!(matches!(mesh.indices(), Indices::U16(_)));
    }
}

#[test]
fn six_material_cube_cooks_one_continuous_collision_volume() {
    let positions = box_vertices(Vec3::ZERO, Vec3::ONE);
    let indices: Vec<_> = BOX_FACES.into_iter().flatten().collect();
    let primitives: Vec<_> = indices
        .as_chunks::<6>()
        .0
        .iter()
        .map(<[u32; 6]>::as_slice)
        .collect();
    let source = glb(&positions, &primitives, "OPAQUE");
    let bundle = import_model(
        &source,
        "(geometry:(vhacd:Some((resolution:16,max_convex_hulls:4))))",
    );
    let model = ModelAsset::from_cooked(&bundle.primary().bytes).unwrap();
    let primitives = &model.nodes()[0].primitives;
    assert_eq!(primitives.len(), 6);
    let products: Vec<_> = bundle
        .subproducts()
        .iter()
        .filter(|product| product.kind == optimize::convex_collision_kind())
        .collect();
    let [product] = products.as_slice() else {
        panic!("expected one NCVX for a logical mesh")
    };
    assert_eq!(
        product.reference,
        optimize::convex_collision_product(primitives[0].mesh)
    );
    let hulls = optimize::decode_convex_hulls(&product.bytes).unwrap();
    let [hull] = hulls.as_slice() else {
        panic!("expected one convex cube")
    };
    let bounds = primitives
        .iter()
        .map(|primitive| {
            let mesh = MeshAsset::from_cooked(&bundle.get(primitive.mesh).unwrap().bytes).unwrap();
            (mesh.bounds().min(), mesh.bounds().max())
        })
        .reduce(|(min_a, max_a), (min_b, max_b)| (min_a.min(min_b), max_a.max(max_b)))
        .unwrap();
    assert!(contains(hull, (bounds.0 + bounds.1) * 0.5));
    assert!((hull.volume - 1.0).abs() < 1e-5);
}

#[test]
fn identical_lod_specs_retain_each_ordinal_product() {
    let (positions, faces) = grid(4);
    let indices: Vec<_> = faces.into_iter().flatten().collect();
    let source = glb(&positions, &[&indices], "OPAQUE");
    let bundle = import_model(
        &source,
        "(geometry:(auto_lod:[(target_triangle_ratio:0.5),(target_triangle_ratio:0.5)]))",
    );
    let model = ModelAsset::from_cooked(&bundle.primary().bytes).unwrap();
    let reference = model.nodes()[0].primitives[0].mesh;
    let first = bundle
        .get(optimize::lod_mesh_product(reference, 0))
        .unwrap();
    let second = bundle
        .get(optimize::lod_mesh_product(reference, 1))
        .unwrap();
    assert_ne!(first.reference, second.reference);
    assert_eq!(first.bytes, second.bytes);
    let lod = MeshAsset::from_cooked(&first.bytes).unwrap();
    assert_eq!(lod.indices().len(), indices.len() / 2);
    assert!(matches!(lod.indices(), Indices::U16(_)));
}

fn import_model(bytes: &[u8], settings: &str) -> ImportedBundle {
    let source = AssetSourcePath::new("assets/geometry.glb").unwrap();
    let meta = AssetMeta::from_ron(format!(
        r#"(id:"036d94a6-5967-11ed-aebe-0242ac120002",importer:"nara.baozi",settings:{settings})"#
    ))
    .unwrap();
    let ctx = ImportContext::new(&meta, "test").with_source_path(&source);
    import_with_report(bytes, &ctx).unwrap().bundle
}

fn first_mesh(bundle: &ImportedBundle) -> MeshAsset {
    let model = ModelAsset::from_cooked(&bundle.primary().bytes).unwrap();
    let reference = model.nodes()[0].primitives[0].mesh;
    MeshAsset::from_cooked(&bundle.get(reference).unwrap().bytes).unwrap()
}

fn triangle_positions(mesh: &MeshAsset) -> Vec<Vec3> {
    mesh.indices()
        .iter()
        .map(|i| mesh.positions()[i as usize])
        .collect()
}

fn glb(positions: &[Vec3], primitives: &[&[u32]], alpha_mode: &str) -> Vec<u8> {
    let mut bin: Vec<_> = positions
        .iter()
        .flat_map(|point| point.to_array())
        .flat_map(f32::to_le_bytes)
        .collect();
    let normals_offset = bin.len();
    bin.extend(
        (0..positions.len())
            .flat_map(|_| [0.0_f32, 0.0, 1.0])
            .flat_map(f32::to_le_bytes),
    );
    let min = positions
        .iter()
        .copied()
        .reduce(Vec3::min)
        .unwrap()
        .to_array();
    let max = positions
        .iter()
        .copied()
        .reduce(Vec3::max)
        .unwrap()
        .to_array();
    let mut views = format!(
        r#"{{"buffer":0,"byteLength":{normals_offset}}},{{"buffer":0,"byteOffset":{normals_offset},"byteLength":{normals_offset}}}"#
    );
    let count = positions.len();
    let mut accessors = format!(
        r#"{{"bufferView":0,"componentType":5126,"count":{count},"type":"VEC3","min":{min:?},"max":{max:?}}},{{"bufferView":1,"componentType":5126,"count":{count},"type":"VEC3"}}"#
    );
    let mut draws = Vec::new();
    for (material, indices) in primitives.iter().enumerate() {
        let offset = bin.len();
        bin.extend(indices.iter().flat_map(|i| i.to_le_bytes()));
        let length = bin.len() - offset;
        let count = indices.len();
        let index = material + 2;
        write!(
            views,
            r#",{{"buffer":0,"byteOffset":{offset},"byteLength":{length}}}"#
        )
        .unwrap();
        write!(
            accessors,
            r#",{{"bufferView":{index},"componentType":5125,"count":{count},"type":"SCALAR"}}"#
        )
        .unwrap();
        draws.push(format!(r#"{{"attributes":{{"POSITION":0,"NORMAL":1}},"indices":{index},"material":{material}}}"#));
    }
    let materials = vec![format!(r#"{{"alphaMode":"{alpha_mode}"}}"#); primitives.len()].join(",");
    let draws = draws.join(",");
    let size = bin.len();
    let mut json = format!(r#"{{"asset":{{"version":"2.0"}},"scene":0,"scenes":[{{"nodes":[0]}}],"nodes":[{{"mesh":0}}],"meshes":[{{"primitives":[{draws}]}}],"materials":[{materials}],"buffers":[{{"byteLength":{size}}}],"bufferViews":[{views}],"accessors":[{accessors}]}}"#).into_bytes();
    json.resize(json.len().next_multiple_of(4), b' ');
    let mut output = b"glTF".to_vec();
    output.extend(2_u32.to_le_bytes());
    output.extend(((28 + json.len() + bin.len()) as u32).to_le_bytes());
    for (kind, chunk) in [(b"JSON", json), (b"BIN\0", bin)] {
        output.extend((chunk.len() as u32).to_le_bytes());
        output.extend(kind);
        output.extend(chunk);
    }
    output
}

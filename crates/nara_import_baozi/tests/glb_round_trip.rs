#![cfg(any(unix, windows))]

use nara_asset::{
    AssetMeta, AssetSourcePath, ImportContext,
    model::{
        GlbExportMaterial, GlbExportTexture, Indices, Material3dAsset, MaterialAlphaMode,
        MeshAsset, MeshAttributes, MeshTopology, ModelAsset, export_mesh_to_glb,
    },
};
use nara_core::{Color, Vec2, Vec3, Vec4};

#[test]
fn glb_round_trip_preserves_geometry_material_and_embedded_pixels() {
    let mesh = MeshAsset::from_streams(
        vec![Vec3::new(-2.0, 1.0, 0.0), Vec3::X, Vec3::Y * 2.0],
        Indices::U16(vec![0, 1, 2]),
        MeshAttributes {
            normals: Some(vec![Vec3::Z; 3]),
            tex_coords_0: Some(vec![Vec2::ZERO, Vec2::X, Vec2::Y]),
            colors: Some(vec![Vec4::ONE, Vec4::X, Vec4::Y]),
            ..Default::default()
        },
        MeshTopology::TriangleList,
        Vec::new(),
    )
    .unwrap();
    let material = GlbExportMaterial {
        name: "Glass \"green\"\n",
        base_color: Color::rgba(0.25, 0.5, 0.75, 0.8),
        metallic: 0.2,
        roughness: 0.7,
        alpha_mode: MaterialAlphaMode::Mask { cutoff: 0.37 },
        double_sided: true,
        base_color_texture: Some(GlbExportTexture::Rgba8 {
            width: 1,
            height: 1,
            pixels: &[32, 96, 172, 220],
        }),
        ..Default::default()
    };
    let bytes = export_mesh_to_glb(&mesh, &material).unwrap();
    assert_eq!(&bytes[..8], b"glTF\x02\0\0\0");
    let source = AssetSourcePath::new("assets/single.glb").unwrap();
    let meta = AssetMeta::from_ron(
        r#"(id: "036d94a6-5967-11ed-aebe-0242ac120002", importer: "nara.baozi", settings: ())"#,
    )
    .unwrap();
    let ctx = ImportContext::new(&meta, "test").with_source_path(&source);
    let imported = nara_import_baozi::import_with_report(&bytes, &ctx)
        .unwrap()
        .bundle;
    let model = ModelAsset::from_cooked(&imported.primary().bytes).unwrap();
    let primitive = model
        .nodes()
        .iter()
        .flat_map(|node| &node.primitives)
        .next()
        .unwrap();
    let decoded = MeshAsset::from_cooked(&imported.get(primitive.mesh).unwrap().bytes).unwrap();
    assert_eq!(decoded.positions(), mesh.positions());
    assert!(decoded.indices().iter().eq(mesh.indices().iter()));
    assert_eq!(decoded.attributes().normals, mesh.attributes().normals);
    assert_eq!(
        decoded.attributes().tex_coords_0,
        mesh.attributes().tex_coords_0
    );
    assert_eq!(decoded.attributes().colors, mesh.attributes().colors);
    let decoded =
        Material3dAsset::from_cooked(&imported.get(primitive.material.unwrap()).unwrap().bytes)
            .unwrap();
    let decoded = decoded.descriptor();
    assert_eq!(decoded.base_color, material.base_color);
    assert_eq!(decoded.metallic, material.metallic);
    assert_eq!(decoded.roughness, material.roughness);
    assert_eq!(decoded.alpha_mode, material.alpha_mode);
    assert_eq!(decoded.double_sided, material.double_sided);
    assert!(decoded.base_color_texture.is_some());
    let raw = baozi::Importer::default()
        .read_bytes("single.glb", &bytes)
        .unwrap();
    let [embedded] = raw.scene.images.as_slice() else {
        panic!("expected one embedded image")
    };
    let png = embedded.clone().into_bytes().unwrap();
    assert_eq!(
        image::load_from_memory(png.as_ref())
            .unwrap()
            .into_rgba8()
            .as_raw(),
        &[32, 96, 172, 220]
    );
}

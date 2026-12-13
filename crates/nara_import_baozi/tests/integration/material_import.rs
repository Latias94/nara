use image::{ExtendedColorType, ImageEncoder, codecs::png::PngEncoder};
use nara_asset::{
    AssetMeta, AssetProductRef, AssetSourcePath, ImportContext, ImportDependencyIo, ImportError,
    ImportedBundle,
    image::{AddressMode, FilterMode, ImageAsset, ImageColorSpace},
    model::{Material3dAsset, MeshAsset, ModelAsset, ModelPrimitive, TextureUvSet},
};
use nara_core::{Vec2, Vec4};
use nara_import_baozi::{ModelImportReport, import_with_report};

const DISPLACEMENT: &str = "KHR_materials_displacement";
const IRIDESCENCE: &str = "KHR_materials_iridescence";
const PLAIN: &str = r#"{"attributes":{"POSITION":0,"TEXCOORD_0":1,"TEXCOORD_1":1},"material":0}"#;
const COLORED: &str =
    r#"{"attributes":{"POSITION":0,"TEXCOORD_0":1,"TEXCOORD_1":1,"COLOR_0":2},"material":0}"#;
const PIXEL: [u8; 4] = [17, 69, 131, 210];

fn meta(settings: &str) -> AssetMeta {
    AssetMeta::from_ron(format!(
        r#"(id:"0193a100-1111-7000-8000-000000000001",importer:"nara.baozi",settings:{settings})"#
    ))
    .unwrap()
}

fn import(path: &str, bytes: &[u8], settings: &str) -> Result<ModelImportReport, ImportError> {
    let source = AssetSourcePath::new(path).unwrap();
    let meta = meta(settings);
    import_with_report(
        bytes,
        &ImportContext::new(&meta, "test").with_source_path(&source),
    )
}

fn draws(bundle: &ImportedBundle) -> Vec<ModelPrimitive> {
    ModelAsset::from_cooked(&bundle.primary().bytes)
        .unwrap()
        .nodes()
        .iter()
        .flat_map(|node| node.primitives.iter().copied())
        .collect()
}

fn material(bundle: &ImportedBundle, reference: AssetProductRef) -> Material3dAsset {
    Material3dAsset::from_cooked(&bundle.get(reference).unwrap().bytes).unwrap()
}

fn material_glb(extensions: &str, used: &str, required: &str, primitives: &str) -> Vec<u8> {
    fixture_glb(
        &format!(r#"{{"name":"Surface","extensions":{{{extensions}}}}}"#),
        used,
        required,
        r#""scenes":[{"nodes":[0]}],"nodes":[{"mesh":0}],"scene":0"#,
        &format!(r#"{{"primitives":[{primitives}]}}"#),
    )
}

fn fixture_glb(materials: &str, used: &str, required: &str, scene: &str, meshes: &str) -> Vec<u8> {
    let vertex_data = [
        0.0_f32, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, // positions
        0.0, 0.0, 1.0, 0.0, 0.0, 1.0, // UVs
        0.25, 0.5, 0.75, 0.25, 0.5, 0.75, 0.25, 0.5, 0.75, // colors
    ];
    let mut buffer: Vec<_> = vertex_data.into_iter().flat_map(f32::to_le_bytes).collect();
    let pixel_offset = buffer.len();
    PngEncoder::new(&mut buffer)
        .write_image(&PIXEL, 1, 1, ExtendedColorType::Rgba8)
        .unwrap();
    let pixel_len = buffer.len() - pixel_offset;
    let json = format!(
        r#"{{
          "asset":{{"version":"2.0"}},"extensionsUsed":[{used}],"extensionsRequired":[{required}],
          {scene},"meshes":[{meshes}],"materials":[{materials}],
          "buffers":[{{"byteLength":{}}}],
          "bufferViews":[
            {{"buffer":0,"byteLength":36}},{{"buffer":0,"byteOffset":36,"byteLength":24}},
            {{"buffer":0,"byteOffset":60,"byteLength":36}},
            {{"buffer":0,"byteOffset":{pixel_offset},"byteLength":{pixel_len}}}
          ],
          "accessors":[
            {{"bufferView":0,"componentType":5126,"type":"VEC3","count":3,"min":[0,0,0],"max":[1,1,0]}},
            {{"bufferView":1,"componentType":5126,"type":"VEC2","count":3}},
            {{"bufferView":2,"componentType":5126,"type":"VEC3","count":3}}
          ],
          "images":[{{"bufferView":3,"mimeType":"image/png"}}],
          "samplers":[{{"magFilter":9728,"wrapS":33071}}],"textures":[{{"source":0,"sampler":0}}]
        }}"#,
        buffer.len(),
    );
    let mut json = json.into_bytes();
    json.resize(json.len().next_multiple_of(4), b' ');
    buffer.resize(buffer.len().next_multiple_of(4), 0);
    let mut glb = b"glTF\x02\x00\x00\x00".to_vec();
    glb.extend(((28 + json.len() + buffer.len()) as u32).to_le_bytes());
    glb.extend((json.len() as u32).to_le_bytes());
    glb.extend(b"JSON");
    glb.extend(json);
    glb.extend((buffer.len() as u32).to_le_bytes());
    glb.extend(b"BIN\0");
    glb.extend(buffer);
    glb
}

#[test]
fn gltf_subsurface_factors_and_linear_red_mask_round_trip_through_nmat() {
    let extensions = r#"
        "NARA_materials_subsurface":{"subsurfaceFactor":0.625,"subsurfaceRadius":0.125,
            "subsurfaceColorFactor":[0.75,0.5,0.25],"subsurfaceTexture":{"index":0,
                "extensions":{"KHR_texture_transform":{"texCoord":1,"offset":[0.25,0.5]}}}},
        "EXT_materials_displacement":{"displacementGeometryTexture":{"index":0},"displacementGeometryFactor":0.25}
    "#;
    let bytes = material_glb(
        extensions,
        r#""NARA_materials_subsurface","KHR_texture_transform","EXT_materials_displacement""#,
        r#""NARA_materials_subsurface""#,
        PLAIN,
    );
    let report = import("models/skin.glb", &bytes, "()").unwrap();
    let reference = draws(&report.bundle)[0].material.unwrap();
    let material = material(&report.bundle, reference);
    let descriptor = material.descriptor();
    assert_eq!(descriptor.subsurface_factor, 0.625);
    assert_eq!(
        descriptor.subsurface_color,
        nara_core::LinearRgb::new(0.75, 0.5, 0.25)
    );
    assert_eq!(descriptor.subsurface_radius, 0.125);
    assert_eq!(descriptor.height_scale, 0.25);
    let mask = descriptor.subsurface_texture.as_ref().unwrap();
    assert_eq!(mask.uv_set, TextureUvSet::Uv1);
    assert_eq!(mask.uv_transform.offset, Vec2::new(0.25, 0.5));
    assert_eq!(mask.sampler.mag_filter, FilterMode::Nearest);
    assert_eq!(mask.sampler.address_mode_u, AddressMode::ClampToEdge);
    let image = ImageAsset::from_cooked(
        &report
            .bundle
            .get(mask.texture.product_ref().unwrap())
            .unwrap()
            .bytes,
    )
    .unwrap();
    assert_eq!(image.color_space(), ImageColorSpace::Linear);
    assert_eq!(image.pixels(), PIXEL);
    assert!(
        report
            .bundle
            .get(reference)
            .unwrap()
            .dependencies
            .contains(&mask.texture.product_ref().unwrap())
    );
}

#[test]
fn displacement_aliases_preserve_scale_and_report_conflicts_or_offset() {
    let used = format!(r#""{DISPLACEMENT}""#);
    for fields in [
        r#""displacementTexture":{"index":0},"displacementFactor":0.25,"displacementOffset":0"#,
        r#""displacementGeometryTexture":{"index":0},"displacementGeometryFactor":0.25,"displacementGeometryOffset":0"#,
    ] {
        let extensions = format!(r#""{DISPLACEMENT}":{{{fields}}}"#);
        let bytes = material_glb(&extensions, &used, "", PLAIN);
        let report = import("surface.glb", &bytes, "()").unwrap();
        let reference = draws(&report.bundle)[0].material.unwrap();
        assert_eq!(
            material(&report.bundle, reference)
                .descriptor()
                .height_scale,
            0.25
        );
    }
    for (fields, diagnostic) in [
        (
            r#""displacementGeometryOffset":0.125"#,
            "displacementGeometryOffset must be zero",
        ),
        (
            r#""displacementOffset":1e-1000"#,
            "displacementOffset must be zero",
        ),
        (
            r#""displacementFactor":1,"displacementGeometryFactor":0.5"#,
            "conflicting aliases displacementFactor and displacementGeometryFactor",
        ),
        (
            r#""displacementGeometryTexture":{"index":1}"#,
            "conflicting aliases displacementTexture and displacementGeometryTexture",
        ),
    ] {
        let extensions =
            format!(r#""{DISPLACEMENT}":{{"displacementTexture":{{"index":0}},{fields}}}"#);
        let bytes = material_glb(&extensions, &used, "", PLAIN);
        let error = import("surface.glb", &bytes, "()").unwrap_err().to_string();
        assert!(
            error.contains("material 0") && error.contains(diagnostic),
            "{error}"
        );
    }
}

#[test]
fn displacement_checks_only_selected_materials_without_overrides() {
    let materials = r#"{"name":"Surface"},{"name":"H\u0069dden","extensions":{
        "KHR_materials_iridescence":{},"KHR_materials_displacement":{
            "displacementGeometryOffset":1,"displacementTexture":{"index":999,
                "extensions":{"KHR_texture_transform":{"texCoord":1}}}}
    }}"#;
    let used = format!(r#""{DISPLACEMENT}","{IRIDESCENCE}","KHR_texture_transform""#);
    let meshes = format!(
        r#"{{"primitives":[{PLAIN}]}},{{"primitives":[{}]}}"#,
        PLAIN.replace(r#""material":0"#, r#""material":1"#),
    );
    let scene = |default| {
        format!(
            r#""scenes":[{{"nodes":[0]}},{{"nodes":[1]}}],"nodes":[{{"mesh":0}},{{"mesh":1}}],"scene":{default}"#
        )
    };
    let hidden = fixture_glb(materials, &used, "", &scene(0), &meshes);
    assert!(import("surface.glb", &hidden, "()").is_ok());

    let selected = fixture_glb(materials, &used, "", &scene(1), &meshes);
    let error = import("surface.glb", &selected, "()")
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("material 1") && error.contains("displacementGeometryOffset"),
        "{error}"
    );
    let target = "0193a100-1111-7000-8000-000000000002";
    let settings = format!(
        r#"(material_overrides:{{"material:name:Hidden":(source:"{target}",product:(kind:"primary"))}})"#
    );
    let report = import("surface.glb", &selected, &settings).unwrap();
    let reference = AssetProductRef::primary(target.parse().unwrap());
    assert_eq!(draws(&report.bundle)[0].material, Some(reference));
    assert!(report.texture_slots.is_empty());
}

#[test]
fn displacement_projection_cannot_repair_undeclared_source_extensions() {
    let extensions = r#""KHR_materials_displacement":{"displacementTexture":{"index":0}}"#;
    let required = format!(r#""{IRIDESCENCE}""#);
    let used = format!(r#""{DISPLACEMENT}""#);
    let bytes = material_glb(extensions, &used, &required, PLAIN);
    let error = import("surface.glb", &bytes, "()").unwrap_err().to_string();
    assert!(
        error.contains(
            "required glTF extension KHR_materials_iridescence is missing from extensionsUsed"
        ),
        "{error}"
    );

    let bytes = material_glb(extensions, "", "", PLAIN);
    let error = import("surface.glb", &bytes, "()").unwrap_err().to_string();
    assert!(
        error.contains("KHR_materials_displacement is present but missing from extensionsUsed"),
        "{error}"
    );
}

#[test]
fn displacement_projects_a_glb_at_the_source_byte_limit() {
    let used = format!(r#""{DISPLACEMENT}""#);
    let mut bytes = material_glb(
        r#""KHR_materials_displacement":{"displacementTexture":{"index":0}}"#,
        &used,
        "",
        PLAIN,
    );
    let limit = ImportDependencyIo::MAX_FILE_BYTES;
    let extension_chunk_len = (limit - bytes.len() - 8) as u32;
    bytes[8..12].copy_from_slice(&(limit as u32).to_le_bytes());
    bytes.extend(extension_chunk_len.to_le_bytes());
    bytes.extend(b"TEST");
    bytes.resize(limit, 0);
    let report = import("full.glb", &bytes, "()").unwrap();
    let reference = draws(&report.bundle)[0].material.unwrap();
    assert!(
        material(&report.bundle, reference)
            .descriptor()
            .height_texture
            .is_some()
    );
    bytes.push(0);
    assert!(matches!(
        import("full.glb", &bytes, "()"),
        Err(ImportError::SourceTooLarge { actual, limit: maximum }) if actual == limit + 1 && maximum == limit
    ));
}

#[test]
fn colored_material_keeps_its_product_when_the_uncolored_draw_disappears() {
    let mixed = material_glb("", "", "", &format!("{PLAIN},{COLORED}"));
    let colored = material_glb("", "", "", COLORED);
    let initial = import("surface.glb", &mixed, "()").unwrap().bundle;
    let initial_draws = draws(&initial);
    let uncolored_ref = initial_draws[0].material.unwrap();
    let colored_ref = initial_draws[1].material.unwrap();
    assert_ne!(uncolored_ref, colored_ref);
    assert!(
        !material(&initial, uncolored_ref)
            .descriptor()
            .use_vertex_colors
    );
    assert!(
        material(&initial, colored_ref)
            .descriptor()
            .use_vertex_colors
    );

    let recooked = import("surface.glb", &colored, "()").unwrap();
    assert_eq!(draws(&recooked.bundle)[0].material, Some(colored_ref));
    assert_eq!(
        recooked.material_slots["material:name:Surface"],
        colored_ref
    );
    assert_eq!(
        recooked.bundle.get(colored_ref).unwrap().bytes,
        initial.get(colored_ref).unwrap().bytes
    );
}

#[test]
fn obj_and_ply_color_streams_enable_vertex_color_modulation() {
    let obj = b"v 0 0 0 1 0 1\nv 1 0 0 1 0 1\nv 0 1 0 1 0 1\nf 1 2 3\n";
    let ply = b"ply\nformat ascii 1.0\nelement vertex 3\n\
        property float x\nproperty float y\nproperty float z\n\
        property uchar red\nproperty uchar green\nproperty uchar blue\n\
        element face 1\nproperty list uchar int vertex_indices\nend_header\n\
        0 0 0 255 0 255\n1 0 0 255 0 255\n0 1 0 255 0 255\n3 0 1 2\n";
    for (path, bytes, slot) in [
        (
            "surface.obj",
            obj.as_slice(),
            "material:obj-default:default",
        ),
        ("surface.ply", ply.as_slice(), "material:ply:default"),
    ] {
        let report = import(path, bytes, "()").unwrap();
        let draw = draws(&report.bundle)[0];
        let mesh = MeshAsset::from_cooked(&report.bundle.get(draw.mesh).unwrap().bytes).unwrap();
        assert_eq!(
            mesh.attributes().colors.as_deref().unwrap(),
            [Vec4::new(1.0, 0.0, 1.0, 1.0); 3]
        );
        let reference = draw.material.unwrap();
        assert_eq!(report.material_slots[slot], reference);
        assert!(
            material(&report.bundle, reference)
                .descriptor()
                .use_vertex_colors
        );
    }
}

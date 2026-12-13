use super::*;

const EXTENSIONS: &str = r#"
    "KHR_materials_transmission", "KHR_materials_ior", "KHR_materials_volume",
    "KHR_materials_anisotropy", "KHR_materials_displacement", "KHR_texture_transform"
"#;

#[test]
fn glb_maps_tier2_materials_and_color_0_with_per_primitive_variants() {
    let bytes = glb(1.7, true);
    let meta = meta();
    let bundle = BaoziImporter
        .import(&bytes, &ImportContext::new(&meta, "test"))
        .unwrap();
    let model = ModelAsset::from_cooked(&bundle.primary().bytes).unwrap();
    let [plain, colored, extra] = model.nodes()[0].primitives.as_slice() else {
        panic!("expected three draws")
    };
    let material =
        |reference| Material3dAsset::from_cooked(&bundle.get(reference).unwrap().bytes).unwrap();
    let plain_material = material(plain.material.unwrap());
    let colored_material = material(colored.material.unwrap());
    assert_eq!(plain.material, extra.material);
    assert_ne!(plain.material, colored.material);
    let descriptor = colored_material.descriptor();
    assert!(descriptor.use_vertex_colors);
    assert_eq!(
        plain_material.descriptor(),
        &Material3dDescriptor {
            use_vertex_colors: false,
            ..descriptor.clone()
        }
    );
    assert_eq!(descriptor.transmission_factor, 0.625);
    assert_eq!(descriptor.ior, 1.7);
    assert_eq!(descriptor.thickness_factor, 0.375);
    assert_eq!(descriptor.attenuation_distance, 6.0);
    assert_eq!(
        descriptor.attenuation_color,
        nara_core::LinearRgb::new(0.25, 0.5, 0.75)
    );
    assert_eq!(descriptor.anisotropy_strength, 0.5);
    assert_eq!(descriptor.anisotropy_rotation, -0.25);
    assert_eq!(descriptor.height_scale, 0.125);
    assert_eq!(descriptor.subsurface_factor, 0.0);
    for texture in [
        descriptor.transmission_texture.as_ref(),
        descriptor.thickness_texture.as_ref(),
        descriptor.anisotropy_texture.as_ref(),
    ] {
        let texture = texture.unwrap();
        assert_eq!(texture.uv_set, TextureUvSet::Uv0);
        let image = bundle.get(texture.texture.product_ref().unwrap()).unwrap();
        assert_eq!(image.kind, NpakEntryKind::Image);
        assert_eq!(
            ImageAsset::from_cooked(&image.bytes).unwrap().color_space(),
            ImageColorSpace::Linear
        );
    }
    let height = descriptor.height_texture.as_ref().unwrap();
    assert_ne!(
        height.texture.product_ref().unwrap(),
        descriptor
            .transmission_texture
            .as_ref()
            .unwrap()
            .texture
            .product_ref()
            .unwrap()
    );
    assert_eq!(height.uv_set, TextureUvSet::Uv1);
    assert_eq!(height.uv_transform.offset, Vec2::new(0.25, 0.5));
    assert_eq!(height.uv_transform.scale, Vec2::splat(0.5));
    let mesh = |primitive: &ModelPrimitive| {
        MeshAsset::from_cooked(&bundle.get(primitive.mesh).unwrap().bytes).unwrap()
    };
    assert!(mesh(plain).attributes().colors.is_none());
    assert!(mesh(extra).attributes().colors.is_none());
    let colored = mesh(colored);
    assert_eq!(
        colored.attributes().colors.as_deref(),
        Some(&[Vec4::new(0.25, 0.5, 0.75, 1.0); 3][..])
    );
}

#[test]
fn glb_round_trips_zero_and_high_ior() {
    let meta = meta();
    let context = ImportContext::new(&meta, "test");
    for ior in [0.0, 3.25] {
        let bundle = BaoziImporter.import(&glb(ior, false), &context).unwrap();
        let reference = context.named_subproduct("material:name:Glass").unwrap();
        let material = Material3dAsset::from_cooked(&bundle.get(reference).unwrap().bytes).unwrap();
        assert_eq!(material.descriptor().ior, ior);
    }
}

fn glb(ior: f32, required: bool) -> Vec<u8> {
    let mut buffer: Vec<_> = [
        0.0_f32, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 1.0, 0.25, 0.5,
        0.75, 0.25, 0.5, 0.75, 0.25, 0.5, 0.75,
    ]
    .into_iter()
    .flat_map(f32::to_le_bytes)
    .collect();
    let pixels = png();
    buffer.extend(&pixels);
    let next_image = buffer.len().next_multiple_of(4);
    buffer.resize(next_image, 0);
    buffer.extend(&pixels);
    let required = if required {
        r#""extensionsRequired":["KHR_materials_displacement"],"#
    } else {
        ""
    };
    let json = format!(
        r#"{{
        "asset":{{"version":"2.0"}}, "extensionsUsed":[{EXTENSIONS}], {required}
        "scene":0, "scenes":[{{"nodes":[0]}}], "nodes":[{{"mesh":0}}],
        "buffers":[{{"byteLength":{}}}],
        "bufferViews":[
            {{"buffer":0,"byteLength":36}}, {{"buffer":0,"byteOffset":36,"byteLength":24}},
            {{"buffer":0,"byteOffset":60,"byteLength":36}},
            {{"buffer":0,"byteOffset":96,"byteLength":{}}},
            {{"buffer":0,"byteOffset":{next_image},"byteLength":{}}}
        ],
        "accessors":[
            {{"bufferView":0,"componentType":5126,"type":"VEC3","count":3,"min":[0,0,0],"max":[1,1,0]}},
            {{"bufferView":1,"componentType":5126,"type":"VEC2","count":3}},
            {{"bufferView":2,"componentType":5126,"type":"VEC3","count":3}}
        ],
        "images":[{{"bufferView":3,"mimeType":"image/png"}},{{"bufferView":4,"mimeType":"image/png"}}],
        "textures":[{{"source":0}},{{"source":1}}],
        "materials":[{{"name":"Glass","extensions":{{
            "KHR_materials_transmission":{{"transmissionFactor":0.625,"transmissionTexture":{{"index":0}}}},
            "KHR_materials_ior":{{"ior":{ior}}},
            "KHR_materials_volume":{{"thicknessFactor":0.375,"thicknessTexture":{{"index":0}},"attenuationDistance":6.0,"attenuationColor":[0.25,0.5,0.75]}},
            "KHR_materials_anisotropy":{{"anisotropyStrength":0.5,"anisotropyRotation":-0.25,"anisotropyTexture":{{"index":0}}}},
            "KHR_materials_displacement":{{"displacementFactor":0.125,"displacementTexture":{{"index":1,"extensions":{{"KHR_texture_transform":{{"offset":[0.25,0.5],"scale":[0.5,0.5],"texCoord":1}}}}}}}}
        }}}}],
        "meshes":[{{"primitives":[
            {{"attributes":{{"POSITION":0,"TEXCOORD_0":1,"TEXCOORD_1":1}},"material":0}},
            {{"attributes":{{"POSITION":0,"TEXCOORD_0":1,"TEXCOORD_1":1,"COLOR_0":2}},"material":0}},
            {{"attributes":{{"POSITION":0,"TEXCOORD_0":1,"TEXCOORD_1":1,"COLOR_1":2}},"material":0}}
        ]}}]
    }}"#,
        buffer.len(),
        pixels.len(),
        pixels.len()
    );
    let mut json = json.into_bytes();
    json.resize(json.len().next_multiple_of(4), b' ');
    buffer.resize(buffer.len().next_multiple_of(4), 0);
    let mut bytes = b"glTF\x02\x00\x00\x00".to_vec();
    bytes.extend(((28 + json.len() + buffer.len()) as u32).to_le_bytes());
    bytes.extend((json.len() as u32).to_le_bytes());
    bytes.extend(b"JSON");
    bytes.extend(json);
    bytes.extend((buffer.len() as u32).to_le_bytes());
    bytes.extend(b"BIN\0");
    bytes.extend(buffer);
    bytes
}

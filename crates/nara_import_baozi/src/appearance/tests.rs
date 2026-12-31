use baozi::{AssetPath, ImportReport, Importer, MemoryAssetIo, scene::TextureId};
use image::{ExtendedColorType, ImageEncoder, codecs::png::PngEncoder};
use nara_asset::{
    AssetImporter, AssetMeta, AssetSourcePath, ImportedBundle,
    image::{ImageAsset, ImageFormat},
    model::{MeshAsset, ModelAsset, ModelPrimitive},
};
use nara_core::Vec4;

use super::super::BaoziImporter;
use super::*;

mod alpha_coverage;
mod tier2;

const PIXELS: [u8; 8] = [96, 144, 192, 128, 192, 144, 96, 255];
const OBJ: &[u8] = b"mtllib mats/palette.mtl\nusemtl paint\nv 0 0 0\nv 1 0 0\nv 0 1 0\nvt 0 0\nvt 1 0\nvt 0 1\nf 1/1 2/2 3/3\n";

#[test]
fn newly_parsed_gltf_transmission_extensions_are_rejected() {
    let mut material = Material::pbr_metallic_roughness(Default::default());
    material.dispersion = Some(0.5);
    assert!(matches!(
        material_descriptor(&material, "gltf"),
        Err(MaterialIssue::UnsupportedExtension(
            "KHR_materials_dispersion"
        ))
    ));
    material.dispersion = None;
    material.diffuse_transmission = Some(Default::default());
    assert!(matches!(
        material_descriptor(&material, "gltf"),
        Err(MaterialIssue::UnsupportedExtension(
            "KHR_materials_diffuse_transmission"
        ))
    ));
}

fn png() -> Vec<u8> {
    encode_png(&PIXELS, 1, 2)
}

fn encode_png(pixels: &[u8], width: u32, height: u32) -> Vec<u8> {
    let mut bytes = Vec::new();
    PngEncoder::new(&mut bytes)
        .write_image(pixels, width, height, ExtendedColorType::Rgba8)
        .unwrap();
    bytes
}

fn memory(entries: &[(&str, &[u8])]) -> MemoryAssetIo {
    let mut io = MemoryAssetIo::new();
    for &(path, bytes) in entries {
        io.insert(AssetPath::new(path).unwrap(), bytes);
    }
    io
}

fn import(source: &str, entries: &[(&str, &[u8])]) -> ImportReport {
    Importer::default()
        .read_asset(&memory(entries), &AssetPath::new(source).unwrap())
        .unwrap()
}

fn meta() -> AssetMeta {
    AssetMeta::from_ron(
        r#"AssetMeta(id:"0193a100-1111-7000-8000-000000000001",importer:"nara.baozi",settings:())"#,
    )
    .unwrap()
}

fn import_single_primitive(path: &str, bytes: &[u8]) -> (ImportedBundle, ModelPrimitive) {
    let path = AssetSourcePath::new(path).unwrap();
    let meta = meta();
    let ctx = ImportContext::new(&meta, "pc").with_source_path(&path);
    let bundle = BaoziImporter.import(bytes, &ctx).unwrap();
    let model = ModelAsset::from_cooked(&bundle.primary().bytes).unwrap();
    let mut primitives = model.nodes().iter().flat_map(|node| &node.primitives);
    let primitive = *primitives.next().unwrap();
    assert!(primitives.next().is_none());
    (bundle, primitive)
}

#[test]
fn stl_default_preserves_object_and_facet_colors() {
    let object = Vec4::from_array([32.0, 96.0, 192.0, 128.0].map(|value| value / 255.0));
    let red = Vec4::new(1.0, 0.0, 0.0, 1.0);
    let meta = meta();
    let reference = ImportContext::new(&meta, "pc")
        .named_subproduct("material:stl:default")
        .unwrap();
    let colored_reference = ImportContext::new(&meta, "pc")
        .named_subproduct(&format!("material:vertex-colors:{reference}"))
        .unwrap();

    for attributes in [&[0_u16][..], &[0, 0x801f][..]] {
        let mut bytes = vec![0; 80];
        bytes[..10].copy_from_slice(b"COLOR=\x20\x60\xc0\x80");
        bytes.extend((attributes.len() as u32).to_le_bytes());
        for &attribute in attributes {
            let facet = [
                0.0_f32, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0,
            ];
            bytes.extend(facet.into_iter().flat_map(f32::to_le_bytes));
            bytes.extend(attribute.to_le_bytes());
        }
        let (bundle, primitive) = import_single_primitive("colored.stl", &bytes);
        let facet_colors = attributes.len() > 1;
        let expected = if facet_colors {
            colored_reference
        } else {
            reference
        };
        assert_eq!(primitive.material, Some(expected));
        let product = bundle.get(expected).unwrap();
        assert_eq!(product.kind, NpakEntryKind::Material3d);
        let material = Material3dAsset::from_cooked(&product.bytes).unwrap();
        let mesh = MeshAsset::from_cooked(&bundle.get(primitive.mesh).unwrap().bytes).unwrap();
        let base_color = if attributes.len() == 1 {
            assert!(mesh.attributes().colors.is_none());
            Color::rgba(object.x, object.y, object.z, object.w)
        } else {
            let colors = mesh.attributes().colors.as_deref().unwrap();
            assert_eq!(colors.len(), 6);
            assert_eq!(colors.iter().filter(|&&color| color == object).count(), 3);
            assert_eq!(colors.iter().filter(|&&color| color == red).count(), 3);
            Color::WHITE
        };
        assert_eq!(
            material.descriptor(),
            &Material3dDescriptor {
                base_color,
                alpha_mode: nara_asset::AlphaMode::Blend(nara_asset::BlendMode::Premultiplied),
                use_vertex_colors: facet_colors,
                ..Default::default()
            }
        );
    }
}

#[test]
fn ply_assigns_a_material_with_vertex_colors() {
    let ply = b"ply\nformat ascii 1.0\nelement vertex 3\n\
        property float x\nproperty float y\nproperty float z\n\
        property uchar red\nproperty uchar green\nproperty uchar blue\n\
        element face 1\nproperty list uchar int vertex_indices\nend_header\n\
        0 0 0 255 0 255\n1 0 0 255 0 255\n0 1 0 255 0 255\n3 0 1 2\n";
    let (bundle, primitive) = import_single_primitive("colored.ply", ply);
    let product = bundle.get(primitive.material.unwrap()).unwrap();
    let material = Material3dAsset::from_cooked(&product.bytes).unwrap();
    assert!(material.descriptor().use_vertex_colors);
    let mesh = MeshAsset::from_cooked(&bundle.get(primitive.mesh).unwrap().bytes).unwrap();
    assert_eq!(
        mesh.attributes().colors.as_deref().unwrap(),
        [Vec4::new(1.0, 0.0, 1.0, 1.0); 3]
    );
}

fn gltf(image: &[u8]) -> ImportReport {
    let json = br#"{
      "asset": {"version": "2.0"},
      "extensionsUsed": ["KHR_materials_emissive_strength"],
      "scene": 0,
      "scenes": [{"nodes": [0]}],
      "nodes": [{"mesh": 0}],
      "meshes": [{"primitives": [
        {"attributes": {"POSITION":0,"NORMAL":1,"TEXCOORD_0":2,"TEXCOORD_1":2,"TANGENT":3},"material":1},
        {"attributes": {"POSITION":0,"NORMAL":1}}
      ]}],
      "buffers": [{"uri":"mesh.bin","byteLength":144}],
      "bufferViews": [
        {"buffer":0,"byteOffset":0,"byteLength":36},
        {"buffer":0,"byteOffset":36,"byteLength":36},
        {"buffer":0,"byteOffset":72,"byteLength":24},
        {"buffer":0,"byteOffset":96,"byteLength":48}
      ],
      "accessors": [
        {"bufferView":0,"componentType":5126,"type":"VEC3","count":3,"min":[0,0,0],"max":[1,1,0]},
        {"bufferView":1,"componentType":5126,"type":"VEC3","count":3},
        {"bufferView":2,"componentType":5126,"type":"VEC2","count":3},
        {"bufferView":3,"componentType":5126,"type":"VEC4","count":3}
      ],
      "images": [{"uri":"unused.png"},{"uri":"shared.png","mimeType":"image/png"}],
      "samplers": [{"minFilter":9986,"magFilter":9729,"wrapS":33648,"wrapT":33071},{"minFilter":9729}],
      "textures": [{"source":1,"sampler":0},{"source":1,"sampler":1}],
      "materials": [{},{
        "name":"Surface",
        "pbrMetallicRoughness": {
          "baseColorFactor": [0.25,0.5,0.75,0.5],
          "metallicFactor":0.75,"roughnessFactor":0.25,
          "baseColorTexture": {"index":0},"metallicRoughnessTexture":{"index":0}
        },
        "normalTexture":{"index":1,"texCoord":1,"scale":0.5},
        "occlusionTexture":{"index":0,"strength":0.25},
        "emissiveTexture":{"index":0},"emissiveFactor":[0.25,0.5,1],
        "extensions":{"KHR_materials_emissive_strength":{"emissiveStrength":2}},
        "alphaMode":"MASK","alphaCutoff":0.375,"doubleSided":true
      }]
    }"#;
    let positions = [0.0_f32, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0];
    let normals = [0.0, 0.0, 1.0].repeat(3);
    let uvs = [0.0, 0.0, 1.0, 0.0, 0.0, 1.0];
    let tangents = [1.0, 0.0, 0.0, 1.0].repeat(3);
    let buffer: Vec<u8> = positions
        .into_iter()
        .chain(normals)
        .chain(uvs)
        .chain(tangents)
        .flat_map(f32::to_le_bytes)
        .collect();
    import(
        "mesh.gltf",
        &[
            ("mesh.gltf", json),
            ("mesh.bin", &buffer),
            ("shared.png", image),
        ],
    )
}

fn obj(map_options: &str) -> ImportReport {
    let mtl = format!(
        "newmtl paint\nKd 0.25 0.5 0.75\nKs 0.1 0.1 0.1\nNs 8\nd 0.5\nKe 0.25 0 0\nmap_Kd {map_options}../tile.png\n"
    );
    import(
        "mesh.obj",
        &[
            ("mesh.obj", OBJ),
            ("mats/palette.mtl", mtl.as_bytes()),
            ("tile.png", &png()),
        ],
    )
}

#[test]
fn gltf_bakes_by_texture_use_and_preserves_the_five_slots() {
    let report = gltf(&encode_png(&[128, 128, 255, 128].repeat(16), 4, 4));
    let meta = meta();
    let ctx = ImportContext::new(&meta, "pc");
    let mut products = Vec::new();
    let format = report.format.id;
    let prepared = super::super::geometry::prepare(report.scene, format, &mut Vec::new()).unwrap();
    let scene = &prepared.scene;
    let EncodedAppearance {
        materials: refs, ..
    } = encode(
        scene,
        format,
        &ctx,
        &BaoziImportSettings::default(),
        &mut products,
        &mut Vec::new(),
    )
    .unwrap();
    let selected = ctx.named_subproduct("material:name:Surface").unwrap();
    let implicit = ctx.named_subproduct("material:gltf:default").unwrap();
    let product = |reference| {
        products
            .iter()
            .find(|product| product.reference == reference)
            .unwrap()
    };
    let mesh = &scene.meshes[0];
    assert!(
        mesh.primitives
            .iter()
            .enumerate()
            .all(|(index, _)| refs.contains_key(&(MeshId(0), index)))
    );
    assert_eq!(products.len(), 7);
    assert_eq!(product(selected).kind, NpakEntryKind::Material3d);
    assert_eq!(
        Material3dAsset::from_cooked(&product(implicit).bytes)
            .unwrap()
            .descriptor()
            .metallic,
        1.0
    );

    let material = Material3dAsset::from_cooked(&product(selected).bytes).unwrap();
    let d = material.descriptor();
    assert_eq!(d.base_color, Color::rgba(0.25, 0.5, 0.75, 0.5));
    assert_eq!((d.metallic, d.roughness), (0.75, 0.25));
    assert_eq!(d.emissive, nara_core::LinearRgb::new(0.5, 1.0, 2.0));
    assert_eq!((d.normal_scale, d.occlusion_strength), (0.5, 0.25));
    assert_eq!(d.alpha_mode, nara_asset::AlphaMode::Mask { cutoff: 0.375 });
    assert!(d.double_sided);

    let base = d.base_color_texture.as_ref().unwrap();
    let mr = d.metallic_roughness_texture.as_ref().unwrap();
    let normal = d.normal_texture.as_ref().unwrap();
    let emissive = d.emissive_texture.as_ref().unwrap();
    assert_ne!(
        base.texture.product_ref().unwrap(),
        emissive.texture.product_ref().unwrap()
    );
    assert_eq!(
        base.texture.product_ref().unwrap(),
        ctx.named_subproduct("image:srgb-mask-192:uri:shared.png")
            .unwrap()
    );
    assert_eq!(
        emissive.texture.product_ref().unwrap(),
        ctx.named_subproduct("image:srgb:uri:shared.png").unwrap()
    );
    assert_eq!(base.uv_set, TextureUvSet::Uv0);
    assert_eq!(normal.uv_set, TextureUvSet::Uv1);
    assert_eq!(normal.sampler.address_mode_u, AddressMode::Repeat);
    assert_eq!(normal.sampler.mipmap_filter, MipmapFilterMode::BaseOnly);
    assert_eq!(
        base.sampler,
        SamplerDescriptor {
            min_filter: FilterMode::Nearest,
            mag_filter: FilterMode::Linear,
            mipmap_filter: MipmapFilterMode::Linear,
            address_mode_u: AddressMode::MirrorRepeat,
            address_mode_v: AddressMode::ClampToEdge,
            ..SamplerDescriptor::LINEAR_CLAMP
        }
    );
    assert_eq!(product(selected).dependencies.len(), 5);
    for (image_ref, color, format) in [
        (
            base.texture.product_ref().unwrap(),
            ImageColorSpace::Srgb,
            ImageFormat::Rgba8,
        ),
        (
            emissive.texture.product_ref().unwrap(),
            ImageColorSpace::Srgb,
            ImageFormat::Bc7,
        ),
        (
            mr.texture.product_ref().unwrap(),
            ImageColorSpace::Linear,
            ImageFormat::Bc7,
        ),
        (
            normal.texture.product_ref().unwrap(),
            ImageColorSpace::Linear,
            ImageFormat::Bc7,
        ),
        (
            d.occlusion_texture
                .as_ref()
                .unwrap()
                .texture
                .product_ref()
                .unwrap(),
            ImageColorSpace::Linear,
            ImageFormat::Bc4,
        ),
    ] {
        assert!(product(selected).dependencies.contains(&image_ref));
        let image = ImageAsset::from_cooked(&product(image_ref).bytes).unwrap();
        assert_eq!(image.color_space(), color);
        assert_eq!(
            image
                .flags()
                .contains(nara_asset::image::ImageFlags::NORMAL_MAP),
            image_ref == normal.texture.product_ref().unwrap()
        );
        assert_eq!(image.format(), format);
        assert_eq!(image.mip_level_count(), 3);
        let tail = image.mips().last().unwrap();
        assert_eq!((tail.extent.width, tail.extent.height), (1, 1));
        assert_eq!(tail.bytes.len(), format.bytes_per_block() as usize);
    }
}

#[test]
fn gltf_image_keys_keep_name_uri_and_index_namespaces_disjoint() {
    use baozi::scene::{Image, ImageData};

    let pixels = png();
    let mut scene = Scene::new();
    let names_and_uris = [
        (Some("shared.png"), Some("named.png"), "name:shared.png"),
        (Some("repeated"), Some("shared.png"), "uri:shared.png"),
        (Some("repeated"), Some("twice.png"), "gltf:2"),
        (None, Some("twice.png"), "gltf:3"),
        (Some(""), None, "gltf:4"),
        (Some("gltf:4"), None, "name:gltf:4"),
    ];
    let ids = names_and_uris.map(|(name, uri, _)| {
        let mut image = Image::new(ImageData::Encoded {
            bytes: pixels.as_slice().into(),
            media_type: Some("image/png".into()),
            uri: uri.map(str::to_owned),
        });
        image.name = name.map(str::to_owned);
        image.source_index = Some(scene.images.len() as u32);
        scene.add_image(image)
    });

    let meta = meta();
    let ctx = ImportContext::new(&meta, "pc");
    let mut images = images::Images::new(&scene, "gltf", Default::default());
    for (id, (_, _, key)) in ids.into_iter().zip(names_and_uris) {
        assert_eq!(
            images
                .request(
                    &scene,
                    "gltf",
                    &ctx,
                    id,
                    ImageProfile::Srgb,
                    &BTreeMap::new()
                )
                .unwrap(),
            ctx.named_subproduct(&format!("image:srgb:{key}")).unwrap(),
        );
    }
    let mut products = Vec::new();
    images.encode("gltf", &mut products).unwrap();
    assert_eq!(products.len(), ids.len());
}

#[test]
fn gltf_unnamed_external_uri_image_survives_decoy_prepend_and_rejects_duplicate_uris() {
    let meta = meta();
    let ctx = ImportContext::new(&meta, "pc");
    let encode_gltf = |images_json: &str, textures_json: &str, material_tex_index: usize| {
        let emissive = if material_tex_index == 1 {
            r#", "emissiveTexture": {"index": 0}"#
        } else {
            ""
        };
        let json = format!(
            r#"{{
              "asset": {{"version": "2.0"}},
              "scene": 0,
              "scenes": [{{"nodes": [0]}}],
              "nodes": [{{"mesh": 0}}],
              "meshes": [{{"primitives": [{{"attributes": {{"POSITION": 0, "TEXCOORD_0": 1}}, "material": 0}}]}}],
              "buffers": [{{"uri": "mesh.bin", "byteLength": 60}}],
              "bufferViews": [
                {{"buffer": 0, "byteOffset": 0, "byteLength": 36}},
                {{"buffer": 0, "byteOffset": 36, "byteLength": 24}}
              ],
              "accessors": [
                {{"bufferView": 0, "componentType": 5126, "type": "VEC3", "count": 3, "min": [0, 0, 0], "max": [1, 1, 0]}},
                {{"bufferView": 1, "componentType": 5126, "type": "VEC2", "count": 3}}
              ],
              "images": [{images_json}],
              "textures": [{textures_json}],
              "materials": [{{"name": "Panel", "pbrMetallicRoughness": {{"baseColorTexture": {{"index": {material_tex_index}}}}}{emissive}}}]
            }}"#
        );
        let positions = [0.0_f32, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0];
        let uvs = [0.0_f32, 0.0, 1.0, 0.0, 0.0, 1.0];
        let buffer: Vec<u8> = positions
            .into_iter()
            .chain(uvs)
            .flat_map(f32::to_le_bytes)
            .collect();
        let pixels = png();
        let report = import(
            "panel.gltf",
            &[
                ("panel.gltf", json.as_bytes()),
                ("mesh.bin", &buffer),
                ("albedo.png", &pixels),
                ("decoy.png", &pixels),
            ],
        );
        let mut products = Vec::new();
        let format = report.format.id;
        let prepared =
            super::super::geometry::prepare(report.scene, format, &mut Vec::new()).unwrap();
        encode(
            &prepared.scene,
            format,
            &ctx,
            &BaoziImportSettings::default(),
            &mut products,
            &mut Vec::new(),
        )
        .unwrap();
        let material_ref = ctx.named_subproduct("material:name:Panel").unwrap();
        let material_bytes = &products
            .iter()
            .find(|product| product.reference == material_ref)
            .unwrap()
            .bytes;
        let material = Material3dAsset::from_cooked(material_bytes).unwrap();
        material
            .descriptor()
            .base_color_texture
            .as_ref()
            .unwrap()
            .texture
            .product_ref()
            .unwrap()
    };

    let original = encode_gltf(r#"{"uri": "albedo.png"}"#, r#"{"source": 0}"#, 0);
    let reordered = encode_gltf(
        r#"{"uri": "decoy.png"}, {"uri": "albedo.png"}"#,
        r#"{"source": 0}, {"source": 1}"#,
        1,
    );
    let expected_uri = ctx.named_subproduct("image:srgb:uri:albedo.png").unwrap();
    assert_eq!(original, expected_uri);
    assert_eq!(reordered, expected_uri);

    let duplicate = encode_gltf(
        r#"{"uri": "albedo.png"}, {"uri": "albedo.png"}"#,
        r#"{"source": 0}, {"source": 1}"#,
        1,
    );
    assert_eq!(
        duplicate,
        ctx.named_subproduct("image:srgb:gltf:1").unwrap()
    );
    assert_ne!(duplicate, expected_uri);
}

#[test]
fn gltf_cooks_authored_texture_rotation_in_top_left_uv_space() {
    let gltf = br#"{
      "asset":{"version":"2.0"}, "extensionsUsed":["KHR_texture_transform"],
      "scene":0, "scenes":[{"nodes":[0]}], "nodes":[{"mesh":0}],
      "buffers":[{"byteLength":60,"uri":"data:application/octet-stream;base64,AAAAAAAAAAAAAAAAAACAPwAAAAAAAAAAAAAAAAAAgD8AAAAAAAAAPgAAwD4AAGA/AADAPgAAAD4AAGA/"}],
      "bufferViews":[{"buffer":0,"byteLength":36},{"buffer":0,"byteOffset":36,"byteLength":24}],
      "accessors":[
        {"bufferView":0,"componentType":5126,"count":3,"type":"VEC3","min":[0,0,0],"max":[1,1,0]},
        {"bufferView":1,"componentType":5126,"count":3,"type":"VEC2"}
      ],
      "images":[{"uri":"data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGNoaPj/HwAGggL/s75RMwAAAABJRU5ErkJggg=="}],
      "textures":[{"source":0}],
      "materials":[{"pbrMetallicRoughness":{"baseColorTexture":{
        "index":0,"extensions":{"KHR_texture_transform":{"offset":[0.25,0.5],"scale":[2,3],"rotation":0.75}}
      }}}],
      "meshes":[{"primitives":[{"attributes":{"POSITION":0,"TEXCOORD_0":1},"material":0}]}]
    }"#;
    let (bundle, primitive) = import_single_primitive("rotated.gltf", gltf);
    let mesh = MeshAsset::from_cooked(&bundle.get(primitive.mesh).unwrap().bytes).unwrap();
    let sample_uv = Vec2::new(0.125, 0.375);
    assert!(
        mesh.attributes()
            .tex_coords_0
            .as_ref()
            .unwrap()
            .contains(&sample_uv)
    );

    let product = bundle.get(primitive.material.unwrap()).unwrap();
    let material = Material3dAsset::from_cooked(&product.bytes).unwrap();
    let transform = material
        .descriptor()
        .base_color_texture
        .as_ref()
        .unwrap()
        .uv_transform;
    assert_eq!(
        transform,
        UvTransform2d {
            offset: Vec2::new(0.25, 0.5),
            scale: Vec2::new(2.0, 3.0),
            rotation: 0.75,
        }
    );
    assert!(
        transform
            .apply(sample_uv)
            .abs_diff_eq(Vec2::new(1.199_765_8, 1.152_740_2), 1e-6)
    );
}

#[test]
fn baozi_pivot_is_folded_after_top_left_rotation_and_scaling() {
    let mut binding = TextureBinding::new(TextureRole::BaseColor, TextureId(0));
    binding.transform.offset = [0.25, -0.125].into();
    binding.transform.scale = [2.0, 3.0].into();
    binding.transform.rotation = std::f32::consts::FRAC_PI_2;
    binding.transform.pivot = [0.375, 0.625].into();

    let (_, _, transform) = texture_options(&binding).unwrap();
    assert!(transform.offset.abs_diff_eq(Vec2::new(-1.25, 1.25), 1e-6));
    assert!(
        transform
            .apply(Vec2::new(0.5, 0.875))
            .abs_diff_eq(Vec2::new(1.375, 0.25), 1e-6)
    );
}

#[test]
fn emissive_components_can_round_to_zero_but_cannot_overflow() {
    let report = gltf(&png());
    let material = report
        .scene
        .materials
        .iter()
        .find(|material| material.name.as_deref() == Some("Surface"))
        .unwrap();
    let tiny = f32::from_bits(1);
    assert_eq!(
        emissive(material, tiny).unwrap(),
        nara_core::LinearRgb::new(0.0, tiny, 2.0 * tiny)
    );
    assert_eq!(
        emissive(material, f32::MAX),
        Err("effective emissive factor exceeds the f32 range")
    );
}

#[test]
fn obj_uses_rough_diffuse_and_the_mtl_qualified_image() {
    let report = obj("");
    let meta = meta();
    let ctx = ImportContext::new(&meta, "pc");
    let mut products = Vec::new();
    encode(
        &report.scene,
        report.format.id,
        &ctx,
        &BaoziImportSettings::default(),
        &mut products,
        &mut Vec::new(),
    )
    .unwrap();
    assert_eq!(products.len(), 2);
    let material = products
        .iter()
        .find(|product| product.kind == NpakEntryKind::Material3d)
        .unwrap();
    assert_eq!(
        material.reference,
        ctx.named_subproduct("material:obj:paint").unwrap()
    );
    let material = Material3dAsset::from_cooked(&material.bytes).unwrap();
    let d = material.descriptor();
    assert_eq!(d.base_color, Color::rgba(0.25, 0.5, 0.75, 0.5));
    assert_eq!((d.metallic, d.roughness), (0.0, 1.0));
    assert_eq!(d.emissive, nara_core::LinearRgb::new(0.25, 0.0, 0.0));
    assert_eq!(
        d.alpha_mode,
        nara_asset::AlphaMode::Blend(nara_asset::BlendMode::Premultiplied)
    );
    let texture = d.base_color_texture.as_ref().unwrap();
    assert_eq!(texture.sampler.address_mode_u, AddressMode::Repeat);
    let image = products
        .iter()
        .find(|product| product.reference == texture.texture.product_ref().unwrap())
        .unwrap();
    let image = ImageAsset::from_cooked(&image.bytes).unwrap();
    assert_eq!(image.color_space(), ImageColorSpace::Srgb);
    assert_eq!(image.format(), ImageFormat::Rgba8);
    assert_eq!(image.mip_level_count(), 2);
    assert_eq!(image.pixels(), PIXELS);
}

#[test]
fn unsupported_mtl_sampling_reports_the_binding_and_leaves_products_untouched() {
    let meta = meta();
    let ctx = ImportContext::new(&meta, "pc");
    let mut products = Vec::new();
    let report = obj("-clamp on ");
    let error = encode(
        &report.scene,
        report.format.id,
        &ctx,
        &BaoziImportSettings::default(),
        &mut products,
        &mut Vec::new(),
    )
    .unwrap_err()
    .to_string();
    assert!(
        error.contains("Diffuse texture") && error.contains("Decal addressing"),
        "{error}"
    );
    assert!(products.is_empty());
}

#[test]
fn a_declared_but_unavailable_mtl_image_fails_conversion() {
    let io = memory(&[
        ("mesh.obj", OBJ),
        ("mats/palette.mtl", b"newmtl paint\nmap_Kd ../missing.png\n"),
    ]);
    let report = Importer::default()
        .read_asset(&io, &AssetPath::new("mesh.obj").unwrap())
        .unwrap();
    let meta = meta();
    let error = encode(
        &report.scene,
        report.format.id,
        &ImportContext::new(&meta, "pc"),
        &BaoziImportSettings::default(),
        &mut Vec::new(),
        &mut Vec::new(),
    )
    .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("declared map_Kd image is unavailable")
    );
}

#[test]
fn mtoon_scalar_maps_require_shader_channels() {
    for (role, channel) in [
        (TextureRole::OutlineWidth, Swizzle::GREEN),
        (TextureRole::UvAnimationMask, Swizzle::BLUE),
    ] {
        let mut binding = TextureBinding::new(role, TextureId(0));
        assert_eq!(binding.swizzle, channel);
        texture_options(&binding).unwrap();
        binding.swizzle = Swizzle::RED;
        assert_eq!(
            texture_options(&binding).unwrap_err(),
            "unsupported channel mapping"
        );
    }
}

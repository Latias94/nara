use super::*;
use crate::{ModelImportReport, import_with_report};
use nara_asset::model::{
    GlbExportMaterial, GlbExportTexture, Indices, MeshAttributes, MeshTopology, SubMeshRange,
    export_mesh_to_glb,
};
use nara_core::Vec3;

const MATERIALS: [&str; 7] = [
    r#"{"name":"Default","alphaMode":"MASK","pbrMetallicRoughness":{"baseColorTexture":{"index":0}},"emissiveTexture":{"index":1},"emissiveFactor":[1,1,1]}"#,
    r#"{"name":"Nearby","alphaMode":"MASK","alphaCutoff":0.5001,"pbrMetallicRoughness":{"baseColorTexture":{"index":1}}}"#,
    r#"{"name":"Factor","alphaMode":"MASK","alphaCutoff":0.25,"pbrMetallicRoughness":{"baseColorTexture":{"index":0},"baseColorFactor":[1,1,1,0.5]}}"#,
    r#"{"name":"Higher","alphaMode":"MASK","alphaCutoff":0.75,"pbrMetallicRoughness":{"baseColorTexture":{"index":0}}}"#,
    r#"{"name":"Opaque","pbrMetallicRoughness":{"baseColorTexture":{"index":0}}}"#,
    r#"{"name":"Blend","alphaMode":"BLEND","pbrMetallicRoughness":{"baseColorTexture":{"index":0}}}"#,
    r#"{"name":"Hidden","alphaMode":"MASK","alphaCutoff":0.75,"pbrMetallicRoughness":{"baseColorTexture":{"index":0},"baseColorFactor":[1,1,1,0.5]}}"#,
];
const COLOR_SLOT: &str = "image:srgb:uri:leaves.png";
const MASK_SLOT: &str = "image:srgb-mask-128:uri:leaves.png";
const HIGHER_MASK_SLOT: &str = "image:srgb-mask-192:uri:leaves.png";

fn encode_materials(
    materials: &[&str],
    ctx: &ImportContext<'_>,
    settings: &BaoziImportSettings,
) -> (EncodedAppearance, Vec<ImportedProduct>) {
    let primitives = (0..materials.len())
        .map(|index| {
            format!(
                r#"{{"attributes":{{"POSITION":0,"NORMAL":1,"TEXCOORD_0":2}},"material":{index}}}"#
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    let materials = materials.join(",");
    let json = format!(
        r#"{{
          "asset":{{"version":"2.0"}},
          "scene":0,"scenes":[{{"nodes":[0]}}],"nodes":[{{"mesh":0}}],
          "meshes":[{{"primitives":[{primitives}]}}],
          "buffers":[{{"uri":"mesh.bin","byteLength":96}}],
          "bufferViews":[
            {{"buffer":0,"byteOffset":0,"byteLength":36}},
            {{"buffer":0,"byteOffset":36,"byteLength":36}},
            {{"buffer":0,"byteOffset":72,"byteLength":24}}
          ],
          "accessors":[
            {{"bufferView":0,"componentType":5126,"type":"VEC3","count":3,"min":[0,0,0],"max":[1,1,0]}},
            {{"bufferView":1,"componentType":5126,"type":"VEC3","count":3}},
            {{"bufferView":2,"componentType":5126,"type":"VEC2","count":3}}
          ],
          "images":[{{"uri":"leaves.png"}}],
          "samplers":[{{"minFilter":9987}},{{"minFilter":9984}}],
          "textures":[{{"source":0,"sampler":0}},{{"source":0,"sampler":1}}],
          "materials":[{materials}]
        }}"#,
    );
    let positions = [0.0_f32, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0];
    let normals = [0.0_f32, 0.0, 1.0].repeat(3);
    let uvs = [0.0_f32, 0.0, 1.0, 0.0, 0.0, 1.0];
    let buffer: Vec<_> = positions
        .into_iter()
        .chain(normals)
        .chain(uvs)
        .flat_map(f32::to_le_bytes)
        .collect();
    // Unaligned RGBA8 source with twelve covered base texels. A color-only mip loses them all.
    let pixels: Vec<_> = (0..48_usize)
        .flat_map(|index| {
            let (x, y) = (index % 8, index / 8);
            let alpha = if x.is_multiple_of(2) && y.is_multiple_of(2) {
                255
            } else if x / 2 + 4 * (y / 2) < 3 {
                64
            } else {
                0
            };
            [64, 128, 96, alpha]
        })
        .collect();
    let png = encode_png(&pixels, 8, 6);
    let report = import(
        "leaves.gltf",
        &[
            ("leaves.gltf", json.as_bytes()),
            ("mesh.bin", &buffer),
            ("leaves.png", &png),
        ],
    );
    let format = report.format.id;
    let mut products = Vec::new();
    let appearance = encode(
        &report.scene,
        format,
        ctx,
        settings,
        &mut products,
        &mut Vec::new(),
    )
    .unwrap();
    (appearance, products)
}

fn material(products: &[ImportedProduct], ctx: &ImportContext<'_>, name: &str) -> Material3dAsset {
    let reference = ctx
        .named_subproduct(&format!("material:name:{name}"))
        .unwrap();
    let product = products
        .iter()
        .find(|product| product.reference == reference)
        .unwrap();
    Material3dAsset::from_cooked(&product.bytes).unwrap()
}

fn image(products: &[ImportedProduct], reference: AssetProductRef) -> ImageAsset {
    let product = products
        .iter()
        .find(|product| product.reference == reference)
        .unwrap();
    assert_eq!(product.kind, NpakEntryKind::Image);
    ImageAsset::from_cooked(&product.bytes).unwrap()
}

fn mip_coverage(image: &ImageAsset, level: usize, cutoff: f32) -> usize {
    image
        .mips()
        .nth(level)
        .unwrap()
        .bytes
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|pixel| f32::from(pixel[3]) / 255.0 >= cutoff)
        .count()
}

#[test]
fn gltf_masks_share_quantized_effective_cutoffs_and_preserve_coverage() {
    let meta = meta();
    let ctx = ImportContext::new(&meta, "pc");
    let settings = BaoziImportSettings::default();
    let (appearance, products) = encode_materials(&MATERIALS, &ctx, &settings);
    assert_eq!(appearance.texture_slots.len(), 3);
    let [regular, masked, higher] = [COLOR_SLOT, MASK_SLOT, HIGHER_MASK_SLOT].map(|key| {
        let reference = ctx.named_subproduct(key).unwrap();
        assert_eq!(appearance.texture_slots[key], reference);
        reference
    });
    for (reference, names) in [
        (regular, &["Opaque", "Blend", "Hidden"][..]),
        (masked, &["Default", "Nearby", "Factor"][..]),
        (higher, &["Higher"][..]),
    ] {
        for name in names {
            assert_eq!(
                material(&products, &ctx, name)
                    .descriptor()
                    .base_color_texture
                    .as_ref()
                    .unwrap()
                    .texture
                    .product_ref()
                    .unwrap(),
                reference,
                "{name}",
            );
        }
    }
    let default = material(&products, &ctx, "Default");
    assert_eq!(
        default
            .descriptor()
            .emissive_texture
            .as_ref()
            .unwrap()
            .texture
            .product_ref()
            .unwrap(),
        regular
    );
    assert_eq!(
        default.descriptor().alpha_mode,
        nara_asset::AlphaMode::Mask { cutoff: 0.5 }
    );
    let color = image(&products, regular);
    for (reference, cutoff) in [(masked, 0.5), (higher, 0.75)] {
        let coverage = image(&products, reference);
        assert_eq!(coverage.format(), ImageFormat::Rgba8);
        assert_eq!(coverage.color_space(), ImageColorSpace::Srgb);
        assert_eq!(coverage.pixels(), color.pixels());
        assert_eq!(mip_coverage(&coverage, 0, cutoff), 12);
        assert_eq!(mip_coverage(&coverage, 1, cutoff), 3);
        assert_eq!(mip_coverage(&color, 1, cutoff), 0);
    }
    assert_ne!(image(&products, masked), image(&products, higher));

    let mut reordered = MATERIALS;
    reordered.reverse();
    let (new_appearance, new_products) = encode_materials(&reordered, &ctx, &settings);
    assert_eq!(new_appearance.texture_slots, appearance.texture_slots);
    for product in products
        .iter()
        .filter(|product| product.kind == NpakEntryKind::Image)
    {
        assert_eq!(
            new_products
                .iter()
                .find(|candidate| candidate.reference == product.reference)
                .unwrap()
                .bytes,
            product.bytes,
        );
    }
}

#[test]
fn gltf_mask_override_slots_use_canonical_quantized_keys() {
    const TARGET: &str = "0193a100-1111-7000-8000-000000000022";
    let override_meta = |slot| {
        AssetMeta::from_ron(format!(
            r#"AssetMeta(id:"0193a100-1111-7000-8000-000000000001",importer:"nara.baozi",settings:(texture_overrides:{{"{slot}":(source:"{TARGET}",product:(kind:"primary"))}}))"#,
        ))
        .unwrap()
    };
    let meta = override_meta(MASK_SLOT);
    let ctx = ImportContext::new(&meta, "pc");
    let settings = BaoziImportSettings::read(&ctx).unwrap();
    let (appearance, products) = encode_materials(&MATERIALS, &ctx, &settings);
    let target = AssetProductRef::primary(TARGET.parse().unwrap());
    assert_eq!(appearance.texture_slots[MASK_SLOT], target);
    for name in ["Default", "Nearby", "Factor"] {
        assert_eq!(
            material(&products, &ctx, name)
                .descriptor()
                .base_color_texture
                .as_ref()
                .unwrap()
                .texture
                .product_ref()
                .unwrap(),
            target
        );
    }
    assert_eq!(
        products
            .iter()
            .filter(|product| product.kind == NpakEntryKind::Image)
            .count(),
        2
    );
    for slot in [
        "image:srgb-mask-0128:uri:leaves.png",
        "image:srgb-mask-256:uri:leaves.png",
        "image:srgb-mask--1:uri:leaves.png",
    ] {
        let meta = override_meta(slot);
        assert!(BaoziImportSettings::read(&ImportContext::new(&meta, "pc")).is_err());
    }
}

fn import_mask_primitives(ctx: &ImportContext<'_>, alphas: &[[f32; 3]]) -> ModelImportReport {
    import_with_report(&mask_bytes(alphas), ctx).unwrap()
}
fn mask_bytes(alphas: &[[f32; 3]]) -> Vec<u8> {
    let mesh = MeshAsset::from_streams(
        [Vec3::ZERO, Vec3::X, Vec3::Y].repeat(alphas.len()),
        Indices::U16((0..(3 * alphas.len()) as u16).collect()),
        MeshAttributes {
            normals: Some(vec![Vec3::Z; 3 * alphas.len()]),
            tex_coords_0: Some([Vec2::ZERO, Vec2::X, Vec2::Y].repeat(alphas.len())),
            colors: Some(
                alphas
                    .iter()
                    .flatten()
                    .map(|&alpha| Vec4::new(1.0, 1.0, 1.0, alpha))
                    .collect(),
            ),
            ..Default::default()
        },
        MeshTopology::TriangleList,
        (0..alphas.len())
            .map(|index| SubMeshRange {
                first_index: index as u32 * 3,
                index_count: 3,
            })
            .collect(),
    )
    .unwrap();
    export_mesh_to_glb(
        &mesh,
        &GlbExportMaterial {
            name: "Leaves",
            base_color: Color::rgba(1.0, 1.0, 1.0, 0.5),
            alpha_mode: nara_asset::AlphaMode::Mask { cutoff: 0.25 },
            base_color_texture: Some(GlbExportTexture::Rgba8 {
                width: 2,
                height: 2,
                pixels: &[
                    0, 255, 0, 255, 255, 0, 255, 0, 255, 0, 255, 0, 0, 255, 0, 255,
                ],
            }),
            ..Default::default()
        },
    )
    .unwrap()
}

#[test]
fn indexed_primitives_share_material_variants_by_quantized_effective_vertex_alpha() {
    let meta = meta();
    let path = AssetSourcePath::new("leaves.glb").unwrap();
    let ctx = ImportContext::new(&meta, "pc").with_source_path(&path);
    let report = import_mask_primitives(
        &ctx,
        &[[1.0; 3], [2.0 / 3.0; 3], [0.6667; 3], [0.5, 1.0, 1.0]],
    );
    let model = ModelAsset::from_cooked(&report.bundle.primary().bytes).unwrap();
    let refs: Vec<_> = model
        .nodes()
        .iter()
        .flat_map(|node| &node.primitives)
        .map(|primitive| primitive.material.unwrap())
        .collect();
    assert_eq!(refs.len(), 4);
    assert_eq!(report.material_slots["material:name:Leaves"], refs[0]);
    assert_eq!(refs[1], refs[2]);
    assert_ne!(refs[0], refs[1]);
    assert_eq!(refs[0], refs[3]);
    assert_eq!(report.texture_slots.len(), 2);
    for (reference, slot) in refs.into_iter().zip([
        "image:srgb-mask-128:gltf:0",
        "image:srgb-mask-192:gltf:0",
        "image:srgb-mask-192:gltf:0",
        "image:srgb-mask-128:gltf:0",
    ]) {
        let product = report.bundle.get(reference).unwrap();
        let image = report.texture_slots[slot];
        assert_eq!(product.dependencies, [image]);
        let material = Material3dAsset::from_cooked(&product.bytes).unwrap();
        assert!(material.descriptor().use_vertex_colors);
        assert_eq!(
            material
                .descriptor()
                .base_color_texture
                .as_ref()
                .unwrap()
                .texture
                .product_ref()
                .unwrap(),
            image
        );
        assert_eq!(material.descriptor().base_color.a, 0.5);
        assert_eq!(
            material.descriptor().alpha_mode,
            nara_asset::AlphaMode::Mask { cutoff: 0.25 }
        );
    }
}

#[test]
fn varying_vertex_alpha_accepts_only_the_mask_slot_override() {
    const SRGB_SLOT: &str = "image:srgb:gltf:0";
    const MASK_ORDINAL_SLOT: &str = "image:srgb-mask-128:gltf:0";
    const SRGB_TARGET: &str = "0193a100-1111-7000-8000-000000000022";
    const MASK_TARGET: &str = "0193a100-1111-7000-8000-000000000023";
    let path = AssetSourcePath::new("leaves.glb").unwrap();
    for has_mask_override in [false, true] {
        let mask_override = if has_mask_override {
            format!(r#""{MASK_ORDINAL_SLOT}":(source:"{MASK_TARGET}",product:(kind:"primary")),"#)
        } else {
            String::new()
        };
        let meta = AssetMeta::from_ron(format!(
            r#"AssetMeta(id:"0193a100-1111-7000-8000-000000000001",importer:"nara.baozi",settings:(texture_overrides:{{
                "{SRGB_SLOT}":(source:"{SRGB_TARGET}",product:(kind:"primary")),{mask_override}
            }}))"#,
        )).unwrap();
        let ctx = ImportContext::new(&meta, "pc").with_source_path(&path);
        let report = import_mask_primitives(&ctx, &[[0.5, 1.0, 1.0]]);
        let target = if has_mask_override {
            AssetProductRef::primary(MASK_TARGET.parse().unwrap())
        } else {
            ctx.named_subproduct(MASK_ORDINAL_SLOT).unwrap()
        };
        assert_eq!(
            report.texture_slots,
            BTreeMap::from([(MASK_ORDINAL_SLOT.to_owned(), target)])
        );
        let material = report
            .bundle
            .get(report.material_slots["material:name:Leaves"])
            .unwrap();
        assert_eq!(material.dependencies, [target]);
        assert_eq!(
            report.bundle.get(target).map(|product| product.kind),
            (!has_mask_override).then_some(NpakEntryKind::Image)
        );
        assert_eq!(
            report.warnings,
            [ModelImportWarning::UnusedTextureOverride {
                slot: SRGB_SLOT.into(),
            }]
        );
    }
}

#[test]
fn default_replacement_does_not_hide_unreadable_vertex_alpha_variant() {
    let meta=AssetMeta::from_ron(r#"AssetMeta(id:"0193a100-1111-7000-8000-000000000001",importer:"nara.baozi",settings:(texture_overrides:{"image:srgb-mask-128:gltf:0":(source:"0193a100-1111-7000-8000-000000000023",product:(kind:"primary"))}))"#).unwrap();
    let path = AssetSourcePath::new("leaves.glb").unwrap();
    let ctx = ImportContext::new(&meta, "pc").with_source_path(&path);
    for (alpha, valid) in [(1., true), (2. / 3., false)] {
        let mut bytes = mask_bytes(&[[alpha; 3]]);
        let at = bytes
            .windows(8)
            .position(|v| v == b"\x89PNG\r\n\x1a\n")
            .unwrap();
        bytes[at] = 0;
        let report = crate::preflight_gltf_bytes(&bytes, &ctx).unwrap();
        assert_eq!(report.check(&Default::default()).is_ok(), valid);
        assert_eq!(import_with_report(&bytes, &ctx).is_ok(), valid);
    }
}

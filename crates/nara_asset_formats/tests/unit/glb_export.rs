use super::*;
use crate::model::MeshAttributes;
use nara_core::{Vec2, Vec3};

#[test]
fn rejects_additive_blending() {
    let mesh = MeshAsset::from_streams(
        vec![Vec3::ZERO, Vec3::X, Vec3::Y],
        Indices::U16(vec![0, 1, 2]),
        MeshAttributes::default(),
        MeshTopology::TriangleList,
        Vec::new(),
    )
    .unwrap();
    let material = GlbExportMaterial {
        name: "glow",
        alpha_mode: AlphaMode::Blend(BlendMode::Additive),
        ..Default::default()
    };
    assert!(matches!(
        export_mesh_to_glb(&mesh, &material),
        Err(GlbExportError::AdditiveBlending(name)) if name == "glow"
    ));
}

#[test]
fn rejects_texcoord1_without_texcoord0() {
    let mesh = MeshAsset::from_streams(
        vec![
            Vec3::new(0.0, 0.0, 0.0),
            Vec3::new(1.0, 0.0, 0.0),
            Vec3::new(0.0, 1.0, 0.0),
        ],
        Indices::U16(vec![0, 1, 2]),
        MeshAttributes {
            tex_coords_1: Some(vec![Vec2::ZERO, Vec2::X, Vec2::Y]),
            ..Default::default()
        },
        MeshTopology::TriangleList,
        Vec::new(),
    )
    .unwrap();
    let err = export_mesh_to_glb(&mesh, &GlbExportMaterial::default()).unwrap_err();
    assert!(matches!(
        err,
        GlbExportError::NonConsecutiveTextureCoordinates(_)
    ));
}

#[test]
fn rejects_truncated_or_corrupt_preencoded_png() {
    let valid = encode_png(1, 1, &[255, 0, 0, 255]).unwrap();
    validate_png(&valid).unwrap();

    let truncated = &valid[..valid.len() - 4];
    assert!(matches!(
        validate_png(truncated),
        Err(GlbExportError::InvalidImage)
    ));

    let mut bad_crc = valid.clone();
    let last = bad_crc.len() - 1;
    bad_crc[last] ^= 0xFF;
    assert!(matches!(
        validate_png(&bad_crc),
        Err(GlbExportError::InvalidImage)
    ));
}

#[cfg(any(feature = "image-import", feature = "heightfield-import"))]
#[test]
fn multi_block_deflate_png_boundaries() {
    use crate::image::{ImageAsset, ImageColorSpace};

    // 16383*4 + 1 = 65533, and 128*(128*4+1) = 65664 (crosses 65535 stored DEFLATE block boundary).
    for (width, height) in [(16383u32, 1u32), (128u32, 128u32)] {
        let pixels: Vec<u8> = (0..(width * height * 4) as usize)
            .map(|i| (i.wrapping_mul(31) & 0xFF) as u8)
            .collect();
        let png = encode_png(width, height, &pixels).unwrap();
        validate_png(&png).unwrap();
        let decoded = ImageAsset::from_png(&png, ImageColorSpace::Srgb).unwrap();
        assert_eq!(decoded.extent().width, width);
        assert_eq!(decoded.extent().height, height);
        assert_eq!(decoded.mips().next().unwrap().bytes, pixels.as_slice());
    }
    // Exact 65535 raw scanline bytes: height=3, width=5461 -> 3 * (5461*4 + 1) = 65535!
    let exact_pixels = vec![0x7Au8; (5461 * 3 * 4) as usize];
    let exact_png = encode_png(5461, 3, &exact_pixels).unwrap();
    validate_png(&exact_png).unwrap();
    let decoded = ImageAsset::from_png(&exact_png, ImageColorSpace::Srgb).unwrap();
    assert_eq!(
        decoded.mips().next().unwrap().bytes,
        exact_pixels.as_slice()
    );
}

#[test]
fn u16_max_index_promotes_and_glb_chunks_stay_padded() {
    // u16::MAX (65535) index must promote to UNSIGNED_INT (5125) and GLB chunks stay 4-byte padded.
    let mut positions = vec![Vec3::ZERO; 65_536];
    positions[65_535] = Vec3::new(1.0, 2.0, 3.0);
    let mesh = MeshAsset::from_streams(
        positions,
        Indices::U16(vec![0, 1, u16::MAX]),
        MeshAttributes::default(),
        MeshTopology::TriangleList,
        Vec::new(),
    )
    .unwrap();
    let glb = export_mesh_to_glb(&mesh, &GlbExportMaterial::default()).unwrap();
    assert_eq!(glb.len() % 4, 0);
    let json_len = u32::from_le_bytes(glb[12..16].try_into().unwrap()) as usize;
    assert_eq!(json_len % 4, 0);
    let json = std::str::from_utf8(&glb[20..20 + json_len]).unwrap();
    assert!(json.contains("\"componentType\":5125"), "{json}");
}

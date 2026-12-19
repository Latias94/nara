use super::*;

const PRODUCT: &[u8] = include_bytes!("../../fixtures/tint.nm3s");

#[test]
fn material_shader_round_trips_real_wesl_product() {
    let shader = Material3dShaderAsset::from_cooked(PRODUCT).unwrap();
    assert_eq!(shader.encode_cooked().unwrap(), PRODUCT);
    let compiled = shader.compiled();
    assert!(compiled.hooks().lighting_custom);
    assert_eq!(compiled.parameter_layout().unwrap().byte_size(), 16);
    assert_eq!(compiled.resource_layout().bindings().len(), 3);
    assert!(compiled.gpu_source(false).contains("lighting_custom"));
}

#[test]
fn material_shader_rejects_invalid_wire_and_limits() {
    use Material3dShaderAssetError as Error;
    for len in 0..PRODUCT.len() {
        assert!(Material3dShaderAsset::from_cooked(&PRODUCT[..len]).is_err());
    }
    assert!(matches!(
        Material3dShaderAsset::from_cooked(&vec![0; MAX_BYTES + 1]),
        Err(Error::Limit)
    ));
    let mut bytes = PRODUCT.to_vec();
    bytes[8] = 0;
    assert!(matches!(
        Material3dShaderAsset::from_cooked(&bytes),
        Err(Error::HookAbi(0))
    ));
    bytes[8] = 1;
    bytes[4] = 1;
    assert!(matches!(
        Material3dShaderAsset::from_cooked(&bytes),
        Err(Error::Version(1))
    ));
    // Mutate each independent digest, recomputing the outer checksum. A valid
    // envelope alone must never authorize a stale base, interface or PSO key.
    let source_len = u32::from_le_bytes(PRODUCT[18..22].try_into().unwrap()) as usize;
    let source_start = PRODUCT.len() - DIGEST_BYTES - source_len;
    for offset in [
        13,
        14,
        18,
        22,
        26,
        source_start - 3 * DIGEST_BYTES,
        source_start - 2 * DIGEST_BYTES,
        source_start - DIGEST_BYTES,
        source_start,
    ] {
        let mut bytes = PRODUCT.to_vec();
        bytes[offset] ^= 0x80;
        let (body, digest) = bytes.split_last_chunk_mut::<32>().unwrap();
        digest.copy_from_slice(blake3::hash(body).as_bytes());
        assert!(Material3dShaderAsset::from_cooked(&bytes).is_err());
    }
}

#[test]
fn material_shader_rejects_invalid_group_three_layouts() {
    use Material3dBindingKind::*;
    let slot = |binding, kind| Material3dBinding { binding, kind };
    for bindings in [
        vec![slot(0, Uniform { min_size: 65540 })],
        vec![slot(
            1,
            Storage {
                min_size: 134217729,
            },
        )],
        vec![slot(2, Texture2d)],
        vec![slot(4, Sampler), slot(4, Sampler)],
        vec![slot(1000, Texture2d)],
        (4..7).map(|i| slot(i, Texture2d)).collect(),
        (4..12).map(|i| slot(i, Sampler)).collect(),
    ] {
        assert!(
            Material3dResourceLayout::from_cooked(bindings, Material3dOptions::default()).is_err()
        );
    }
}

use super::*;

const PRODUCT: &[u8] = include_bytes!("../../fixtures/tint.nm3s");

#[test]
fn material_shader_round_trips_real_wesl_product() {
    let shader = Shader3dAsset::from_cooked(PRODUCT).unwrap();
    assert_eq!(shader.encode_cooked().unwrap(), PRODUCT);
    let compiled = shader.compiled();
    assert!(compiled.hooks().lighting_custom);
    assert_eq!(compiled.parameter_layout().unwrap().byte_size(), 16);
    assert_eq!(compiled.resource_layout().bindings().len(), 3);
    assert!(compiled.gpu_source(false).contains("lighting_custom"));
}

#[test]
fn material_shader_rejects_invalid_wire_and_limits() {
    use Shader3dAssetError as Error;
    for len in 0..PRODUCT.len() {
        assert!(Shader3dAsset::from_cooked(&PRODUCT[..len]).is_err());
    }
    assert!(matches!(
        Shader3dAsset::from_cooked(&vec![0; MAX_BYTES + 1]),
        Err(Error::Limit)
    ));
    let mut bytes = PRODUCT.to_vec();
    bytes[8] = 0;
    assert!(matches!(
        Shader3dAsset::from_cooked(&bytes),
        Err(Error::HookAbi(0))
    ));
    bytes[8] = 1;
    assert!(matches!(
        Shader3dAsset::from_cooked(&bytes),
        Err(Error::HookAbi(1))
    ));
    bytes[8] = 2;
    bytes[4] = 2;
    assert!(matches!(
        Shader3dAsset::from_cooked(&bytes),
        Err(Error::Version(2))
    ));
    // Mutate each independent digest, recomputing the outer checksum. A valid
    // envelope alone must never authorize a stale base, interface or PSO key.
    let source_len = u32::from_le_bytes(PRODUCT[18..22].try_into().unwrap()) as usize;
    let source_start = PRODUCT.len() - blake3::OUT_LEN - source_len;
    for offset in [
        13,
        14,
        18,
        22,
        26,
        source_start - 3 * blake3::OUT_LEN,
        source_start - 2 * blake3::OUT_LEN,
        source_start - blake3::OUT_LEN,
        source_start,
    ] {
        let mut bytes = PRODUCT.to_vec();
        bytes[offset] ^= 0x80;
        let (body, digest) = bytes.split_last_chunk_mut::<{ blake3::OUT_LEN }>().unwrap();
        digest.copy_from_slice(blake3::hash(body).as_bytes());
        assert!(Shader3dAsset::from_cooked(&bytes).is_err());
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
            Material3dResourceLayout::validate_abi(bindings, Material3dOptions::default(), false)
                .is_err()
        );
    }
}

#[test]
fn rejects_resigned_storage_sizes_and_unlit_cloud_without_reflection() {
    // Encode the modified interface with valid base, interface, material and envelope hashes.
    let original = Shader3dAsset::from_cooked(PRODUCT).unwrap().0;
    for min_size in [0, 1, 2, 3, 5, (128 << 20) + 4, u64::MAX] {
        let mut shader = original.clone();
        let mut bindings = shader.resource_layout.bindings().to_vec();
        bindings.insert(
            1,
            Material3dBinding {
                binding: 1,
                kind: Material3dBindingKind::Storage { min_size },
            },
        );
        shader.resource_layout = Material3dResourceLayout::from_builtin(&bindings);
        let bytes = Shader3dAsset::from_compiled(shader)
            .encode_cooked()
            .unwrap();
        assert!(matches!(
            Shader3dAsset::from_cooked(&bytes),
            Err(Shader3dAssetError::Shader(
                ShaderCompileError::InvalidBinding { binding: 1, .. }
            ))
        ));
    }
    let mut shader = original;
    let old_base = shader.options.shader_base(shader.hooks);
    shader.options.tier = MaterialLayoutTier::UnlitCustom;
    let base = shader.options.shader_base(shader.hooks);
    shader.source.replace_range(..old_base.len(), &base);
    shader.authored_offset = shader.authored_offset - old_base.len() + base.len();
    shader.digest = material_digest(&shader.source, shader.options, shader.hooks);
    shader.view_resources.cloud_shadow = true;
    let bytes = Shader3dAsset::from_compiled(shader)
        .encode_cooked()
        .unwrap();
    assert!(matches!(
        Shader3dAsset::from_cooked(&bytes),
        Err(Shader3dAssetError::Shader(
            ShaderCompileError::UnlitCloudShadow
        ))
    ));
}

#[test]
fn malformed_builtin_offsets_are_safe_and_cannot_be_cooked() {
    let shader = Shader3dAsset::from_cooked(PRODUCT).unwrap();
    for authored_offset in [1, usize::MAX] {
        let builtin = crate::BuiltinMaterial3d {
            source: "é",
            authored_offset,
            digest: [0; 32],
            bindings: &[],
            options: Default::default(),
            hooks: Default::default(),
            view_resources: Default::default(),
        }
        .into_compiled(shader.compiled().parameter_layout().unwrap().clone());
        assert!(builtin.reads_mesh_uv0());
        assert!(builtin.gpu_source(false).is_empty());
        assert!(matches!(
            Shader3dAsset::from_compiled(builtin).encode_cooked(),
            Err(Shader3dAssetError::Metadata)
        ));
    }
}

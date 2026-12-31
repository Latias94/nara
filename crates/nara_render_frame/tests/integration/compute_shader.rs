use nara_render_frame::shader::*;

const SIMPLE: &str = "@compute @workgroup_size(1) fn run() {}";

// Construct an independent v1 fixture so shipping-only test builds exercise the decoder.
fn product(names: &[&str]) -> Vec<u8> {
    let mut bytes = b"NCSP\x01\x00".to_vec();
    bytes.extend_from_slice(&(names.len() as u32).to_le_bytes());
    bytes.extend_from_slice(&0u32.to_le_bytes());
    bytes.extend_from_slice(&(SIMPLE.len() as u32).to_le_bytes());
    bytes.extend_from_slice(SIMPLE.as_bytes());
    for name in names {
        bytes.extend_from_slice(&(name.len() as u32).to_le_bytes());
        bytes.extend_from_slice(name.as_bytes());
        for value in [1u32, 1, 1, 0, 0] {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
    }
    sign(bytes)
}

fn sign(mut body: Vec<u8>) -> Vec<u8> {
    let digest = blake3::hash(&body);
    body.extend_from_slice(digest.as_bytes());
    body
}

#[test]
fn rejects_pre_reset_ncsp_v1_even_with_a_valid_digest() {
    // 34a2587e9 wrote the WGSL length immediately after the entry count.
    // These products must be recooked despite sharing the v1 header.
    let mut body = b"NCSP\x01\x00".to_vec();
    body.extend_from_slice(&1u32.to_le_bytes());
    body.extend_from_slice(&(SIMPLE.len() as u32).to_le_bytes());
    body.extend_from_slice(SIMPLE.as_bytes());
    body.extend_from_slice(&3u32.to_le_bytes());
    body.extend_from_slice(b"run");
    for value in [1u32, 1, 1, 0, 0] {
        body.extend_from_slice(&value.to_le_bytes());
    }
    assert!(matches!(
        ComputeShaderAsset::from_cooked(&sign(body)),
        Err(ComputeShaderError::Cooked("payload exceeds format limits"))
    ));
}

#[test]
fn rejects_unsupported_versions_even_with_a_valid_digest() {
    let mut body = product(&["run"]);
    body.truncate(body.len() - blake3::OUT_LEN);
    for version in [0u16, 2, 3, 257, u16::MAX] {
        body[4..6].copy_from_slice(&version.to_le_bytes());
        assert!(
            matches!(
                ComputeShaderAsset::from_cooked(&sign(body.clone())),
                Err(ComputeShaderError::Cooked("unsupported version"))
            ),
            "version {version}"
        );
    }
}

#[test]
fn portable_product_requires_complete_canonical_reflection() {
    let bytes = product(&["run"]);
    let asset = ComputeShaderAsset::from_cooked(&bytes).unwrap();
    assert_eq!(asset.wgsl(), SIMPLE);
    assert_eq!(asset.entry("run"), Some(asset.primary_entry()));
    assert!(asset.entry("other").is_none());
    #[cfg(feature = "shader-reflect")]
    assert_eq!(ComputeShaderAsset::cook_wgsl(SIMPLE).unwrap(), bytes);
    for end in 0..bytes.len() {
        assert!(ComputeShaderAsset::from_cooked(&bytes[..end]).is_err());
    }
    for bad in [
        product(&[]),
        product(&["run", "run"]),
        product(&["z", "a"]),
        product(&[""]),
    ] {
        assert!(ComputeShaderAsset::from_cooked(&bad).is_err());
    }
    let mut corrupt = bytes.clone();
    corrupt[18] ^= 1;
    assert!(ComputeShaderAsset::from_cooked(&corrupt).is_err());
    let body = &bytes[..bytes.len() - blake3::OUT_LEN];
    // Recompute the digest so malformed fields must fail their own validation.
    for (index, value) in [
        (0, 0),
        (9, 255),
        (17, 255),
        (18, 255),
        (body.len() - 20, 0),
        (body.len() - 4, 255),
    ] {
        let mut bad = body.to_vec();
        bad[index] = value;
        assert!(
            ComputeShaderAsset::from_cooked(&sign(bad)).is_err(),
            "byte {index}"
        );
    }
    let mut trailing = body.to_vec();
    trailing.push(0);
    assert!(ComputeShaderAsset::from_cooked(&sign(trailing)).is_err());
}

#[cfg(feature = "shader-reflect")]
const WGSL: &str = r"
@group(1) @binding(0) var<storage,read_write> dst: array<u32>;
@group(0) @binding(3) var<storage,read> src: array<u32>;
@group(0) @binding(1) var<uniform> params: vec4u;
var<workgroup> scratch: array<u32, 5>;
@compute @workgroup_size(8, 2) fn step() {
    scratch[0] = src[params.x];
    dst[0] = scratch[0];
}
@compute @workgroup_size(1) fn clear_all() { dst[0] = 0u; }
";

#[cfg(feature = "shader-reflect")]
#[test]
fn wgsl_round_trip_keeps_the_exact_source_and_per_entry_abi() {
    use ComputeShaderBindingKind::*;
    let bytes = ComputeShaderAsset::cook_wgsl(WGSL).unwrap();
    assert!(bytes.starts_with(b"NCSP\x01\x00"));
    let mut invalid = bytes[..bytes.len() - blake3::OUT_LEN].to_vec();
    invalid[10..14].copy_from_slice(&1u32.to_le_bytes());
    assert!(matches!(
        ComputeShaderAsset::from_cooked(&sign(invalid)),
        Err(ComputeShaderError::Cooked(
            "inconsistent module binding range"
        ))
    ));
    let asset = ComputeShaderAsset::from_cooked(&bytes).unwrap();
    assert_eq!(asset.wgsl(), WGSL);
    assert_eq!(asset.entries().len(), 2);
    assert_eq!(
        asset.entries(),
        ComputeShaderAsset::from_wgsl(WGSL).unwrap().entries()
    );
    let clear = asset.primary_entry();
    assert_eq!(clear.entry_point, "clear_all");
    assert_eq!(clear.workgroup_storage_bytes, 0);
    let step = asset.entry("step").unwrap();
    assert_eq!(step.workgroup_size, [8, 2, 1]);
    assert_eq!(step.workgroup_storage_bytes, 32);
    let dst = ComputeShaderBinding {
        group: 1,
        binding: 0,
        kind: StorageBuffer {
            read_only: false,
            min_size: 4,
        },
    };
    assert_eq!(clear.bindings, [dst]);
    assert_eq!(
        step.bindings,
        [
            ComputeShaderBinding {
                group: 0,
                binding: 1,
                kind: UniformBuffer { min_size: 16 }
            },
            ComputeShaderBinding {
                group: 0,
                binding: 3,
                kind: StorageBuffer {
                    read_only: true,
                    min_size: 4
                }
            },
            dst,
        ]
    );
    assert!(ComputeShaderAsset::cook_wgsl("@fragment fn other() {}").is_err());
    assert!(ComputeShaderAsset::cook_wgsl("@compute fn bad(").is_err());
}

#[cfg(feature = "shader-wesl")]
#[test]
fn wesl_features_and_sibling_module_match_the_lowered_wgsl() {
    let text = r"import super::tuning::value;
        @group(0) @binding(1) var<storage,read_write> dst: array<u32>;
        @if(FAST) @compute @workgroup_size(8) fn fast() { dst[0] = value(); }
        @else @compute @workgroup_size(1) fn slow() { dst[0] = value(); }";
    let source = WeslSource::new("fx/update.compute.wesl", text).with_features(&[("FAST", true)]);
    let read = |path: &str, _: usize| {
        assert_eq!(path, "fx/tuning.wesl");
        Ok("fn value() -> u32 { return 42u; }".into())
    };
    let expected = compile_wesl(source, read).unwrap();
    let bytes = compile_compute_wesl(source, read).unwrap();
    assert_eq!(ComputeShaderAsset::cook_wgsl(&expected).unwrap(), bytes);
    let asset = ComputeShaderAsset::from_cooked(&bytes).unwrap();
    assert_eq!(asset.wgsl(), expected);
    assert_eq!(asset.entries().len(), 1);
    assert_eq!(asset.primary_entry().entry_point, "fast");
    assert_eq!(asset.primary_entry().workgroup_size, [8, 1, 1]);
    assert_eq!(asset.primary_entry().bindings[0].binding, 1);
    let simple = WeslSource::new("simple.compute.wesl", SIMPLE);
    let direct = ComputeShaderAsset::from_wesl(simple).unwrap();
    let cooked = ComputeShaderAsset::cook_wesl(simple).unwrap();
    assert_eq!(
        ComputeShaderAsset::from_cooked(&cooked)
            .unwrap()
            .content_hash(),
        direct.content_hash()
    );
}

#[cfg(all(feature = "authoring", feature = "shader-wesl", any(unix, windows)))]
#[test]
fn compute_wgsl_importer_produces_ncsp() {
    use nara_asset_core::{AssetSourcePath, COMPUTE_SHADER_IMPORTER, NpakEntryKind};
    use nara_asset_formats::authoring::{AssetMeta, ImportContext, ImporterRegistry};
    let mut registry = ImporterRegistry::new();
    register_compute_wesl_importer(&mut registry).unwrap();
    let importer = registry.get(COMPUTE_SHADER_IMPORTER).unwrap();
    assert!(
        importer
            .version()
            .starts_with("nara.compute.ncsp.v1.cook2.")
    );
    let path = AssetSourcePath::new("step.compute.wgsl").unwrap();
    assert_eq!(
        registry.importer_for_path(&path),
        Some(COMPUTE_SHADER_IMPORTER)
    );
    let meta = AssetMeta::generated(
        "0193a100-1111-7000-8000-000000000077".parse().unwrap(),
        COMPUTE_SHADER_IMPORTER,
    )
    .unwrap();
    let ctx = ImportContext::new(&meta, "test").with_source_path(&path);
    let bundle = registry.import(WGSL.as_bytes(), &ctx).unwrap();
    assert_eq!(bundle.primary().kind, NpakEntryKind::ComputeShader);
    assert_eq!(
        bundle.primary().bytes,
        ComputeShaderAsset::cook_wgsl(WGSL).unwrap()
    );
}

#[cfg(feature = "runtime")]
mod runtime {
    use super::*;
    use nara_asset::{
        AssetId, AssetProductRef, NpakEntryKind, RuntimeAssetSource,
        cooked::{NpakArchive, NpakCompression, NpakInput, encode_npak},
        prepare_asset,
    };

    fn id() -> AssetId {
        "0193a100-1111-7000-8000-000000000077".parse().unwrap()
    }

    fn archive(kind: NpakEntryKind, bytes: &[u8]) -> RuntimeAssetSource {
        let payload = encode_npak(&[NpakInput::for_product(
            AssetProductRef::primary(id()),
            kind,
            bytes,
            NpakCompression::None,
        )])
        .unwrap();
        RuntimeAssetSource::from_npak_archive(std::sync::Arc::new(
            NpakArchive::from_bytes(payload).unwrap(),
        ))
    }

    #[test]
    fn loader_requires_the_compute_kind_and_cooked_payload() {
        let bytes = product(&["run"]);
        let load =
            |kind, data: &[u8]| prepare_asset(&archive(kind, data), id(), &ComputeShaderLoader);
        assert_eq!(
            load(NpakEntryKind::ComputeShader, &bytes)
                .unwrap()
                .value()
                .wgsl(),
            SIMPLE
        );
        assert!(load(NpakEntryKind::PostProcessShader, &bytes).is_err());
        assert!(load(NpakEntryKind::ComputeShader, SIMPLE.as_bytes()).is_err());
    }

    #[cfg(feature = "shader-reflect")]
    #[test]
    fn registered_loader_replaces_only_successfully_decoded_products() {
        use nara_app::App;
        use nara_asset::{
            AssetPlugin, Assets, load_asset_sync, reload_asset_product_sync,
            set_runtime_asset_source,
        };
        use nara_render_frame::RenderPlugin;
        let mut app = App::new();
        app.add_plugins((AssetPlugin, RenderPlugin::default()))
            .unwrap();
        let world = app.world_mut().unwrap();
        let source = |data: &[u8]| archive(NpakEntryKind::ComputeShader, data);
        set_runtime_asset_source(world, source(&product(&["run"]))).unwrap();
        let handle = load_asset_sync::<ComputeShaderAsset>(world, id()).unwrap();
        let hash = |world: &nara_ecs::World| {
            world
                .resource::<Assets<ComputeShaderAsset>>()
                .get(handle)
                .unwrap()
                .content_hash()
        };
        let initial = hash(world);
        let reload = |world: &mut nara_ecs::World, data: &[u8]| {
            set_runtime_asset_source(world, source(data)).unwrap();
            reload_asset_product_sync::<ComputeShaderAsset>(world, AssetProductRef::primary(id()))
        };
        let valid = ComputeShaderAsset::cook_wgsl(WGSL).unwrap();
        assert_eq!(reload(world, &valid).unwrap(), handle);
        let good = hash(world);
        assert_ne!(initial, good);
        assert!(reload(world, b"@compute broken").is_err());
        assert_eq!(hash(world), good);
        assert!(
            ShaderAssetFailure::for_handle(world, handle)
                .unwrap()
                .usable_version
                .is_some()
        );
    }
}

#[cfg(feature = "shader-reflect")]
#[test]
fn texture_access_and_sampler_tags_round_trip() {
    use ComputeShaderBindingKind as K;
    use ComputeShaderBindingKind::*;
    use ComputeShaderStorageAccess::*;
    let source = r"
        @group(0) @binding(0) var tex: texture_2d<f32>;
        @group(0) @binding(1) var smp: sampler;
        @group(0) @binding(2) var a: texture_storage_2d<r32float, read>;
        @group(0) @binding(3) var b: texture_storage_2d<r32float, write>;
        @group(0) @binding(4) var c: texture_storage_2d<r32float, read_write>;
        @compute @workgroup_size(1) fn run() {
            let pos = vec2i(0);
            textureStore(b, pos, textureSampleLevel(tex, smp, vec2f(0.5), 0.0));
            textureStore(c, pos, textureLoad(a, pos) + textureLoad(c, pos));
        }
    ";
    let bytes = ComputeShaderAsset::cook_wgsl(source).unwrap();
    let asset = ComputeShaderAsset::from_cooked(&bytes).unwrap();
    assert!(bytes.starts_with(b"NCSP\x01\x00"));
    let kinds: Vec<_> = asset
        .primary_entry()
        .bindings
        .iter()
        .map(|b| b.kind)
        .collect();
    assert_eq!(
        kinds,
        [
            SampledTexture {
                view: K::D2,
                sample: K::FILTERABLE_FLOAT,
                multisampled: false
            },
            Sampler { comparison: false },
            StorageTexture {
                view: K::D2,
                format: K::R32FLOAT,
                access: ReadOnly
            },
            StorageTexture {
                view: K::D2,
                format: K::R32FLOAT,
                access: WriteOnly
            },
            StorageTexture {
                view: K::D2,
                format: K::R32FLOAT,
                access: ReadWrite
            }
        ]
    );
    assert_eq!(
        asset.entries(),
        ComputeShaderAsset::from_wgsl(source).unwrap().entries()
    );
    // The last binding ends in its slot, kind, view and storage format.
    let body = &bytes[..bytes.len() - blake3::OUT_LEN];
    for (offset, byte) in [(1, 255), (7, 3), (7, 0), (3, 255), (2, 255)] {
        let mut damaged = body.to_vec();
        damaged[body.len() - offset] = byte;
        assert!(ComputeShaderAsset::from_cooked(&sign(damaged)).is_err());
    }
}

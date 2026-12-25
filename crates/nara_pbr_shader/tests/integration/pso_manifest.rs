use nara_asset_core::{AssetProductRef, BlendMode};
use nara_asset_formats::model::MeshTopology;
use nara_pbr_shader::{
    MaterialLayoutTier,
    pso_manifest::{
        MAX_PSO_MANIFEST_COOKED_BYTES, PsoAlphaMode, PsoManifest, PsoManifestEntry,
        PsoManifestError, PsoPassMask,
    },
};

const HEADER_BYTES: usize = 12;
const ROW_BYTES: usize = 69;
const DIGEST_BYTES: usize = 32;

fn stock() -> PsoManifestEntry {
    PsoManifestEntry {
        tier: MaterialLayoutTier::FullPbr,
        alpha: PsoAlphaMode::Opaque,
        topology: MeshTopology::TriangleList,
        double_sided: false,
        uses_scene_color: false,
        custom_shader: None,
        shader_digest: None,
        passes: PsoPassMask::MESH,
    }
}

fn custom() -> PsoManifestEntry {
    let source = "0193a100-1111-7000-8000-000000000001".parse().unwrap();
    PsoManifestEntry {
        tier: MaterialLayoutTier::UnlitCustom,
        alpha: PsoAlphaMode::Blend(BlendMode::Premultiplied),
        topology: MeshTopology::LineList,
        double_sided: true,
        uses_scene_color: true,
        custom_shader: AssetProductRef::named(source, "shader"),
        shader_digest: Some([0; 32]),
        passes: PsoPassMask::MESH | PsoPassMask::OUTLINE | PsoPassMask::WIREFRAME,
    }
}

#[test]
fn construction_sorts_entries_and_unions_passes_for_duplicate_variants() {
    let stock = stock();
    let coverage = PsoManifestEntry {
        passes: PsoPassMask::DEPTH | PsoPassMask::SHADOW,
        ..stock
    };
    let custom = custom();
    let manifest = PsoManifest::new([custom, coverage, stock, coverage]).unwrap();
    let [first, second] = manifest.entries() else {
        panic!("expected one stock and one custom variant");
    };
    assert!(first < second);
    assert_eq!(*second, custom);
    assert_eq!(first.passes, stock.passes | coverage.passes);
    assert!(first.passes.contains(coverage.passes));
    assert!(!second.passes.contains(PsoPassMask::DEPTH));
    let reversed = PsoManifest::new([stock, coverage, custom]).unwrap();
    assert_eq!(reversed.encode_cooked(), manifest.encode_cooked());
}

#[test]
fn cooked_round_trips_optional_references_and_digests() {
    let mtoon = PsoManifestEntry {
        tier: MaterialLayoutTier::MToon,
        alpha: PsoAlphaMode::Opaque,
        topology: MeshTopology::TriangleList,
        double_sided: false,
        uses_scene_color: false,
        custom_shader: None,
        shader_digest: None,
        passes: PsoPassMask::MESH | PsoPassMask::MTOON_OUTLINE,
    };
    let manifest = PsoManifest::new([mtoon, custom(), stock()]).unwrap();
    let bytes = manifest.encode_cooked();
    assert_eq!(&bytes[..HEADER_BYTES], b"NPSO\x01\0\0\0\x03\0\0\0");
    assert_eq!(PsoManifest::from_cooked(&bytes).unwrap(), manifest);
    let empty = PsoManifest::default();
    assert_eq!(
        PsoManifest::from_cooked(&empty.encode_cooked()).unwrap(),
        empty
    );
}

fn resign(bytes: &mut [u8]) {
    let (body, digest) = bytes.split_at_mut(bytes.len() - DIGEST_BYTES);
    digest.copy_from_slice(blake3::hash(body).as_bytes());
}

#[test]
fn cooked_rejects_corrupt_and_noncanonical_records() {
    use PsoManifestError as Error;

    let bytes = PsoManifest::new([stock(), custom()])
        .unwrap()
        .encode_cooked();
    for len in [0, HEADER_BYTES, bytes.len() - 1] {
        assert!(PsoManifest::from_cooked(&bytes[..len]).is_err());
    }
    assert!(matches!(
        PsoManifest::from_cooked(&vec![0; MAX_PSO_MANIFEST_COOKED_BYTES + 1]),
        Err(Error::Limit)
    ));
    let mut corrupt = bytes.clone();
    corrupt[HEADER_BYTES + 3] ^= 1;
    assert!(matches!(
        PsoManifest::from_cooked(&corrupt),
        Err(Error::Digest)
    ));
    for (offset, replacement) in [
        (4, 2),
        (8, 3),
        (HEADER_BYTES, 4),
        (HEADER_BYTES + 1, 5),
        (HEADER_BYTES + 2, 3),
        (HEADER_BYTES + 3, 4),
        (HEADER_BYTES + 3, 128),
        (HEADER_BYTES + 4, 0),
        (HEADER_BYTES + 4, 64),
        (HEADER_BYTES + 5, 1),
        (HEADER_BYTES + 5 + 32, 1),
    ] {
        let mut corrupt = bytes.clone();
        corrupt[offset] = replacement;
        resign(&mut corrupt);
        assert!(
            PsoManifest::from_cooked(&corrupt).is_err(),
            "offset {offset}"
        );
    }

    let mut reordered = bytes;
    reordered[HEADER_BYTES..HEADER_BYTES + 2 * ROW_BYTES].rotate_left(ROW_BYTES);
    resign(&mut reordered);
    assert!(matches!(
        PsoManifest::from_cooked(&reordered),
        Err(Error::Order)
    ));
    reordered.copy_within(
        HEADER_BYTES..HEADER_BYTES + ROW_BYTES,
        HEADER_BYTES + ROW_BYTES,
    );
    resign(&mut reordered);
    assert!(matches!(
        PsoManifest::from_cooked(&reordered),
        Err(Error::Order)
    ));
}

use super::*;

use nara_asset::cooked::encode_npak;

fn write_pack(root: &Path, bytes: &[u8], product_count: u32) -> AssetSegmentDescriptor {
    let descriptor = AssetSegmentDescriptor {
        byte_len: bytes.len() as u64,
        digest: blake3::hash(bytes),
        product_count,
        dependencies: vec![],
    };
    fs::create_dir_all(root.join("packs")).unwrap();
    fs::write(root.join(descriptor.relative_url()), bytes).unwrap();
    descriptor
}

fn publish(root: &Path, manifest: AssetBuildManifest) -> SegmentedDeliveryReport {
    let path = root.join(ASSET_BUILD_MANIFEST);
    fs::write(&path, manifest.encode()).unwrap();
    SegmentedDeliveryReport {
        policy: Default::default(),
        manifest: path,
        packs: root.join("packs"),
        bytes: 0,
    }
}

#[test]
fn published_fonts_must_decode_and_parse_even_with_valid_addresses() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let font = key(5);
    let check = |bytes: &[u8], kind| {
        let manifest = AssetBuildManifest::new(
            write_pack(root, bytes, 1),
            vec![],
            BTreeMap::from([(
                font,
                AssetSegmentProduct {
                    kind,
                    segment: SegmentId::BOOT,
                },
            )]),
        )
        .unwrap();
        publish(root, manifest).qualify_web(MemoryCeilingProfile::WasmStandard)
    };
    let encode = |bytes: &[u8], compression| {
        encode_npak(&[NpakInput::for_product(
            font,
            NpakEntryKind::Font,
            bytes,
            compression,
        )])
        .unwrap()
    };
    for bytes in [b"wOF2".as_slice(), &[0, 1, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0]] {
        let pack = encode(bytes, NpakCompression::None);
        assert!(
            matches!(check(&pack,NpakEntryKind::Font),Err(DeliveryError::WebIntegrity(WebIntegrityError::Font(k))) if k==font)
        );
        assert!(
            matches!(check(&pack,NpakEntryKind::Raw),Err(DeliveryError::WebIntegrity(WebIntegrityError::Directory(k))) if k==font)
        );
    }
    let mut bytes = encode(
        &fs::read("../nara_ui/assets/FiraSans-Regular.ttf").unwrap(),
        NpakCompression::Zstd,
    );
    check(&bytes, NpakEntryKind::Font).unwrap();
    let archive = NpakArchive::from_bytes(bytes.clone()).unwrap();
    let entry = archive.entry_product(font).unwrap();
    assert_eq!(entry.compression, NpakCompression::Zstd);
    bytes[entry.offset as usize + 18..(entry.offset + entry.stored_len) as usize].fill(0xff);
    assert!(
        NpakArchive::from_bytes(bytes.clone())
            .unwrap()
            .read_product(font)
            .is_err()
    );
    assert!(
        matches!(check(&bytes,NpakEntryKind::Font),Err(DeliveryError::WebIntegrity(WebIntegrityError::Font(k))) if k==font)
    );
    bytes[entry.offset as usize] ^= 1;
    assert!(
        matches!(check(&bytes,NpakEntryKind::Font),Err(DeliveryError::WebIntegrity(WebIntegrityError::Font(k))) if k==font)
    );
}

#[test]
fn second_scene_links_independent_shards_and_weak_ui_reference_allows_boot() {
    let (mut pack, font, deferred) = font_pack();
    let scenes = [key(1).source_id(), key(3).source_id()];
    let mut weak = payload(NpakEntryKind::DataTable, vec![], b"weak");
    weak.deferred_dependencies.push(font);
    pack.products.insert(key(4), weak);
    pack.products.insert(
        key(3),
        payload(NpakEntryKind::Scene, deferred.to_vec(), b"later"),
    );
    let tmp = tempfile::tempdir().unwrap();
    let published = export_web(&pack, &scenes, &[font.source_id()], tmp.path(), &mut || {
        false
    })
    .unwrap();
    let manifest = &published.manifest;
    let report = published.report(tmp.path());
    let tier = MemoryCeilingProfile::WasmStandard;
    report.qualify_web(tier).unwrap();
    let ids = deferred.map(|k| manifest.index()[&k].segment);
    assert_ne!(ids[0], ids[1]);
    assert_eq!(manifest.index()[&font].segment, SegmentId::BOOT);
    let scene = manifest.index()[&key(3)].segment;
    assert_eq!(
        manifest
            .descriptor(scene)
            .unwrap()
            .dependencies
            .iter()
            .copied()
            .collect::<BTreeSet<_>>(),
        BTreeSet::from(ids)
    );
    for id in ids {
        assert!(manifest.descriptor(id).unwrap().dependencies.is_empty());
    }
    // Valid manifest and immutable packs, but a transitive dependency loads the sibling.
    let via = manifest.index()[&key(4)].segment;
    let mut segments = manifest.segments().to_vec();
    segments[ids[0].0 as usize - 1].dependencies = vec![via];
    segments[via.0 as usize - 1].dependencies = vec![ids[1]];
    let altered =
        AssetBuildManifest::new(manifest.boot().clone(), segments, manifest.index().clone())
            .unwrap();
    publish(tmp.path(), altered);
    assert!(matches!(
        report.qualify_web(tier),
        Err(DeliveryError::WebIntegrity(
            WebIntegrityError::ShardMerged { .. }
        ))
    ));
    // A build made without isolation coalesces the two strong scene edges.
    let policy = std::mem::take(&mut pack.policy);
    let merged = tempfile::tempdir().unwrap();
    let result = export_web(
        &pack,
        &scenes,
        &[font.source_id()],
        merged.path(),
        &mut || false,
    )
    .unwrap();
    let mut merged_report = result.report(merged.path());
    merged_report.policy = policy;
    assert!(matches!(
        merged_report.qualify_web(tier),
        Err(DeliveryError::WebIntegrity(
            WebIntegrityError::ShardMerged { .. }
        ))
    ));
}

#[test]
fn both_profiles_charge_the_union_of_simultaneous_leases_once() {
    let (project, font, shards) = font_pack();
    let block = vec![0u8; 4 << 20];
    for (tier, blocks) in [
        (MemoryCeilingProfile::WasmStandard, 11),
        (MemoryCeilingProfile::WasmConstrained, 6),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let mut index = BTreeMap::new();
        let mut descriptors = Vec::new();
        for (pos, root) in [font, shards[0], shards[1]].into_iter().enumerate() {
            let segment = SegmentId(pos as u32);
            let mut inputs = vec![NpakInput::for_product(
                root,
                NpakEntryKind::Font,
                &project.products[&root].bytes,
                NpakCompression::None,
            )];
            index.insert(
                root,
                AssetSegmentProduct {
                    segment,
                    kind: NpakEntryKind::Font,
                },
            );
            for n in 0..blocks {
                let product = key(100 + pos as u128 * 20 + n);
                inputs.push(NpakInput::for_product(
                    product,
                    NpakEntryKind::Raw,
                    &block,
                    NpakCompression::Lz4,
                ));
                index.insert(
                    product,
                    AssetSegmentProduct {
                        segment,
                        kind: NpakEntryKind::Raw,
                    },
                );
            }
            descriptors.push(write_pack(
                tmp.path(),
                &encode_npak(&inputs).unwrap(),
                inputs.len() as u32,
            ));
        }
        let manifest = AssetBuildManifest::new(descriptors.remove(0), descriptors, index).unwrap();
        let mut report = publish(tmp.path(), manifest);
        report.policy = project.policy.clone();
        report.policy.co_resident = vec![vec![font, shards[0], shards[0]], vec![font, shards[1]]];
        report.qualify_web(tier).unwrap();
        report
            .policy
            .co_resident
            .push(vec![font, shards[0], shards[1]]);
        let err = report.qualify_web(tier).unwrap_err();
        let budget = err.web_segment_budget().unwrap();
        assert_eq!(budget.budget, WebSegmentLimit::Closure);
        assert!(budget.bytes > budget.limit);
    }
}

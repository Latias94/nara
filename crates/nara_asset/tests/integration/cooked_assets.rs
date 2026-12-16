use std::{io, io::Cursor, sync::Arc};

use nara_asset::{
    AssetProductRef, AssetSourcePath, CUSTOM_TAG_BIT, ImportedProductId,
    cooked::{
        MAX_NPAK_ENTRY_BYTES, NpakArchive, NpakCompression, NpakEntryKind, NpakError, NpakInput,
        encode_npak, encode_npak_with_paths, write_npak, write_npak_with_paths,
    },
    image::{CookedImageError, ImageAsset, ImageColorSpace, ImageExtent, ImageFormat},
    source::{asset_id_path, asset_product_path, read_asset},
};
use nara_core::{
    AssetId,
    vfs::{AssetSource, MemoryAssetSource, VfsPath},
};

fn id(value: u128) -> AssetId {
    AssetId::try_from_uuid(uuid::Uuid::from_u128(value)).unwrap()
}

#[cfg(feature = "runtime")]
#[test]
fn runtime_source_reads_raw_lz4_and_zstd_from_shared_bytes() {
    use nara_asset::{RuntimeAssetMode, RuntimeAssetSource};

    let data = b"Nara cooked assets".repeat(256);
    let compressions = [
        NpakCompression::None,
        NpakCompression::Lz4,
        NpakCompression::Zstd,
    ];
    let entries = std::array::from_fn::<_, 3, _>(|index| {
        NpakInput::new(
            id(index as u128 + 1),
            NpakEntryKind::Raw,
            &data,
            compressions[index],
        )
    });
    let bytes: Arc<[u8]> = encode_npak(&entries).unwrap().into();
    let archive = NpakArchive::from_bytes(bytes.clone()).unwrap();
    let source = RuntimeAssetSource::from_npak_bytes(bytes).unwrap();
    assert_eq!(source.backend().mode(), RuntimeAssetMode::Cooked);
    for (index, compression) in compressions.into_iter().enumerate() {
        let id = id(index as u128 + 1);
        assert_eq!(archive.entry(id).unwrap().compression, compression);
        assert_eq!(
            source
                .backend()
                .read_asset(id, Some(NpakEntryKind::Raw))
                .unwrap(),
            data
        );
    }
}

fn product(source: u128, product: u128) -> AssetProductRef {
    let product = ImportedProductId::subproduct(uuid::Uuid::from_u128(product)).unwrap();
    AssetProductRef::new(id(source), product)
}

#[test]
fn archive_matches_the_fixed_wire_and_sorts_payloads_by_product_key_bytes() {
    let primary = AssetProductRef::primary(id(9));
    let skeleton = product(9, 1);
    let mesh = product(9, 256);
    let material = product(256, 1);
    let model_input = NpakInput::new(id(9), NpakEntryKind::Model, b"abc", NpakCompression::None);
    let skeleton_input = NpakInput::for_product(
        skeleton,
        NpakEntryKind::Skeleton,
        b"q",
        NpakCompression::Zstd,
    );
    let mesh_input = NpakInput::for_product(mesh, NpakEntryKind::Mesh, b"xy", NpakCompression::Lz4);
    let material_input = NpakInput::for_product(
        material,
        NpakEntryKind::Material3d,
        b"z",
        NpakCompression::None,
    );
    let bytes = encode_npak(&[material_input, mesh_input, model_input, skeleton_input]).unwrap();
    assert_eq!(
        bytes,
        encode_npak(&[model_input, skeleton_input, mesh_input, material_input]).unwrap()
    );
    assert_eq!(
        &bytes[..33],
        b"NPAK\x01\x00\x04\x00\x00\x00\x21\x00\x00\x00\x00\x00\x00\x00\
          \x14\x01\x00\x00\x00\x00\x00\x00abcqxyz"
    );
    let expected = [
        (9u128, 0u128, 14u64, 26u64, 3u64),
        (9, 1, 12, 29, 1),
        (9, 256, 11, 30, 2),
        (256, 1, 13, 32, 1),
    ];
    let path_count_offset = 33 + expected.len() * 68;
    assert_eq!(&bytes[path_count_offset..], &0u32.to_le_bytes());
    for (row, (source, product, kind, offset, len)) in bytes[33..path_count_offset]
        .as_chunks::<68>()
        .0
        .iter()
        .zip(expected)
    {
        assert_eq!(&row[..16], &source.to_be_bytes());
        assert_eq!(&row[16..32], &product.to_be_bytes());
        assert_eq!(&row[32..40], &kind.to_le_bytes());
        assert_eq!(&row[40..48], &offset.to_le_bytes());
        assert_eq!(&row[48..56], &len.to_le_bytes());
        assert_eq!(&row[56..64], &len.to_le_bytes());
        assert_eq!(&row[64..68], &0u32.to_le_bytes());
    }

    let archive = NpakArchive::from_bytes(bytes).unwrap();
    assert_eq!(
        archive.resolve_path(&AssetSourcePath::new("model.obj").unwrap()),
        None
    );
    assert_eq!(
        archive
            .entries()
            .iter()
            .map(|entry| entry.reference())
            .collect::<Vec<_>>(),
        [primary, skeleton, mesh, material]
    );
    assert_eq!(archive.entry(id(9)).unwrap().reference(), primary);
    assert_eq!(archive.entry_product(mesh).unwrap().id, id(9));
    assert_eq!(
        archive.read_kind(id(9), NpakEntryKind::Model).unwrap(),
        b"abc"
    );
    assert_eq!(archive.read_product(skeleton).unwrap(), b"q");
    assert_eq!(
        archive
            .read_product_kind(mesh, NpakEntryKind::Mesh)
            .unwrap(),
        b"xy"
    );
    assert_eq!(
        archive
            .read_product_kind(material, NpakEntryKind::Material3d)
            .unwrap(),
        b"z"
    );
    assert!(matches!(
        archive.read_product_kind(mesh, NpakEntryKind::Model),
        Err(NpakError::WrongKind { reference, .. }) if reference == mesh
    ));
    assert!(matches!(
        archive.read(id(256)),
        Err(NpakError::NotFound(reference)) if reference == AssetProductRef::primary(id(256))
    ));
    assert!(!archive.exists(&asset_id_path(id(256))));
    assert_eq!(
        archive.read_bytes(&asset_product_path(material)).unwrap(),
        b"z"
    );
    assert!(matches!(
        encode_npak(&[model_input, mesh_input, mesh_input]),
        Err(NpakError::DuplicateProduct(reference)) if reference == mesh
    ));
}

#[test]
fn archive_path_index_is_compact_deterministic_and_keeps_virtual_uuid_paths() {
    let model = AssetSourcePath::new("model/café.obj").unwrap();
    let texture = AssetSourcePath::new("texture.png").unwrap();
    let mut entries = [
        NpakInput::new(id(9), NpakEntryKind::Raw, b"9", NpakCompression::None),
        NpakInput::for_product(
            product(1, 2),
            NpakEntryKind::Raw,
            b"2",
            NpakCompression::None,
        ),
        NpakInput::new(id(1), NpakEntryKind::Raw, b"1", NpakCompression::None),
    ];
    let mut paths = [(&texture, id(1)), (&model, id(9))];
    let bytes = encode_npak_with_paths(&entries, &paths).unwrap();
    entries.reverse();
    paths.reverse();
    assert_eq!(bytes, encode_npak_with_paths(&entries, &paths).unwrap());

    let path_index = 26 + 3 + 3 * 68;
    let path_rows = &bytes[path_index..];
    let mut expected = vec![2, 0, 0, 0];
    for (index, path) in [(2u32, &model), (0, &texture)] {
        let path = path.as_str().as_bytes();
        expected.extend(index.to_le_bytes());
        expected.extend((path.len() as u16).to_le_bytes());
        expected.extend(path);
    }
    assert_eq!(path_rows, expected);

    let archive = NpakArchive::from_bytes(bytes.as_slice()).unwrap();
    assert_eq!(archive.resolve_path(&model), Some(id(9)));
    assert_eq!(archive.resolve_path(&texture), Some(id(1)));
    assert_eq!(
        archive.resolve_path(&AssetSourcePath::new("Texture.png").unwrap()),
        None
    );
    assert_eq!(
        archive.read(archive.resolve_path(&model).unwrap()).unwrap(),
        b"9"
    );
    assert_eq!(archive.read_product(product(1, 2)).unwrap(), b"2");
    assert!(!archive.exists(&VfsPath::new(texture.as_str()).unwrap()));

    #[cfg(any(unix, windows))]
    {
        use std::io::Write as _;
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(&bytes).unwrap();
        let archive = NpakArchive::from_file(file).unwrap();
        assert_eq!(archive.resolve_path(&model), Some(id(9)));
        assert_eq!(archive.resolve_path(&texture), Some(id(1)));
    }
}

#[test]
fn archive_writer_rejects_ambiguous_or_unbound_paths_before_writing() {
    let entries = [
        NpakInput::new(id(1), NpakEntryKind::Raw, b"1", NpakCompression::None),
        NpakInput::for_product(
            product(2, 1),
            NpakEntryKind::Raw,
            b"2",
            NpakCompression::None,
        ),
    ];
    let path = AssetSourcePath::new("sprite.png").unwrap();
    let mut output = Cursor::new(Vec::new());
    assert!(matches!(
        write_npak_with_paths(&mut output, &entries, &[(&path, id(1)), (&path, id(1))]),
        Err(NpakError::DuplicatePath(actual)) if actual == path,
    ));
    for missing in [id(2), id(3)] {
        assert!(matches!(
            write_npak_with_paths(&mut output, &entries, &[(&path, missing)]),
            Err(NpakError::MissingPathTarget { path: actual, id }) if actual == path && id == missing,
        ));
    }
    let long = AssetSourcePath::new("x".repeat(4097)).unwrap();
    assert!(matches!(
        write_npak_with_paths(&mut output, &entries, &[(&long, id(1))]),
        Err(NpakError::InvalidPath { index: 0, .. }),
    ));
    assert!(output.into_inner().is_empty());
}

#[test]
fn archive_reader_rejects_missing_or_invalid_path_indexes() {
    let entries = [
        NpakInput::new(id(1), NpakEntryKind::Raw, b"a", NpakCompression::None),
        NpakInput::for_product(
            product(1, 1),
            NpakEntryKind::Raw,
            b"b",
            NpakCompression::None,
        ),
    ];
    let first = AssetSourcePath::new("ab/z").unwrap();
    let second = AssetSourcePath::new("cd/z").unwrap();
    let path_index = 26 + 2 + 2 * 68;
    let mut old_layout = encode_npak(&entries).unwrap();
    old_layout.truncate(path_index);
    old_layout[18..26].copy_from_slice(&(2 * 68u64).to_le_bytes());
    assert!(NpakArchive::from_bytes(old_layout).is_err());

    let bytes = encode_npak_with_paths(&entries, &[(&first, id(1)), (&second, id(1))]).unwrap();
    let first_row = path_index + 4;
    let second_name = first_row + 6 + first.as_str().len() + 6;
    for (offset, replacement) in [
        (path_index, 0u32.to_le_bytes().to_vec()),
        (path_index, u32::MAX.to_le_bytes().to_vec()),
        (first_row, 1u32.to_le_bytes().to_vec()),
        (first_row, 2u32.to_le_bytes().to_vec()),
        (first_row + 4, 0u16.to_le_bytes().to_vec()),
        (first_row + 4, u16::MAX.to_le_bytes().to_vec()),
        (first_row + 6, vec![0xff]),
        (first_row + 6, b"../z".to_vec()),
        (second_name, b"aa/z".to_vec()),
        (second_name, b"ab/z".to_vec()),
    ] {
        let mut invalid = bytes.clone();
        invalid[offset..offset + replacement.len()].copy_from_slice(&replacement);
        assert!(
            NpakArchive::from_bytes(invalid).is_err(),
            "invalid field at byte {offset}"
        );
    }
}

#[test]
fn archive_round_trips_allocated_kinds_and_rejects_reserved_tags() {
    let reference = product(9, 1);
    let bytes = b"cooked dialogue";
    for kind in [
        NpakEntryKind::LocalizationCatalog,
        NpakEntryKind::DataTable,
        NpakEntryKind::Timeline,
        NpakEntryKind::Mesh2d,
        NpakEntryKind::AudioMix,
        NpakEntryKind::Heightfield,
        NpakEntryKind::NavMesh2d,
        NpakEntryKind::NavMesh3d,
        NpakEntryKind::custom("vendor.dialogue.v1").unwrap(),
        NpakEntryKind::Custom(CUSTOM_TAG_BIT | 1),
    ] {
        let mut encoded = encode_npak(&[NpakInput::for_product(
            reference,
            kind,
            bytes,
            NpakCompression::None,
        )])
        .unwrap();
        let archive = NpakArchive::from_bytes(encoded.as_slice()).unwrap();
        assert_eq!(archive.entry_product(reference).unwrap().kind, kind);
        assert_eq!(archive.read_product_kind(reference, kind).unwrap(), bytes);
        assert!(matches!(
            archive.read_product_kind(reference, NpakEntryKind::Raw),
            Err(NpakError::WrongKind { actual, .. }) if actual == kind
        ));

        let kind_offset = 26 + bytes.len() + 32;
        assert_eq!(
            &encoded[kind_offset..kind_offset + 8],
            &kind.to_wire().to_le_bytes()
        );
        for tag in [0u64, 30, 100, CUSTOM_TAG_BIT - 1] {
            encoded[kind_offset..kind_offset + 8].copy_from_slice(&tag.to_le_bytes());
            assert!(matches!(
                NpakArchive::from_bytes(encoded.as_slice()),
                Err(NpakError::InvalidEntry { index: 0, .. })
            ));
        }
    }
}

#[test]
fn archive_writer_rejects_invalid_custom_tags_before_writing() {
    let mut output = Cursor::new(Vec::new());
    let reference = AssetProductRef::primary(id(2));
    let error = write_npak(
        &mut output,
        &[
            NpakInput::new(id(1), NpakEntryKind::Raw, b"raw", NpakCompression::None),
            NpakInput::for_product(
                reference,
                NpakEntryKind::Custom(1),
                b"custom",
                NpakCompression::None,
            ),
        ],
    )
    .unwrap_err();
    assert!(matches!(
        error,
        NpakError::InvalidKind { reference: actual, kind: NpakEntryKind::Custom(1) } if actual == reference
    ));
    assert!(output.into_inner().is_empty());
}

#[test]
fn archive_requires_v1() {
    let mut bytes = encode_npak(&[]).unwrap();
    for version in [0u16, 2] {
        bytes[4..6].copy_from_slice(&version.to_le_bytes());
        assert!(matches!(
            NpakArchive::from_bytes(bytes.as_slice()),
            Err(NpakError::UnsupportedVersion(found)) if found == version
        ));
    }
}

#[test]
fn archive_rejects_truncated_unsorted_and_unbounded_directories() {
    let bytes = encode_npak(&[
        NpakInput::new(id(1), NpakEntryKind::Raw, b"1", NpakCompression::None),
        NpakInput::for_product(
            product(1, 1),
            NpakEntryKind::Raw,
            b"2",
            NpakCompression::None,
        ),
    ])
    .unwrap();
    let toc = 28;
    let mutations = [
        (4, 3u16.to_le_bytes().to_vec()),
        (6, u32::MAX.to_le_bytes().to_vec()),
        (10, u64::MAX.to_le_bytes().to_vec()),
        (18, 137u64.to_le_bytes().to_vec()),
        (toc, [0; 16].to_vec()),
        (toc + 16, 2u128.to_be_bytes().to_vec()),
        (toc + 32, 99u64.to_le_bytes().to_vec()),
        (toc + 40, 0u64.to_le_bytes().to_vec()),
        (toc + 48, 2u64.to_le_bytes().to_vec()),
        (
            toc + 56,
            (MAX_NPAK_ENTRY_BYTES as u64 + 1).to_le_bytes().to_vec(),
        ),
        (toc + 64, 3u32.to_le_bytes().to_vec()),
        (toc + 64, 1u32.to_le_bytes().to_vec()),
        (toc + 64, 2u32.to_le_bytes().to_vec()),
        (toc + 68 + 16, [0; 16].to_vec()),
    ];
    for (offset, replacement) in mutations {
        let mut broken = bytes.clone();
        broken[offset..offset + replacement.len()].copy_from_slice(&replacement);
        assert!(
            NpakArchive::from_bytes(broken).is_err(),
            "accepted invalid field at byte {offset}"
        );
    }
    assert!(NpakArchive::from_bytes(&bytes[..bytes.len() - 1]).is_err());
    let mut trailing = bytes;
    trailing.push(0);
    assert!(NpakArchive::from_bytes(trailing).is_err());
}

#[test]
fn compressed_entries_read_independently_and_share_the_memory_source_namespace() {
    let data = vec![17u8; 4096];
    let zstd = product(7, 1);
    let mut inputs = [
        NpakInput::new(id(7), NpakEntryKind::Raw, &data, NpakCompression::Lz4),
        NpakInput::for_product(zstd, NpakEntryKind::Mesh, &data, NpakCompression::Zstd),
        NpakInput::new(id(8), NpakEntryKind::Raw, b"safe", NpakCompression::None),
        NpakInput::new(id(9), NpakEntryKind::Raw, b"", NpakCompression::Zstd),
    ];
    let mut bytes = encode_npak(&inputs).unwrap();
    inputs.reverse();
    assert_eq!(bytes, encode_npak(&inputs).unwrap());
    let shared: Arc<[u8]> = Arc::from(bytes.as_slice());
    let archive = NpakArchive::from_bytes(shared).unwrap();
    let compressed = archive.entry(id(7)).unwrap();
    assert_eq!(compressed.compression, NpakCompression::Lz4);
    assert!(compressed.stored_len < compressed.uncompressed_len);
    assert_eq!(archive.read(id(7)).unwrap(), data);
    let zstd_entry = archive.entry_product(zstd).unwrap();
    assert_eq!(zstd_entry.compression, NpakCompression::Zstd);
    assert!(zstd_entry.stored_len < zstd_entry.uncompressed_len);
    assert_eq!(archive.read_product(zstd).unwrap(), data);
    assert_eq!(
        archive.entry(id(9)).unwrap().compression,
        NpakCompression::None
    );
    assert!(archive.read(id(9)).unwrap().is_empty());

    let zstd_path = asset_product_path(zstd);
    let mut memory = MemoryAssetSource::new();
    memory.insert(&asset_id_path(id(8)), b"safe").unwrap();
    memory.insert(&zstd_path, data.as_slice()).unwrap();
    for source in [&archive as &dyn AssetSource, &memory] {
        assert_eq!(read_asset(source, id(8)).unwrap(), b"safe");
        assert!(source.exists(&zstd_path));
        assert_eq!(source.read_bytes(&zstd_path).unwrap(), data);
        assert_eq!(
            read_asset(source, id(1)).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        let child = VfsPath::new(format!("{}/child", asset_id_path(id(8)))).unwrap();
        assert_eq!(
            source.read_bytes(&child).unwrap_err().kind(),
            io::ErrorKind::NotADirectory
        );
    }
    assert_eq!(
        archive.list_dir(&VfsPath::ROOT).unwrap(),
        [
            asset_id_path(id(7)),
            zstd_path,
            asset_id_path(id(8)),
            asset_id_path(id(9))
        ]
    );
    assert!(!archive.exists(&VfsPath::new(id(8).as_uuid().simple().to_string()).unwrap()));

    let mut impossible = bytes.clone();
    let toc = u64::from_le_bytes(impossible[10..18].try_into().unwrap()) as usize;
    impossible[toc + 56..toc + 64]
        .copy_from_slice(&(compressed.stored_len * 255 + 1).to_le_bytes());
    assert!(matches!(
        NpakArchive::from_bytes(impossible),
        Err(NpakError::InvalidEntry { index: 0, .. })
    ));

    let start = compressed.offset as usize;
    bytes[start..start + compressed.stored_len as usize].fill(255);
    let broken = NpakArchive::from_bytes(bytes).unwrap();
    assert!(matches!(
        broken.read(id(7)),
        Err(NpakError::Decompress { .. })
    ));
    assert_eq!(broken.read_product(zstd).unwrap(), data);
    assert_eq!(read_asset(&broken, id(8)).unwrap(), b"safe");
}

#[test]
fn zstd_payloads_require_the_declared_output_size_and_a_single_frame() {
    let reference = product(1, 7);
    let data = [5; 4096];
    let bytes = encode_npak(&[NpakInput::for_product(
        reference,
        NpakEntryKind::Mesh,
        &data,
        NpakCompression::Zstd,
    )])
    .unwrap();
    let toc = u64::from_le_bytes(bytes[10..18].try_into().unwrap()) as usize;

    let mut oversized_claim = bytes.clone();
    oversized_claim[toc + 56..toc + 64].copy_from_slice(&4097u64.to_le_bytes());
    let archive = NpakArchive::from_bytes(oversized_claim).unwrap();
    assert!(matches!(
        archive.read_product(reference),
        Err(NpakError::DecodedLength {
            actual: 4096,
            expected: 4097,
            ..
        })
    ));

    let mut undersized_claim = bytes.clone();
    undersized_claim[toc + 56..toc + 64].copy_from_slice(&4095u64.to_le_bytes());
    let archive = NpakArchive::from_bytes(undersized_claim).unwrap();
    assert!(matches!(
        archive.read_product(reference),
        Err(NpakError::DecompressZstd { .. })
    ));

    let mut trailing_frame = bytes;
    let skippable_frame = b"\x50\x2a\x4d\x18\x00\x00\x00\x00";
    drop(trailing_frame.splice(toc..toc, skippable_frame.iter().copied()));
    let new_toc = toc + skippable_frame.len();
    trailing_frame[10..18].copy_from_slice(&(new_toc as u64).to_le_bytes());
    trailing_frame[new_toc + 48..new_toc + 56]
        .copy_from_slice(&((new_toc - 26) as u64).to_le_bytes());
    let archive = NpakArchive::from_bytes(trailing_frame).unwrap();
    assert!(matches!(
        archive.read_product_kind(reference, NpakEntryKind::Model),
        Err(NpakError::WrongKind { .. })
    ));
    assert!(matches!(
        archive.read_product(reference),
        Err(NpakError::DecompressZstd { .. })
    ));
}

#[cfg(feature = "cooked")]
#[test]
fn zstd_frames_without_a_content_size_are_rejected() {
    use std::io::Write;

    let data = [3; 4096];
    let mut encoder = zstd::stream::Encoder::new(Vec::new(), 3).unwrap();
    encoder.include_contentsize(false).unwrap();
    encoder.write_all(&data).unwrap();
    let frame = encoder.finish().unwrap();
    assert_eq!(
        zstd::zstd_safe::get_frame_content_size(&frame).unwrap(),
        None
    );
    let mut bytes = encode_npak(&[NpakInput::new(
        id(1),
        NpakEntryKind::Raw,
        &data,
        NpakCompression::Zstd,
    )])
    .unwrap();
    let toc = u64::from_le_bytes(bytes[10..18].try_into().unwrap()) as usize;
    drop(bytes.splice(26..toc, frame.iter().copied()));
    let toc = 26 + frame.len();
    bytes[10..18].copy_from_slice(&(toc as u64).to_le_bytes());
    bytes[toc + 48..toc + 56].copy_from_slice(&(frame.len() as u64).to_le_bytes());
    let archive = NpakArchive::from_bytes(bytes).unwrap();
    assert!(
        matches!(archive.read(id(1)), Err(NpakError::DecompressZstd { source, .. })
        if source.kind() == io::ErrorKind::InvalidData && source.to_string().contains("no content size"))
    );
}

#[cfg(any(unix, windows))]
#[test]
fn file_archive_reads_payloads_lazily_from_the_open_file() {
    use nara_asset::cooked::write_npak;

    let reference = product(2, 3);
    let data = [11; 4096];
    let mut file = tempfile::NamedTempFile::new().unwrap();
    write_npak(
        file.as_file_mut(),
        &[
            NpakInput::new(id(2), NpakEntryKind::Raw, b"keep", NpakCompression::None),
            NpakInput::for_product(reference, NpakEntryKind::Mesh, &data, NpakCompression::Zstd),
            NpakInput::new(id(3), NpakEntryKind::Raw, b"lost", NpakCompression::None),
        ],
    )
    .unwrap();
    let archive = NpakArchive::open(file.path()).unwrap();
    file.as_file()
        .set_len(archive.entry(id(3)).unwrap().offset)
        .unwrap();
    assert_eq!(archive.read(id(2)).unwrap(), b"keep");
    assert_eq!(archive.read_product(reference).unwrap(), data);
    assert!(matches!(
        archive.read(id(3)),
        Err(NpakError::Io(error)) if error.kind() == io::ErrorKind::UnexpectedEof
    ));
}

#[test]
fn image_payload_needs_no_png_decoder_and_checks_its_extent_and_exact_length() {
    let image = ImageAsset::new(
        ImageExtent::new(1, 1),
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        vec![11, 22, 33, 44],
    )
    .unwrap();
    let bytes = image.encode_cooked().unwrap();
    assert_eq!(
        &bytes[..24],
        b"NIMG\x01\x00\x01\x02\x00\x00\x00\x00\x01\x00\x00\x00\x01\x00\x00\x00\x01\x00\x00\x00"
    );
    assert_eq!(ImageAsset::from_cooked(&bytes).unwrap(), image);
    assert_eq!(&bytes[24..40], b"\0\0\0\0\0\0\0\0\x04\0\0\0\x04\0\0\0");
    assert!(ImageAsset::from_cooked(&bytes[..23]).is_err());
    let mut wrong_version = bytes.clone();
    for version in [0u16, 2, 3] {
        wrong_version[4..6].copy_from_slice(&version.to_le_bytes());
        assert!(matches!(
            ImageAsset::from_cooked(&wrong_version),
            Err(CookedImageError::UnsupportedVersion(found)) if found == version
        ));
    }
    let mut trailing = bytes.clone();
    trailing.push(0);
    assert!(ImageAsset::from_cooked(&trailing).is_err());
    let mut oversized = bytes;
    oversized[12..16].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(matches!(
        ImageAsset::from_cooked(&oversized),
        Err(CookedImageError::ExtentLimit { .. })
    ));
}

#[test]
fn image_payload_round_trips_bc_blocks_and_rejects_bad_mip_metadata() {
    let extent = ImageExtent::new(12, 8);
    for (format, block_len) in [
        (ImageFormat::Bc4, 8),
        (ImageFormat::Bc5, 16),
        (ImageFormat::Bc7, 16),
    ] {
        let mut data = Vec::new();
        for (value, block_count) in [(3, 6), (5, 2), (7, 1), (9, 1)] {
            data.extend(std::iter::repeat_n(value, block_count * block_len));
        }
        let image =
            ImageAsset::with_mips(extent, format, ImageColorSpace::Linear, 4, data).unwrap();
        let packed = image.encode_cooked().unwrap();
        let levels: Vec<_> = image
            .mips()
            .map(|mip| (mip.extent, mip.bytes.len(), mip.bytes[0]))
            .collect();
        assert_eq!(
            levels,
            vec![
                (extent, 6 * block_len, 3),
                (ImageExtent::new(6, 4), 2 * block_len, 5),
                (ImageExtent::new(3, 2), block_len, 7),
                (ImageExtent::new(1, 1), block_len, 9),
            ]
        );
        assert_eq!(ImageAsset::from_cooked(&packed).unwrap(), image);
        assert!(ImageAsset::from_cooked(&packed[..packed.len() - 1]).is_err());
        let mut invalid = packed;
        invalid[20..24].copy_from_slice(&5_u32.to_le_bytes());
        assert!(ImageAsset::from_cooked(&invalid).is_err());
    }
}

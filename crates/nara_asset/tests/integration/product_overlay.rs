use std::sync::{Arc, Mutex};

use nara_asset::{
    AssetError, AssetLoadError, AssetProductRef, NpakEntryKind,
    NpakEntryKind::{Image, Raw, Scene},
    RuntimeAssetBackend, RuntimeAssetMode,
    RuntimeAssetMode::{Cooked, Source},
    RuntimeAssetPayload, RuntimeAssetSource,
    source::{MemoryAssetSource, asset_product_path},
};
use nara_core::AssetId;

fn memory(
    mode: RuntimeAssetMode,
    products: &[(AssetProductRef, NpakEntryKind, &[u8])],
) -> RuntimeAssetSource {
    let mut files = MemoryAssetSource::new();
    for &(reference, _, bytes) in products {
        files.insert(&asset_product_path(reference), bytes).unwrap();
    }
    let kinds = products
        .iter()
        .map(|&(reference, kind, _)| (reference, kind));
    RuntimeAssetSource::from_memory_products(mode, files, kinds)
}

#[test]
fn replacements_match_the_full_product_reference() {
    let id: AssetId = "0193a100-1111-7000-8000-000000000001".parse().unwrap();
    let other = "0193a100-1111-7000-8000-000000000002".parse().unwrap();
    let primary = AssetProductRef::primary(id);
    let auxiliary = AssetProductRef::named(id, "image").unwrap();
    let sibling = AssetProductRef::named(id, "sibling").unwrap();
    let other_source = AssetProductRef::new(other, auxiliary.product());
    let source = memory(
        Source,
        &[
            (primary, Raw, b"saved scene"),
            (auxiliary, Raw, b"saved image"),
            (sibling, Raw, b"saved sibling"),
            (other_source, Raw, b"saved other source"),
        ],
    );
    let mounted = source.with_product_overrides(
        [
            (primary, Scene, b"snapshot scene".to_vec()),
            (auxiliary, Image, b"snapshot image".to_vec()),
        ],
        None,
    );
    let backend = mounted.backend();
    assert_eq!(backend.mode(), Source);
    assert_eq!(backend.kind(id).unwrap(), Some(Scene));
    assert_eq!(
        backend.read_asset(id, Some(Scene)).unwrap(),
        b"snapshot scene"
    );
    assert_eq!(backend.validate_kind(id, Scene), Ok(()));

    for (reference, kind, bytes, mode) in [
        (primary, Scene, b"snapshot scene".as_slice(), Cooked),
        (auxiliary, Image, b"snapshot image", Cooked),
        (sibling, Raw, b"saved sibling", Source),
        (other_source, Raw, b"saved other source", Source),
    ] {
        let payload = backend.read_product(reference, Some(kind)).unwrap();
        assert_eq!(payload.bytes, bytes);
        assert_eq!(payload.mode, mode);
        assert_eq!(backend.product_kind(reference).unwrap(), Some(kind));
        assert_eq!(backend.validate_product_kind(reference, kind), Ok(()));
    }

    assert!(matches!(
        backend.read_asset(id, Some(Raw)),
        Err(AssetLoadError::WrongKind { id: actual_id, expected: Raw, actual: Scene })
            if actual_id == id
    ));
    assert!(matches!(
        backend.read_product(auxiliary, Some(Raw)),
        Err(AssetLoadError::Request(AssetError::WrongRuntimeProductKind { reference, expected: Raw, actual: Image }))
            if reference == auxiliary
    ));
}

#[test]
fn memory_mount_indexes_only_canonical_root_entries_and_preserves_directories() {
    use nara_core::vfs::VfsPath;

    let id: AssetId = "0193a100-1111-7000-8000-000000000001".parse().unwrap();
    let root = AssetProductRef::primary(id);
    let nested = AssetProductRef::named(id, "nested").unwrap();
    let mut files = MemoryAssetSource::new();
    for path in [
        format!("{id}/{}", asset_product_path(nested)),
        format!("{id}/other"),
        asset_product_path(nested).as_str().to_ascii_uppercase(),
    ] {
        files
            .insert(&VfsPath::new(path).unwrap(), b"ignored")
            .unwrap();
    }
    let fallback = memory(Cooked, &[(root, Raw, b"stale"), (nested, Raw, b"fallback")]);
    let source =
        RuntimeAssetSource::from_memory(Source, files).with_product_overrides([], Some(fallback));
    assert!(matches!(
        source.backend().read_asset(id, None),
        Err(AssetLoadError::Read { source, .. }) if source.kind() == std::io::ErrorKind::IsADirectory
    ));
    assert_eq!(
        source.backend().read_product(nested, None).unwrap().bytes,
        b"fallback"
    );
}

#[test]
fn memory_fallback_keeps_present_and_untyped_primary_products() {
    let id = "0193a100-1111-7000-8000-000000000001".parse().unwrap();
    let present = AssetProductRef::primary(id);
    let missing = AssetProductRef::named(id, "missing").unwrap();
    let mut files = MemoryAssetSource::new();
    files
        .insert(&asset_product_path(present), b"untyped primary")
        .unwrap();
    let primary = RuntimeAssetSource::from_memory(Source, files);
    let fallback = memory(
        Cooked,
        &[(present, Image, b"stale"), (missing, Raw, b"fallback")],
    );
    let mounted = primary.with_product_overrides([], Some(fallback));
    let backend = mounted.backend();
    assert_eq!(
        backend.read_product(present, Some(Raw)).unwrap().bytes,
        b"untyped primary"
    );
    assert_eq!(backend.product_kind(present).unwrap(), None);
    assert_eq!(
        backend.read_product(missing, Some(Raw)).unwrap().bytes,
        b"fallback"
    );
    assert_eq!(backend.product_kind(missing).unwrap(), Some(Raw));
}

#[cfg(all(feature = "cook", any(unix, windows)))]
#[test]
fn fallback_supplies_absent_products_and_preserves_primary_io_errors() {
    use std::{fs, io};

    use nara_asset::{
        AssetPath, SCENE_IMPORTER,
        cooked::{NpakCompression, NpakInput, encode_npak},
    };

    let id: AssetId = "0193a100-1111-7000-8000-000000000001".parse().unwrap();
    let archive_id = "0193a100-1111-7000-8000-000000000002".parse().unwrap();
    let scene = AssetProductRef::primary(id);
    let missing = AssetProductRef::named(id, "image").unwrap();
    let archive_product = AssetProductRef::named(archive_id, "image").unwrap();
    let directory = tempfile::tempdir().unwrap();
    let assets = directory.path().join("assets");
    fs::create_dir(&assets).unwrap();
    let scene_path = assets.join("local.scene.ron");
    fs::write(&scene_path, b"project scene").unwrap();
    fs::write(
        assets.join("local.scene.ron.meta"),
        format!(r#"AssetMeta(id: "{id}", importer: "{SCENE_IMPORTER}", settings: ())"#),
    )
    .unwrap();

    let source = RuntimeAssetSource::from_project_dir(directory.path(), "assets").unwrap();
    let archive = encode_npak(&[
        NpakInput::for_product(scene, Scene, b"stale scene", NpakCompression::None),
        NpakInput::for_product(missing, Image, b"stale auxiliary", NpakCompression::None),
        NpakInput::for_product(
            archive_product,
            Image,
            b"archive only",
            NpakCompression::None,
        ),
    ])
    .unwrap();
    let fallback = RuntimeAssetSource::from_npak_bytes(archive).unwrap();
    let mounted = source.with_product_overrides([], Some(fallback));
    let backend = mounted.backend();
    assert_eq!(backend.meta(id).unwrap().importer(), SCENE_IMPORTER);
    assert!(backend.meta(archive_id).is_none());
    let path = AssetPath::new("local.scene.ron").unwrap();
    assert_eq!(backend.resolve_path(&path), Some(id));
    assert_eq!(
        backend.read_asset(id, Some(Scene)).unwrap(),
        b"project scene"
    );

    let payload = backend.read_product(archive_product, Some(Image)).unwrap();
    assert_eq!(payload.bytes, b"archive only");
    assert_eq!(payload.mode, Cooked);
    assert_eq!(backend.product_kind(archive_product).unwrap(), Some(Image));
    assert_eq!(
        backend.read_product(missing, Some(Image)).unwrap().bytes,
        b"stale auxiliary"
    );
    assert_eq!(backend.product_kind(missing).unwrap(), Some(Image));
    assert_eq!(backend.validate_product_kind(missing, Image), Ok(()));

    fs::remove_file(scene_path).unwrap();
    assert!(matches!(
        backend.read_asset(id, Some(Scene)),
        Err(AssetLoadError::Read { id: actual, source })
            if actual == id && source.kind() == io::ErrorKind::NotFound
    ));
}

struct Backend {
    calls: Arc<Mutex<Vec<(&'static str, bool)>>>,
    name: &'static str,
    uncached: AssetProductRef,
}

impl RuntimeAssetBackend for Backend {
    fn mode(&self) -> RuntimeAssetMode {
        RuntimeAssetMode::Cooked
    }

    fn read_asset(
        &self,
        id: AssetId,
        kind: Option<NpakEntryKind>,
    ) -> Result<Vec<u8>, AssetLoadError> {
        self.read_product(AssetProductRef::primary(id), kind)
            .map(|payload| payload.bytes)
    }

    fn read_product(
        &self,
        _: AssetProductRef,
        _: Option<NpakEntryKind>,
    ) -> Result<RuntimeAssetPayload, AssetLoadError> {
        self.calls.lock().unwrap().push((self.name, false));
        Ok(RuntimeAssetPayload::new(b"ordinary".to_vec(), self.mode()))
    }

    fn read_resident(
        &self,
        reference: AssetProductRef,
        _: Option<NpakEntryKind>,
    ) -> Result<RuntimeAssetPayload, AssetLoadError> {
        self.calls.lock().unwrap().push((self.name, true));
        if self.name == "fallback" {
            Ok(RuntimeAssetPayload::new(b"resident".to_vec(), self.mode()))
        } else if reference == self.uncached {
            Err(AssetLoadError::NotResident { reference })
        } else {
            Err(AssetLoadError::NotFound { reference })
        }
    }
}

#[test]
fn overlay_forwards_resident_reads_and_falls_back_only_for_missing_keys() {
    let [overridden, absent, uncached] = [
        "0193a100-1111-7000-8000-000000000001",
        "0193a100-1111-7000-8000-000000000002",
        "0193a100-1111-7000-8000-000000000003",
    ]
    .map(|id| AssetProductRef::primary(id.parse().unwrap()));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let source = |name| {
        RuntimeAssetSource::new(Backend {
            calls: calls.clone(),
            name,
            uncached,
        })
    };
    let overlay = source("primary").with_product_overrides(
        [(overridden, NpakEntryKind::Raw, b"override".to_vec())],
        Some(source("fallback")),
    );
    let backend = overlay.backend();
    assert_eq!(
        backend
            .read_resident(overridden, Some(NpakEntryKind::Raw))
            .unwrap()
            .bytes,
        b"override"
    );
    assert_eq!(
        backend.read_resident(absent, None).unwrap().bytes,
        b"resident"
    );
    assert!(
        matches!(backend.read_resident(uncached, None), Err(AssetLoadError::NotResident { reference }) if reference == uncached)
    );
    assert_eq!(
        backend.read_product(absent, None).unwrap().bytes,
        b"ordinary"
    );
    assert_eq!(
        *calls.lock().unwrap(),
        [
            ("primary", true),
            ("fallback", true),
            ("primary", true),
            ("primary", false)
        ]
    );
}

#[cfg(all(feature = "cook", any(unix, windows)))]
#[test]
fn project_overlay_and_distribution_overlay_range_slice_fallthrough_and_shadowing() {
    use std::{fs, io};

    use nara_asset::{
        OverlayAssetBackend, SCENE_IMPORTER,
        cooked::{NpakCompression, NpakInput, PatchMode, PatchPolicy, TombstoneSet, encode_npak},
    };

    let owned_id: AssetId = "0193a100-1111-7000-8000-000000000011".parse().unwrap();
    let archive_only_id: AssetId = "0193a100-1111-7000-8000-000000000012".parse().unwrap();
    let tombstoned_id: AssetId = "0193a100-1111-7000-8000-000000000013".parse().unwrap();
    let owned_product = AssetProductRef::primary(owned_id);
    let archive_only_product = AssetProductRef::primary(archive_only_id);
    let tombstoned_product = AssetProductRef::primary(tombstoned_id);

    let directory = tempfile::tempdir().unwrap();
    let assets = directory.path().join("assets");
    fs::create_dir(&assets).unwrap();
    fs::write(assets.join("owned.scene.ron"), b"project-owned-scene").unwrap();
    fs::write(
        assets.join("owned.scene.ron.meta"),
        format!(r#"AssetMeta(id: "{owned_id}", importer: "{SCENE_IMPORTER}", settings: ())"#),
    )
    .unwrap();

    let project_source = RuntimeAssetSource::from_project_dir(directory.path(), "assets").unwrap();
    let archive_bytes = encode_npak(&[
        NpakInput::for_product(
            owned_product,
            Scene,
            b"stale-fallback-scene",
            NpakCompression::None,
        ),
        NpakInput::for_product(
            archive_only_product,
            Raw,
            b"0123456789abcdef",
            NpakCompression::None,
        ),
        NpakInput::for_product(
            tombstoned_product,
            Raw,
            b"deleted-in-patch",
            NpakCompression::None,
        ),
    ])
    .unwrap();
    let npak_source = RuntimeAssetSource::from_npak_bytes(archive_bytes).unwrap();

    // 1. ProductOverlay: ProjectBackend (primary) + NpakArchive (fallback)
    let product_overlay = project_source.clone().with_product_overrides(
        [(tombstoned_product, Raw, b"override-bytes".to_vec())],
        Some(npak_source.clone()),
    );
    // Product missing from ProjectBackend falls through to NpakArchive for range/slice/len!
    assert_eq!(
        product_overlay
            .read_product_range(archive_only_product, 4, 6)
            .unwrap()
            .as_deref(),
        Some(b"456789".as_slice())
    );
    assert_eq!(
        product_overlay
            .product_uncompressed_len(archive_only_product)
            .unwrap(),
        Some(16)
    );
    let slice = product_overlay
        .open_product_slice(archive_only_product)
        .unwrap()
        .expect("fallback archive slice should open");
    assert_eq!(slice.byte_len(), 16);
    let mut reader = slice.open_reader().unwrap();
    let mut all = Vec::new();
    io::Read::read_to_end(&mut reader, &mut all).unwrap();
    assert_eq!(all, b"0123456789abcdef");

    // Product owned by ProjectBackend returns Ok(None) and NEVER leaks stale fallback bytes!
    assert_eq!(
        product_overlay
            .read_product_range(owned_product, 0, 5)
            .unwrap(),
        None
    );
    assert_eq!(
        product_overlay
            .product_uncompressed_len(owned_product)
            .unwrap(),
        None
    );
    assert!(
        product_overlay
            .open_product_slice(owned_product)
            .unwrap()
            .is_none()
    );

    // Explicit override shadows fallback on range/slice/len too.
    assert_eq!(
        product_overlay
            .read_product_range(tombstoned_product, 0, 8)
            .unwrap()
            .as_deref(),
        Some(b"override".as_slice())
    );
    assert_eq!(
        product_overlay
            .product_uncompressed_len(tombstoned_product)
            .unwrap(),
        Some(14)
    );

    // 2. OverlayAssetBackend: ProjectBackend delta layer over NpakArchive base + tombstone
    let mut dist = OverlayAssetBackend::new(npak_source, [0x42; 32]);
    let mut tombstones = TombstoneSet::default();
    tombstones.insert(tombstoned_product);
    dist.mount_layer(
        project_source,
        PatchPolicy {
            mode: PatchMode::Overlay,
            priority: 10,
        },
        tombstones,
    );
    let dist_source = RuntimeAssetSource::new(dist);

    // Missing in project patch layer -> falls through cleanly to NpakArchive base!
    assert_eq!(
        dist_source
            .read_product_range(archive_only_product, 10, 6)
            .unwrap()
            .as_deref(),
        Some(b"abcdef".as_slice())
    );
    assert_eq!(
        dist_source
            .product_uncompressed_len(archive_only_product)
            .unwrap(),
        Some(16)
    );
    let base_slice = dist_source
        .open_product_slice(archive_only_product)
        .unwrap()
        .expect("base archive slice should open");
    assert_eq!(base_slice.byte_len(), 16);

    // Owned by project patch layer -> Ok(None), NEVER leaks stale base bytes!
    assert_eq!(
        dist_source.read_product_range(owned_product, 0, 5).unwrap(),
        None
    );
    assert_eq!(
        dist_source.product_uncompressed_len(owned_product).unwrap(),
        None
    );
    assert!(
        dist_source
            .open_product_slice(owned_product)
            .unwrap()
            .is_none()
    );

    // Tombstoned in patch layer -> NotFound, NEVER leaks through to base!
    assert_eq!(
        dist_source
            .read_product_range(tombstoned_product, 0, 4)
            .unwrap_err()
            .kind(),
        io::ErrorKind::NotFound
    );
    assert_eq!(
        dist_source
            .open_product_slice(tombstoned_product)
            .err()
            .map(|e| e.kind()),
        Some(io::ErrorKind::NotFound)
    );
    assert_eq!(
        dist_source
            .product_uncompressed_len(tombstoned_product)
            .unwrap_err()
            .kind(),
        io::ErrorKind::NotFound
    );
}

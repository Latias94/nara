use std::{fs, sync::Arc};

use nara_asset::image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat};

use super::*;

fn project() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    fs::create_dir_all(root.path().join("assets/sprites")).unwrap();
    fs::write(root.path().join("assets/sprites/a.png"), [21]).unwrap();
    root
}

#[test]
fn import_preserves_id_and_rejects_external_edits_and_creation_races() {
    let temp = project();
    let root = temp.path();
    let path = "sprites/a.png";
    let sidecar = root.join("assets/sprites/a.png.meta");
    let mut draft = AssetImportDraft::load(root, path).unwrap();
    let mut other = AssetImportDraft::load(root, path).unwrap();
    assert!(!sidecar.exists());
    draft.apply().unwrap();
    assert!(!draft.is_dirty());
    assert!(matches!(other.apply(), Err(AssetFileError::Conflict(_))));
    other.revert().unwrap();
    let image = other.image_mut().unwrap();
    image.filter = ImageFilter::Linear;
    image.normal_map = true;
    assert!(matches!(other.apply(), Err(AssetFileError::Settings(_))));
    other.image_mut().unwrap().srgb = false;
    other.image_mut().unwrap().container_compression = ContainerCompression::Zstd;
    other.apply().unwrap();
    let loaded = AssetImportDraft::load(root, path).unwrap();
    assert_eq!(loaded.meta().id(), draft.meta().id());
    assert_eq!(loaded.image(), other.image());
    other.image_mut().unwrap().mipmaps = true;
    let external = format!("{} // external", loaded.meta().as_ron());
    fs::write(&sidecar, &external).unwrap();
    assert!(matches!(other.apply(), Err(AssetFileError::Conflict(_))));
    assert!(other.is_dirty());
    assert_eq!(fs::read_to_string(&sidecar).unwrap(), external);
    assert!(
        fs::read_dir(sidecar.parent().unwrap())
            .unwrap()
            .all(|entry| {
                !entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".stage-")
            })
    );
}

#[test]
fn delete_reports_sorted_path_and_uuid_hits_and_skips_own_meta() {
    let temp = project();
    let root = temp.path();
    let path = "sprites/a.png";
    let mut draft = AssetImportDraft::load(root, path).unwrap();
    draft.apply().unwrap();
    let scene = root.join("assets/main.scene.ron");
    let other = root.join("assets/b.mat2d.ron");
    fs::write(&scene, draft.meta().id().to_string()).unwrap();
    fs::write(&other, "assets/sprites/a.png").unwrap();
    let hits = scan_asset_references(root, path).unwrap();
    assert_eq!(reference_names(&hits), "b.mat2d.ron, main.scene.ron");
    assert!(matches!(
        delete_project_asset(root, path, false),
        Err(AssetFileError::Referenced(files)) if files == hits
    ));
    fs::remove_file(scene).unwrap();
    fs::remove_file(other).unwrap();
    delete_project_asset(root, path, false).unwrap();
    assert!(!root.join("assets/sprites/a.png").exists());
    assert!(!root.join("assets/sprites/a.png.meta").exists());
}

#[test]
fn rename_moves_the_pair_and_never_overwrites_a_destination() {
    let temp = project();
    let root = temp.path();
    let old = "sprites/a.png";
    let new = "sprites/b.png";
    let mut draft = AssetImportDraft::load(root, old).unwrap();
    draft.apply().unwrap();
    for path in ["../a.png", "/a.png", "sprites/.a.png", "sprites/a.ktx2", ""] {
        assert!(rename_project_asset(root, old, path).is_err());
        assert!(delete_project_asset(root, path, true).is_err());
    }
    for path in ["assets/sprites/b.png", "assets/sprites/b.png.meta"] {
        let collision = root.join(path);
        fs::write(&collision, "keep").unwrap();
        assert!(matches!(
            rename_project_asset(root, old, new),
            Err(AssetFileError::Exists(_))
        ));
        assert_eq!(fs::read_to_string(&collision).unwrap(), "keep");
        fs::remove_file(collision).unwrap();
    }
    rename_project_asset(root, old, new).unwrap();
    assert!(!root.join("assets/sprites/a.png").exists());
    assert!(!root.join("assets/sprites/a.png.meta").exists());
    let moved = AssetImportDraft::load(root, new).unwrap();
    assert_eq!(moved.meta(), draft.meta());
    rename_project_asset(root, new, "c.png").unwrap();
    assert_eq!(fs::read(root.join("assets/c.png")).unwrap(), [21]);
    let moved = AssetImportDraft::load(root, "c.png").unwrap();
    assert_eq!(moved.meta(), draft.meta());
    assert!(!root.join("assets/sprites/b.png.meta").exists());
}

#[cfg(unix)]
#[test]
fn force_does_not_follow_links() {
    let temp = project();
    let root = temp.path();
    let assets = root.join("assets");
    std::os::unix::fs::symlink(assets.join("sprites"), assets.join("link")).unwrap();
    assert!(delete_project_asset(root, "link/a.png", true).is_err());
    std::os::unix::fs::symlink(assets.join("sprites/a.png"), assets.join("alias.png")).unwrap();
    assert!(delete_project_asset(root, "alias.png", true).is_err());
    assert!(assets.join("sprites/a.png").exists());
}

#[test]
fn thumbnail_cache_reuses_pixels_and_evicts_the_least_recently_used() {
    let temp = project();
    let root = temp.path();
    for name in ["b.png", "c.png"] {
        fs::write(root.join("assets").join(name), [17]).unwrap();
    }
    let mut cache = AssetThumbnailCache::new(2, 64);
    let mut get = |path: &str| {
        cache
            .get_or_decode(root, path, |bytes| {
                ImageAsset::new(
                    ImageExtent::new(128, 64),
                    ImageFormat::Rgba8,
                    ImageColorSpace::Srgb,
                    vec![bytes[0]; 128 * 64 * 4],
                )
                .map_err(io::Error::other)
            })
            .unwrap()
    };
    let a = get("sprites/a.png");
    let b = get("b.png");
    assert_eq!(a.extent, ImageExtent::new(64, 32));
    assert_eq!(a.rgba.len(), 64 * 32 * 4);
    assert!(Arc::ptr_eq(&a, &get("sprites/a.png")));
    get("c.png");
    assert!(!Arc::ptr_eq(&b, &get("b.png")));
    fs::write(root.join("assets/b.png"), [99]).unwrap();
    assert_eq!(get("b.png").rgba[0], 99);
}

#[test]
fn oversized_thumbnails_never_reach_the_decoder() {
    let temp = project();
    let root = temp.path();
    fs::File::create(root.join("assets/large.png"))
        .unwrap()
        .set_len(16 * 1024 * 1024 + 1)
        .unwrap();
    let mut cache = AssetThumbnailCache::default();
    assert!(matches!(
        cache.get_or_decode(root, "large.png", |_| panic!("unexpected decode")),
        Err(AssetFileError::Io(error)) if error.kind() == io::ErrorKind::FileTooLarge
    ));
}

#[test]
fn recycle_bin_preserves_bytes_identity_and_refuses_overwrites() {
    let temp = project();
    let root = temp.path();
    let path = "sprites/a.png";
    let mut draft = AssetImportDraft::load(root, path).unwrap();
    draft.apply().unwrap();
    let meta = fs::read(root.join("assets/sprites/a.png.meta")).unwrap();
    let entry = delete_project_asset(root, path, false).unwrap();
    assert_eq!(trashed_assets(root).unwrap(), std::slice::from_ref(&entry));
    let file = root.join("assets/sprites/a.png");
    fs::write(&file, [42]).unwrap();
    assert!(matches!(
        restore_trashed_asset(root, &entry.key),
        Err(AssetFileError::Exists(_))
    ));
    fs::remove_file(&file).unwrap();
    let nested = root.join("assets/sprites");
    fs::rename(&nested, root.join("assets/old-sprites")).unwrap();
    assert_eq!(
        restore_trashed_asset(root, &entry.key).unwrap().as_str(),
        path
    );
    assert_eq!(fs::read(file).unwrap(), [21]);
    assert_eq!(
        fs::read(root.join("assets/sprites/a.png.meta")).unwrap(),
        meta
    );
    assert!(trashed_assets(root).unwrap().is_empty());
}

#[test]
fn failed_destination_sync_precedes_any_source_removal() {
    let temp = project();
    let assets = temp.path().join("assets");
    fs::write(assets.join("sprites/a.png.meta"), b"meta").unwrap();
    let mut checked = false;
    let result = rename_with_sync(temp.path(), "sprites/a.png", "b.png", |target| {
        for suffix in ["", ".meta"] {
            target.file_entry(&format!("b.png{suffix}"))?;
            assert!(assets.join(format!("sprites/a.png{suffix}")).exists());
        }
        checked = true;
        Err(io::Error::other("sync failed"))
    });
    assert!(checked && result.is_err());
    for suffix in ["", ".meta"] {
        assert!(!assets.join(format!("b.png{suffix}")).exists());
        assert!(assets.join(format!("sprites/a.png{suffix}")).exists());
    }
}

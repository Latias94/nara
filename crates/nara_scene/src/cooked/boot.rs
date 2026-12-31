//! NBP1 startup index embedded as a raw product in the desktop archive and Web boot pack.
//!
//! The four-byte magic is followed by the 32-byte entry scene key (all zero for asset-only
//! delivery), then the sorted 32-byte keys of the products to preload.

use nara_asset::AssetProductRef;
#[cfg(any(feature = "runtime", all(feature = "cook", any(unix, windows))))]
use nara_asset::NpakEntryKind;
#[cfg(any(feature = "cook", feature = "runtime"))]
use nara_asset::cooked::NpakError;
use nara_core::AssetId;

#[cfg(any(feature = "cook", feature = "runtime"))]
const MAGIC: [u8; 4] = *b"NBP1";
#[cfg(any(feature = "cook", feature = "runtime"))]
const PRODUCT_BYTES: usize = 32;
const BOOT_INDEX: AssetId = match AssetId::try_from_uuid(uuid::Uuid::from_u128(
    0xd74a1ee5_c35f_5f39_976d_20835a90955f,
)) {
    Ok(id) => id,
    Err(_) => unreachable!(),
};
pub const BOOT_INDEX_PRODUCT: AssetProductRef = AssetProductRef::primary(BOOT_INDEX);
pub const MAX_BOOT_PRODUCT_BYTES: u64 = 256 * 1024 * 1024;

/// Encodes the resolved entry scene and startup products in stable order.
#[cfg(feature = "cook")]
pub fn encode_boot_index(
    entry_scene: Option<AssetProductRef>,
    products: &[AssetProductRef],
) -> Result<Vec<u8>, NpakError> {
    validate_index(entry_scene, products)?;
    let mut bytes = Vec::with_capacity(MAGIC.len() + (1 + products.len()) * PRODUCT_BYTES);
    bytes.extend_from_slice(&MAGIC);
    bytes.extend_from_slice(&entry_scene.map_or([0; PRODUCT_BYTES], AssetProductRef::to_bytes));
    for product in products {
        bytes.extend_from_slice(&product.to_bytes());
    }
    Ok(bytes)
}

/// The reserved NPAK product containing the startup index.
#[cfg(all(feature = "cook", any(unix, windows)))]
pub fn boot_index_entry(bytes: &[u8]) -> nara_asset::cooked::NpakInput<'_> {
    use nara_asset::cooked::{NpakCompression, NpakInput};

    NpakInput::new(BOOT_INDEX, NpakEntryKind::Raw, bytes, NpakCompression::None)
}

/// Whether a product uses the source UUID reserved for the startup index.
pub fn uses_boot_index_id(product: AssetProductRef) -> bool {
    product.source_id() == BOOT_INDEX
}

#[cfg(any(feature = "cook", feature = "runtime"))]
fn validate_index(
    entry_scene: Option<AssetProductRef>,
    products: &[AssetProductRef],
) -> Result<(), NpakError> {
    if entry_scene.is_some_and(|entry| !entry.is_primary() || uses_boot_index_id(entry)) {
        return Err(NpakError::InvalidHeader("invalid scene boot entry key"));
    }
    if products.len() >= nara_asset::cooked::MAX_NPAK_ENTRIES
        || products.windows(2).any(|pair| pair[0] >= pair[1])
        || products.iter().copied().any(uses_boot_index_id)
    {
        return Err(NpakError::InvalidHeader("invalid scene boot product list"));
    }
    Ok(())
}

#[cfg(feature = "runtime")]
fn decode_boot_index(
    bytes: &[u8],
) -> Result<(Option<AssetProductRef>, Vec<AssetProductRef>), NpakError> {
    let invalid = || NpakError::InvalidHeader("malformed scene boot index");
    let (rows, remainder) = bytes
        .strip_prefix(&MAGIC)
        .ok_or_else(invalid)?
        .as_chunks::<PRODUCT_BYTES>();
    let (entry, rows) = rows.split_first().ok_or_else(invalid)?;
    if !remainder.is_empty() || rows.len() >= nara_asset::cooked::MAX_NPAK_ENTRIES {
        return Err(invalid());
    }
    let entry_scene = (*entry != [0; PRODUCT_BYTES])
        .then(|| AssetProductRef::from_bytes(*entry).map_err(|_| invalid()))
        .transpose()?;
    let products = rows
        .iter()
        .map(|&row| AssetProductRef::from_bytes(row).map_err(|_| invalid()))
        .collect::<Result<Vec<_>, _>>()?;
    validate_index(entry_scene, &products)?;
    Ok((entry_scene, products))
}

/// Resolves the cooked `[delivery].scenes[0]` from either mounted archive type.
/// The entry scene must be locally available for synchronous activation.
#[cfg(feature = "runtime")]
pub fn entry_scene(
    source: &nara_asset::RuntimeAssetSource,
) -> Result<AssetProductRef, nara_asset::AssetLoadError> {
    let backend = source.backend();
    let index = backend.read_resident(BOOT_INDEX_PRODUCT, Some(NpakEntryKind::Raw))?;
    let (entry, _) = decode_boot_index(&index.bytes)?;
    let entry = entry.ok_or(NpakError::InvalidHeader(
        "no [delivery].scenes[0] in the boot index",
    ))?;
    source.require_resident(entry, Some(NpakEntryKind::Scene))?;
    Ok(entry)
}

/// Returns the canonical Cook state directory (`<project>/.nara/derived/cook`).
#[must_use]
pub fn project_cook_dir(project: &std::path::Path) -> std::path::PathBuf {
    nara_core::ProjectWorkspaceLayout::new(project).cook_dir()
}

/// Returns the canonical Cook archive path (`<project>/.nara/derived/cook/game.npak`).
#[must_use]
pub fn project_cooked_archive(project: &std::path::Path) -> std::path::PathBuf {
    nara_core::ProjectWorkspaceLayout::new(project).cook_archive()
}

#[cfg(all(feature = "runtime", any(unix, windows)))]
#[derive(Debug, thiserror::Error)]
pub enum PackageOpenError {
    #[error("no scene package matches enabled texture features {enabled:?}")]
    Incompatible {
        enabled: nara_asset::image::TextureCapabilities,
    },
    #[error("failed to mount scene package {index} at {path}: {source}")]
    Archive {
        index: usize,
        path: std::path::PathBuf,
        source: NpakError,
    },
}

/// Chooses before opening any files. The returned index is zero for the preferred
/// package and positive for an explicit fallback. Corruption is reported directly.
#[cfg(all(feature = "runtime", any(unix, windows)))]
pub fn open_compatible_scene_archive<P: AsRef<std::path::Path>>(
    candidates: &[nara_asset::image::TexturePackage<P>],
    enabled: nara_asset::image::TextureCapabilities,
) -> Result<(usize, nara_asset::RuntimeAssetSource), PackageOpenError> {
    use nara_asset::image::TexturePackageKind;
    let index = candidates
        .iter()
        .position(|p| p.kind == TexturePackageKind::NpakArchive && enabled.supports(p.required))
        .ok_or(PackageOpenError::Incompatible { enabled })?;
    let candidate = &candidates[index];
    let path = candidate.source.as_ref();
    // Hash and mount the same open file even if a later Cook replaces the path.
    let mount = || -> Result<_, NpakError> {
        let mut file = nara_core::vfs::open_regular(path)?;
        let digest = blake3::Hasher::new().update_reader(&mut file)?.finalize();
        if digest.to_hex().as_str() != candidate.archive_digest {
            return Err(NpakError::InvalidHeader(
                "texture package archive digest mismatch",
            ));
        }
        open_archive(nara_asset::cooked::NpakArchive::from_file(file)?)
    };
    mount()
        .map(|source| (index, source))
        .map_err(|source| PackageOpenError::Archive {
            index,
            path: path.to_owned(),
            source,
        })
}

/// Opens a desktop scene archive and reads its startup products before mounting it. Other
/// products remain file-backed. Works with archives that declare no startup products.
#[cfg(all(feature = "runtime", any(unix, windows)))]
pub fn open_scene_archive(
    path: impl AsRef<std::path::Path>,
) -> Result<nara_asset::RuntimeAssetSource, NpakError> {
    open_archive(nara_asset::cooked::NpakArchive::open(path)?)
}

#[cfg(all(feature = "runtime", any(unix, windows)))]
fn open_archive(
    archive: nara_asset::cooked::NpakArchive,
) -> Result<nara_asset::RuntimeAssetSource, NpakError> {
    use std::sync::Arc;

    use nara_asset::RuntimeAssetSource;

    let archive = Arc::new(archive);
    let source = RuntimeAssetSource::from_npak_archive(archive.clone());
    let Some(index) = archive.entry(BOOT_INDEX) else {
        return Ok(source);
    };
    let limit = MAGIC.len() + nara_asset::cooked::MAX_NPAK_ENTRIES * PRODUCT_BYTES;
    if index.uncompressed_len > limit as u64 {
        return Err(NpakError::InvalidHeader("malformed scene boot index"));
    }
    let bytes = archive.read_kind(BOOT_INDEX, NpakEntryKind::Raw)?;
    let (_, products) = decode_boot_index(&bytes)?;
    let mut remaining = MAX_BOOT_PRODUCT_BYTES;
    let mut resident = Vec::with_capacity(products.len());
    for product in products {
        let entry = archive
            .entry_product(product)
            .ok_or(NpakError::NotFound(product))?;
        remaining =
            remaining
                .checked_sub(entry.uncompressed_len)
                .ok_or(NpakError::InvalidHeader(
                    "scene boot products exceed the residency budget",
                ))?;
        resident.push((product, entry.kind, archive.read_product(product)?));
    }
    Ok(source.with_product_overrides(resident, None))
}

/// Opens an archive and reads its companion files from the same Cook generation.
/// Standalone exports have no concurrent Cook writer and need no reader lock.
#[cfg(all(feature = "runtime", any(unix, windows)))]
pub fn open_scene_archive_with<T>(
    path: &std::path::Path,
    read_companion: impl FnOnce(&std::path::Path) -> std::io::Result<T>,
) -> std::io::Result<(nara_asset::RuntimeAssetSource, T)> {
    with_scene_archive_snapshot(path, |directory| {
        let source = open_scene_archive(path).map_err(std::io::Error::other)?;
        Ok((source, read_companion(directory)?))
    })
}

/// Runs a reader while holding the shared Cook lock, when one exists beside the archive.
#[cfg(all(feature = "runtime", any(unix, windows)))]
pub fn with_scene_archive_snapshot<T, E: From<std::io::Error>>(
    path: &std::path::Path,
    read: impl FnOnce(&std::path::Path) -> Result<T, E>,
) -> Result<T, E> {
    use std::{fs::File, io, path::Path, time::Duration};

    const COOK_LOCK_TIMEOUT: Duration = Duration::from_secs(30);

    let directory = path.parent().unwrap_or_else(|| Path::new(""));
    let cook_state = nara_core::ProjectWorkspaceLayout::is_cook_state_dir(directory);
    let _lock = match File::open(directory.join(nara_core::ProjectWorkspaceLayout::COOK_LOCK_FILE))
    {
        Ok(lock) => {
            nara_core::vfs::lock_file_shared_with_timeout(&lock, COOK_LOCK_TIMEOUT, || false)?;
            if directory
                .join(nara_core::ProjectWorkspaceLayout::COOK_PENDING_FILE)
                .try_exists()?
            {
                return Err(io::Error::other("an interrupted Cook needs recovery").into());
            }
            Some(lock)
        }
        Err(error) if !cook_state && error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    read(directory)
}

/// Streams the BLAKE3 fingerprint of the bytes in a scene archive.
#[cfg(all(feature = "runtime", any(unix, windows)))]
pub fn archive_blake3(path: &std::path::Path) -> std::io::Result<String> {
    let mut hasher = blake3::Hasher::new();
    hasher.update_reader(std::fs::File::open(path)?)?;
    Ok(hasher.finalize().to_hex().to_string())
}

/// Opens the shipped `game.npak` beside the running executable.
#[cfg(all(feature = "runtime", any(unix, windows)))]
pub fn open_packaged_scene_archive() -> std::io::Result<nara_asset::RuntimeAssetSource> {
    let path = std::env::current_exe()?.with_file_name("game.npak");
    open_scene_archive(&path)
        .map_err(|error| std::io::Error::other(format!("{}: {error}", path.display())))
}

/// Opens `game.npak` and a companion from the running executable's directory.
#[cfg(all(feature = "runtime", any(unix, windows)))]
pub fn open_packaged_scene_archive_with<T>(
    read_companion: impl FnOnce(&std::path::Path) -> std::io::Result<T>,
) -> std::io::Result<(nara_asset::RuntimeAssetSource, T)> {
    let path = std::env::current_exe()?.with_file_name("game.npak");
    open_scene_archive_with(&path, read_companion)
        .map_err(|error| std::io::Error::new(error.kind(), format!("{}: {error}", path.display())))
}

/// Preloads the web boot pack and mounts it with the standard Web export budget
/// (96 MiB input/decode, 128 MiB resident output).
#[cfg(all(feature = "runtime", target_arch = "wasm32", target_os = "unknown"))]
pub async fn open_web_scene_archive()
-> Result<nara_asset::RuntimeAssetSource, nara_asset::AssetLoadError> {
    open_web_scene_archive_with_budget(nara_asset::SegmentBudgetConfig::wasm_standard()).await
}

/// Mounts the web boot pack with an explicit budget, e.g. `SegmentBudgetConfig::wasm_constrained()`.
#[cfg(all(feature = "runtime", target_arch = "wasm32", target_os = "unknown"))]
pub async fn open_web_scene_archive_with_budget(
    budget: nara_asset::SegmentBudgetConfig,
) -> Result<nara_asset::RuntimeAssetSource, nara_asset::AssetLoadError> {
    nara_asset::RuntimeAssetSource::preload_web_source(budget).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[cfg(all(feature = "cook", feature = "runtime", any(unix, windows)))]
    #[test]
    fn incompatible_paths_are_never_opened_and_fallback_mounts_the_entry_scene() {
        use nara_asset::{
            cooked::{NpakCompression, NpakInput, encode_npak},
            image::{TextureCapabilities, TexturePackage, TexturePackageKind},
        };
        let tmp = tempfile::tempdir().unwrap();
        let entry =
            AssetProductRef::primary("0193a100-1111-7000-8000-000000000007".parse().unwrap());
        let index = encode_boot_index(Some(entry), &[entry]).unwrap();
        let bytes = encode_npak(&[
            boot_index_entry(&index),
            NpakInput::new(
                entry.source_id(),
                NpakEntryKind::Scene,
                b"entry",
                NpakCompression::None,
            ),
        ])
        .unwrap();
        let fallback = tmp.path().join("fallback.npak");
        std::fs::write(&fallback, &bytes).unwrap();
        let enabled = TextureCapabilities::default();
        let astc = TextureCapabilities {
            astc: true,
            ..enabled
        };
        let packages = [
            TexturePackage {
                kind: TexturePackageKind::NpakArchive,
                archive_digest: String::new(),
                required: astc,
                source: tmp.path().join("missing.npak"),
            },
            TexturePackage {
                kind: TexturePackageKind::WebManifest,
                archive_digest: String::new(),
                required: enabled,
                source: tmp.path().join("assets.manifest"),
            },
            TexturePackage {
                kind: TexturePackageKind::NpakArchive,
                archive_digest: blake3::hash(&bytes).to_hex().to_string(),
                required: enabled,
                source: fallback,
            },
        ];
        assert!(matches!(
            open_compatible_scene_archive(&packages[..1], enabled),
            Err(PackageOpenError::Incompatible { .. })
        ));
        let (index, source) = open_compatible_scene_archive(&packages, enabled).unwrap();
        assert_eq!(index, 2);
        assert_eq!(entry_scene(&source).unwrap(), entry);
        assert!(matches!(
            open_compatible_scene_archive(&packages, astc),
            Err(PackageOpenError::Archive { index: 0, .. })
        ));
    }

    #[test]
    fn project_cook_helpers_return_canonical_three_tier_paths() {
        let project = Path::new("my-game");
        assert_eq!(
            project_cook_dir(project),
            project.join(".nara/derived/cook")
        );
        assert_eq!(
            project_cooked_archive(project),
            project.join(".nara/derived/cook/game.npak")
        );
    }

    #[cfg(all(feature = "runtime", any(unix, windows)))]
    #[test]
    fn snapshot_reader_requires_cook_lock_only_in_canonical_cook_tier() {
        let temp = tempfile::tempdir().unwrap();
        let cook_archive = project_cooked_archive(temp.path());
        std::fs::create_dir_all(cook_archive.parent().unwrap()).unwrap();
        std::fs::write(&cook_archive, b"archive").unwrap();
        // Missing cook.lock inside `.nara/derived/cook` must be rejected.
        let error = with_scene_archive_snapshot(&cook_archive, |_| Ok::<(), std::io::Error>(()))
            .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);

        // Standalone export directory without cook.lock succeeds.
        let export_archive = temp.path().join("dist/host/game.npak");
        std::fs::create_dir_all(export_archive.parent().unwrap()).unwrap();
        std::fs::write(&export_archive, b"archive").unwrap();
        with_scene_archive_snapshot(&export_archive, |dir| {
            assert_eq!(dir, export_archive.parent().unwrap());
            Ok::<(), std::io::Error>(())
        })
        .unwrap();
    }
}

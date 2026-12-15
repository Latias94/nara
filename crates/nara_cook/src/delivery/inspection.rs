//! Directory-only inspection. Segment digests are declarations from the validated
//! manifest. Authenticating payload contents still requires full archive verification.
use nara_asset::cooked::{
    AssetBuildManifest, AssetSegmentDescriptor, NpakArchive, NpakEntry, NpakError, SegmentId,
};
use std::{
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};

#[derive(Debug, thiserror::Error)]
pub enum PackInspectionError {
    #[error("pack inspection cancelled")]
    Cancelled,
    #[error(transparent)]
    Archive(#[from] NpakError),
    #[error("segment {0:?} directory does not match its manifest")]
    ManifestMismatch(SegmentId),
}

fn check(cancel: Option<&AtomicBool>) -> Result<(), PackInspectionError> {
    if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
        Err(PackInspectionError::Cancelled)
    } else {
        Ok(())
    }
}

/// Streams the validated NPAK directory in product order, without requesting product data.
pub fn inspect_pack_metadata(
    archive: &NpakArchive,
    cancel: Option<&AtomicBool>,
    mut sink: impl FnMut(&NpakEntry),
) -> Result<(), PackInspectionError> {
    check(cancel)?;
    for entry in archive.entries() {
        sink(entry);
        check(cancel)?;
    }
    Ok(())
}

/// Checks segment lengths, product identities and kinds, exposing the declared
/// content hash and dependency links alongside every directory entry.
pub fn inspect_manifest_metadata(
    root: &Path,
    manifest: &AssetBuildManifest,
    cancel: Option<&AtomicBool>,
    mut sink: impl FnMut(SegmentId, &AssetSegmentDescriptor, &NpakEntry),
) -> Result<(), PackInspectionError> {
    for (index, descriptor) in std::iter::once(manifest.boot())
        .chain(manifest.segments())
        .enumerate()
    {
        check(cancel)?;
        let segment = SegmentId(index as u32);
        let file = nara_core::vfs::open_regular(&root.join(descriptor.relative_url()))
            .map_err(NpakError::Io)?;
        if file.metadata().map_err(NpakError::Io)?.len() != descriptor.byte_len {
            return Err(PackInspectionError::ManifestMismatch(segment));
        }
        let archive = NpakArchive::from_file(file)?;
        if archive.entries().len() != descriptor.product_count as usize {
            return Err(PackInspectionError::ManifestMismatch(segment));
        }
        for entry in archive.entries() {
            check(cancel)?;
            if !manifest
                .index()
                .get(&entry.reference())
                .is_some_and(|product| product.segment == segment && product.kind == entry.kind)
            {
                return Err(PackInspectionError::ManifestMismatch(segment));
            }
            sink(segment, descriptor, entry);
        }
    }
    check(cancel)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara_asset::cooked::{NpakCompression, NpakEntryKind, NpakInput, encode_npak};

    fn corrupt_pack() -> NpakArchive {
        let ids = [
            "0193f300-657f-7000-8000-000000000101",
            "0193f300-657f-7000-8000-000000000102",
            "0193f300-657f-7000-8000-000000000103",
        ];
        let mut bytes = encode_npak(&ids.map(|id| {
            NpakInput::new(
                id.parse().unwrap(),
                NpakEntryKind::Raw,
                &[42; 4096],
                NpakCompression::Zstd,
            )
        }))
        .unwrap();
        let original = NpakArchive::from_bytes(bytes.clone()).unwrap();
        for entry in original.entries() {
            assert_eq!(entry.compression, NpakCompression::Zstd);
            bytes[entry.offset as usize] = 0;
        }
        NpakArchive::from_bytes(bytes).unwrap()
    }
    #[test]
    fn directory_walk_does_not_decode_payloads() {
        let pack = corrupt_pack();
        assert!(pack.read(pack.entries()[0].id).is_err());
        let mut total = 0;
        inspect_pack_metadata(&pack, None, |entry| total += entry.uncompressed_len).unwrap();
        assert_eq!(total, 3 * 4096);
    }
    #[test]
    fn cancellation_stops_between_entries() {
        let pack = corrupt_pack();
        let flag = AtomicBool::new(false);
        let mut count = 0;
        let result = inspect_pack_metadata(&pack, Some(&flag), |_| {
            count += 1;
            flag.store(true, Ordering::Relaxed);
        });
        assert!(matches!(result, Err(PackInspectionError::Cancelled)));
        assert_eq!(count, 1);
        assert!(matches!(
            inspect_pack_metadata(&pack, Some(&flag), |_| panic!()),
            Err(PackInspectionError::Cancelled)
        ));
    }
}

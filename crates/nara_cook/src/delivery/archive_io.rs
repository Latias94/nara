use std::{
    fs,
    io::{self, Write as _},
    path::Path,
};

use nara_asset::{AssetProductRef, cooked::NpakArchive};
use nara_core::AssetId;

use super::{
    DeliveryError, GAME_ARCHIVE, assets, check_stop,
    freshness::{self, CookReceipt, Verification},
    segments, with_cook_snapshot,
};
use crate::baked_scene::BakeDependencies;

pub fn open_project_archive(project: &Path) -> std::io::Result<std::fs::File> {
    with_cook_snapshot(project, |state| state.open_file(GAME_ARCHIVE))
}

pub fn open_project_archive_interruptible(
    project: &Path,
    stop: impl FnMut() -> bool,
) -> io::Result<std::fs::File> {
    segments::read_snapshot(project, stop, |state| state.open_file(GAME_ARCHIVE))
}

/// Verifies the complete Cook receipt and returns the same open archive for product reads.
pub fn verify_bake_archive(
    project: &Path,
    asset_root: &Path,
) -> Result<NpakArchive, DeliveryError> {
    verify_bake_archive_interruptible(project, asset_root, || false)
}

pub fn verify_bake_archive_interruptible(
    project: &Path,
    asset_root: &Path,
    mut stop: impl FnMut() -> bool,
) -> Result<NpakArchive, DeliveryError> {
    let verified = require_archive(verify_inputs(
        project,
        asset_root,
        Verification::Bake,
        &mut stop,
    )?)?;
    Ok(verified.archive)
}

/// Returns the current delivery archive, its verified size and its receipt's BLAKE3 digest.
/// A project that has yet to publish a Cook generation returns `None`.
pub fn verify_delivery_archive_interruptible(
    project: &Path,
    asset_root: &Path,
    mut stop: impl FnMut() -> bool,
) -> Result<Option<(NpakArchive, u64, String)>, DeliveryError> {
    Ok(
        verify_inputs(project, asset_root, Verification::Delivery, &mut stop)?
            .map(|verified| (verified.archive, verified.size_bytes, verified.blake3)),
    )
}

fn verify_inputs(
    project: &Path,
    asset_root: &Path,
    scope: Verification,
    stop: &mut dyn FnMut() -> bool,
) -> Result<Option<BakeArchive>, DeliveryError> {
    let Some(verified) = open_receipted_archive(project, asset_root, stop)? else {
        return Ok(None);
    };
    verified
        .receipt
        .verify_inputs(project, &verified.archive, scope)
        .map_err(DeliveryError::RecookRequired)?;
    check_stop(stop)?;
    Ok(Some(verified))
}

/// A byte-verified archive and the import observations from the same Cook generation.
pub struct BakeArchive {
    pub(super) archive: NpakArchive,
    pub(super) receipt: CookReceipt,
    pub(super) size_bytes: u64,
    pub(super) blake3: String,
}

impl BakeArchive {
    pub(crate) fn import_context<'a>(
        &'a self,
        meta: &'a nara_asset::AssetMeta,
    ) -> nara_asset::ImportContext<'a> {
        self.receipt.import_context(meta)
    }

    pub fn archive(&self) -> &NpakArchive {
        &self.archive
    }

    /// Verifies and records the inputs of a source whose products were used by the bake.
    pub fn record_dependencies(
        &self,
        index: &crate::source::Inspection,
        id: AssetId,
        bake: &mut BakeDependencies,
    ) -> Result<(), DeliveryError> {
        self.receipt
            .record_bake_dependencies(index, id, &self.archive, bake)
            .map_err(DeliveryError::RecookRequired)
    }
}

pub fn open_bake_archive(
    project: &Path,
    asset_root: &Path,
    mut stop: impl FnMut() -> bool,
) -> Result<BakeArchive, DeliveryError> {
    require_archive(open_receipted_archive(project, asset_root, &mut stop)?)
}

fn require_archive(archive: Option<BakeArchive>) -> Result<BakeArchive, DeliveryError> {
    archive.ok_or_else(|| {
        DeliveryError::RecookRequired(io::Error::new(io::ErrorKind::NotFound, "no Cook archive"))
    })
}

fn open_receipted_archive(
    project: &Path,
    asset_root: &Path,
    stop: &mut dyn FnMut() -> bool,
) -> Result<Option<BakeArchive>, DeliveryError> {
    let (receipt, archive) = match segments::read_snapshot(project, &mut *stop, freshness::open) {
        Ok(files) => files,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) if error.kind() == io::ErrorKind::Interrupted => {
            return Err(DeliveryError::Interrupted);
        }
        Err(error) => return Err(DeliveryError::RecookRequired(error)),
    };
    check_stop(stop)?;
    let (file, receipt, size_bytes, blake3) =
        freshness::verify(project, asset_root, receipt, archive)
            .map_err(DeliveryError::RecookRequired)?;
    check_stop(stop)?;
    let archive = NpakArchive::from_file(file)?;
    // All Bake and delivery readers share this entry point, including readers
    // that only record dependencies for a subset of the sources.
    freshness::check_archive_kinds(&archive).map_err(DeliveryError::RecookRequired)?;
    Ok(Some(BakeArchive {
        archive,
        receipt,
        size_bytes,
        blake3,
    }))
}

pub(super) fn write_archive(
    pack: &assets::Pack,
    entry_scene: Option<AssetProductRef>,
    boot: &[AssetProductRef],
    mut file: &fs::File,
    kind: assets::ArchiveKind,
) -> Result<u64, DeliveryError> {
    pack.write(&mut file, entry_scene, boot, kind)?;
    file.flush()?;
    file.sync_all()?;
    Ok(file.metadata()?.len())
}

// Use a conservative cluster size for removable media and large NTFS volumes.
// Round each file independently, including a directory entry for empty files.
pub(super) fn allocation(bytes: u64) -> u64 {
    aligned(bytes, 64 << 10)
}

fn aligned(bytes: u64, unit: u64) -> u64 {
    bytes.max(1).div_ceil(unit).saturating_mul(unit)
}

#[test]
fn allocation_rounds_each_small_file_before_adding_the_batch() {
    for unit in [4096, 65536] {
        assert_eq!(
            (0..2000).map(|len| aligned(len, unit)).sum::<u64>(),
            2000 * unit
        );
        assert_eq!(aligned(unit, unit), unit);
        assert_eq!(aligned(unit + 1, unit), 2 * unit);
        assert_eq!(aligned(u64::MAX, unit), u64::MAX);
    }
}

// Keep public options independent of the host's filesystem probe.
pub(super) fn check_output_space(
    destination: &Path,
    required_bytes: u64,
    probe: impl FnOnce(&Path) -> io::Result<Option<u64>>,
) -> Result<(), DeliveryError> {
    if let Some(available_bytes) = probe(destination)?
        && available_bytes < required_bytes
    {
        return Err(DeliveryError::InsufficientSpace {
            path: destination.to_owned(),
            required_bytes,
            available_bytes,
        });
    }
    Ok(())
}

pub(super) fn preflight_export(
    destination: &Path,
    packs: u64,
    static_files: u64,
    executable: Option<u64>,
) -> Result<(), DeliveryError> {
    let remaining = packs
        .saturating_add(static_files)
        .saturating_add(executable.map_or(0, allocation));
    preflight(destination, remaining)
}

pub(super) fn preflight(destination: &Path, required_bytes: u64) -> Result<(), DeliveryError> {
    #[cfg(test)]
    if let Some(limit) = SPACE_LIMIT.get() {
        return check_output_space(destination, required_bytes, |_| Ok(Some(limit)));
    }
    check_output_space(destination, required_bytes, nara_core::fs::available_space)
}

#[cfg(test)]
thread_local! { pub(super) static SPACE_LIMIT: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) }; }

#[test]
fn probes_the_requested_volume_and_permits_unknown_capacity() {
    let probe = |path: &Path| {
        Ok(if path == Path::new("cook") {
            Some(1024)
        } else {
            Some(511)
        })
    };
    check_output_space(Path::new("cook"), 1024, probe).unwrap();
    assert!(matches!(
        check_output_space(Path::new("export"), 512, probe),
        Err(DeliveryError::InsufficientSpace {
            available_bytes: 511,
            ..
        })
    ));
    check_output_space(Path::new("unknown"), u64::MAX, |_| Ok(None)).unwrap();
}

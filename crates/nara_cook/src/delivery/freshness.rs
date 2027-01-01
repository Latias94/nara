//! Cook receipt serialization and verification against an open archive.

use std::{
    collections::BTreeMap,
    fs::File,
    io::{self, BufWriter, Read as _, Seek as _, Write as _},
    path::Path,
};

use nara_asset::{
    AssetSourcePath, NpakEntryKind,
    cook::{ContentFingerprint, hash},
    cooked::NpakArchive,
    source::{SourceDirectory, StagedSourceFile},
};
use nara_core::AssetId;
use nara_manifest::ProjectDelivery;
use nara_reflect::CatalogFingerprint;
use serde::{Deserialize, Serialize};

use super::GAME_ARCHIVE;
use crate::{baked_scene::BakeDependencies, source::Inspection};

mod inputs;
pub(super) use inputs::CookInputs;
#[cfg(feature = "baozi-importer")]
pub use inputs::import_bake_model;

pub(super) enum Verification {
    Bake,
    Delivery,
}

type ExternalImporters = BTreeMap<String, crate::external_importer::ExternalImporterFingerprint>;

pub(super) const ARCHIVE_RECEIPT: &str = "game.npak.receipt.json";
const RECEIPT_VERSION: u32 = 1;
const COOK_ABI: &str = "nara.cook.texture-target.v5";
fn cook_abi() -> String {
    #[cfg(feature = "schema-3d")]
    return format!(
        "{COOK_ABI}.biome{}.impostor{}",
        super::assets::biome::SOLVER_VERSION,
        nara_render_data_3d::IMPOSTOR_BAKER_VERSION
    );
    #[cfg(not(feature = "schema-3d"))]
    COOK_ABI.to_owned()
}
const MAX_RECEIPT_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct FileDigest {
    len: u64,
    hash: String,
}

impl From<ContentFingerprint> for FileDigest {
    fn from(content: ContentFingerprint) -> Self {
        Self {
            len: content.len,
            hash: content.hash.to_hex().to_string(),
        }
    }
}

impl FileDigest {
    fn matches(&self, file: &mut File) -> io::Result<bool> {
        if file.metadata()?.len() != self.len {
            return Ok(false);
        }
        let mut hash = hash::Hasher::new();
        let len = io::copy(&mut file.take(self.len.saturating_add(1)), &mut hash)?;
        Ok(len == self.len && hash.finalize().to_hex().as_str() == self.hash)
    }
}

pub(super) fn check_archive_kinds(archive: &NpakArchive) -> io::Result<()> {
    for entry in archive.entries() {
        super::product_validation::ensure_available(entry.kind).map_err(invalid)?;
        let size = usize::try_from(entry.uncompressed_len)
            .map_err(|_| invalid("product length overflow"))?;
        super::product_validation::spec(entry.kind)
            .check_size(size)
            .map_err(invalid)?;
    }
    Ok(())
}

fn primary_kind(archive: &NpakArchive, id: AssetId) -> io::Result<NpakEntryKind> {
    archive
        .entry(id)
        .map(|entry| entry.kind)
        .ok_or_else(|| invalid(format!("missing primary product for '{id}'")))
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CookReceipt {
    preset: Option<String>,
    import_target: String,
    texture_profile: nara_manifest::TextureProfile,
    asset_root: AssetSourcePath,
    #[serde(default)]
    delivery: Option<ProjectDelivery>,
    #[serde(default)]
    compatibility: Option<CookCompatibility>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    external_importers: ExternalImporters,
    inputs: CookInputs,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CookCompatibility {
    abi: String,
    schema_fingerprint: CatalogFingerprint,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ArchiveReceipt {
    version: u32,
    archive: FileDigest,
    cook: CookReceipt,
}

impl CookReceipt {
    pub(super) fn import_context<'a>(
        &'a self,
        meta: &'a nara_asset::AssetMeta,
    ) -> nara_asset::ImportContext<'a> {
        let context = nara_asset::ImportContext::new(meta, &self.import_target)
            .with_texture_profile(self.texture_profile);
        match self.inputs.textures.get(&meta.id()) {
            Some(constraints) => context.with_texture_constraints(constraints),
            None => context,
        }
    }

    pub(super) fn new(
        asset_root: &str,
        delivery: Option<&ProjectDelivery>,
        plan: &super::ExportPlan,
        schema_fingerprint: CatalogFingerprint,
        external_importers: ExternalImporters,
        inputs: CookInputs,
    ) -> io::Result<Self> {
        Ok(Self {
            asset_root: AssetSourcePath::new(asset_root).map_err(io::Error::other)?,
            delivery: delivery.cloned(),
            preset: plan.profile.preset.clone(),
            import_target: plan.import_target.clone(),
            texture_profile: plan.profile.texture_profile.unwrap_or_default(),
            compatibility: Some(CookCompatibility {
                abi: cook_abi(),
                schema_fingerprint,
            }),
            external_importers,
            inputs,
        })
    }

    pub(super) fn estimated_bytes(&self) -> io::Result<u64> {
        // Include space for the version, length and fixed-size digest wrapper.
        struct Count(u64);
        impl io::Write for Count {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.0 = self.0.saturating_add(buf.len() as u64);
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut count = Count(256);
        serde_json::to_writer(&mut count, self)?;
        Ok(count.0)
    }

    pub(super) fn stage(
        self,
        state: &SourceDirectory,
        archive_len: u64,
        archive_hash: hash::Hash,
    ) -> io::Result<StagedSourceFile<'_>> {
        let receipt = ArchiveReceipt {
            version: RECEIPT_VERSION,
            archive: ContentFingerprint {
                len: archive_len,
                hash: archive_hash,
            }
            .into(),
            cook: self,
        };
        let mut staged = state.stage_file(false)?;
        let mut writer = BufWriter::new(staged.file());
        serde_json::to_writer(&mut writer, &receipt)?;
        writer.flush()?;
        drop(writer);
        // Never publish a generation that our bounded verifier cannot read back.
        if staged.file().stream_position()? > MAX_RECEIPT_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::FileTooLarge,
                "Cook receipt exceeds the read limit",
            ));
        }
        staged.file().sync_all()?;
        state.sync_entries()?;
        Ok(staged)
    }

    fn verify_external_importers(
        &self,
        project: &Path,
        manifest: &nara_manifest::ProjectManifest,
    ) -> io::Result<ExternalImporters> {
        let current = match manifest.plugins.get("external_importers") {
            Some(table) => crate::external_importer::fingerprint_manifest_specs(project, table)
                .map_err(|error| {
                    invalid(format!(
                        "external importer configuration or binary changed since Cook ({error})"
                    ))
                })?,
            None => BTreeMap::new(),
        };
        if self.external_importers != current {
            return Err(invalid(
                "external importer configuration or binary changed since Cook",
            ));
        }
        Ok(current)
    }

    pub(super) fn verify_inputs(
        &self,
        project: &Path,
        archive: &NpakArchive,
        scope: Verification,
    ) -> io::Result<()> {
        let manifest = crate::project::read_manifest_config(project).map_err(io::Error::other)?;
        if matches!(scope, Verification::Delivery)
            && (self.delivery.is_none() || self.delivery != manifest.delivery)
        {
            return Err(invalid(
                "the delivery profile changed since Cook or is absent from the receipt",
            ));
        }
        let external_importers = self.verify_external_importers(project, &manifest)?;
        self.inputs.verify(
            project,
            &self.asset_root,
            &(&manifest.paths).into(),
            archive,
            &external_importers,
            &self.import_target,
        )
    }

    pub(super) fn record_bake_dependencies(
        &self,
        index: &Inspection,
        id: AssetId,
        archive: &NpakArchive,
        bake: &mut BakeDependencies,
    ) -> io::Result<()> {
        self.inputs.record_bake_dependencies(
            index,
            id,
            primary_kind(archive, id)?,
            &self.external_importers,
            &self.import_target,
            bake,
        )
    }
}

pub(super) fn open(state: &SourceDirectory) -> io::Result<(File, File)> {
    let archive = state.open_file(GAME_ARCHIVE)?;
    let file = state.open_file(ARCHIVE_RECEIPT).map_err(|error| {
        invalid(format!(
            "could not open the Cook freshness receipt ({error})"
        ))
    })?;
    Ok((file, archive))
}

pub(super) fn verify(
    project: &Path,
    asset_root: &Path,
    mut file: File,
    mut archive: File,
) -> io::Result<(File, CookReceipt, u64, String)> {
    let bytes = nara_core::vfs::read_bounded(&mut file, MAX_RECEIPT_BYTES as usize)?;
    let receipt: ArchiveReceipt = serde_json::from_slice(&bytes)
        .map_err(|error| invalid(format!("invalid Cook freshness receipt ({error})")))?;
    if receipt.version != RECEIPT_VERSION {
        return Err(invalid("unsupported Cook freshness receipt version"));
    }
    let root = &receipt.cook.asset_root;
    let requested_root = relative_asset_root(project, asset_root)?;
    if requested_root != *root {
        return Err(invalid("the asset root changed since Cook"));
    }
    let compatibility = receipt
        .cook
        .compatibility
        .as_ref()
        .ok_or_else(|| invalid("the Cook receipt is missing its ABI and Schema fingerprint"))?;
    if compatibility.abi != cook_abi() {
        return Err(invalid("the Cook ABI changed since Cook"));
    }
    let manifest = crate::project::read_manifest_config(project).map_err(io::Error::other)?;
    let delivery = manifest.delivery.unwrap_or_default();
    let cooked = &receipt.cook;
    let previous_default = cooked
        .delivery
        .as_ref()
        .and_then(|d| d.default_preset.as_deref());
    let plan = super::ExportPlan::resolve(&delivery, cooked.preset.as_deref(), None)
        .map_err(|e| invalid(e.to_string()))?;
    if previous_default != delivery.default_preset.as_deref()
        || plan.profile.preset != cooked.preset
        || plan.import_target != cooked.import_target
        || plan.profile.texture_profile.unwrap_or_default() != cooked.texture_profile
    {
        return Err(invalid(
            "the delivery preset or import target changed since Cook",
        ));
    }
    let schema_fingerprint = super::active_cook_schema_fingerprint(project, &delivery, &plan)
        .map_err(io::Error::other)?;
    if compatibility.schema_fingerprint != schema_fingerprint {
        return Err(invalid("the Cook Schema catalog changed since Cook"));
    }
    if !receipt.archive.matches(&mut archive)? {
        return Err(invalid(
            "game.npak does not match its Cook freshness receipt",
        ));
    }
    archive.rewind()?;
    Ok((
        archive,
        receipt.cook,
        receipt.archive.len,
        receipt.archive.hash,
    ))
}

fn relative_asset_root(project: &Path, asset_root: &Path) -> io::Result<AssetSourcePath> {
    let suffix;
    let relative = if asset_root.is_absolute() {
        suffix = nara_core::vfs::strip_prefix_under(project, asset_root)
            .ok_or_else(|| invalid("the asset root is outside the project"))?;
        suffix.as_path()
    } else {
        asset_root
    };
    let path = relative
        .to_str()
        .ok_or_else(|| invalid("the asset root is not UTF-8"))?;
    #[cfg(windows)]
    let path = path.replace('\\', "/");
    AssetSourcePath::new(path).map_err(|error| invalid(error.to_string()))
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

#[test]
fn oversized_receipt_fails_before_json_parsing() {
    let root = tempfile::tempdir().unwrap();
    let receipt = tempfile::tempfile().unwrap();
    receipt.set_len(MAX_RECEIPT_BYTES + 1).unwrap();
    let result = verify(
        root.path(),
        Path::new("assets"),
        receipt,
        tempfile::tempfile().unwrap(),
    );
    assert!(matches!(result, Err(error) if error.kind() == io::ErrorKind::FileTooLarge));
}

#[cfg(unix)]
#[test]
fn receipt_paths_cannot_alias_nonportable_native_names() {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

    let root = tempfile::tempdir().unwrap();
    for name in [OsStr::from_bytes(b"assets-\xff"), OsStr::new(r"assets\sub")] {
        for path in [Path::new(name).to_owned(), root.path().join(name)] {
            assert_eq!(
                relative_asset_root(root.path(), &path).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
        }
    }
    let valid = root.path().join("assets/sub");
    assert_eq!(
        relative_asset_root(root.path(), &valid).unwrap().as_str(),
        "assets/sub"
    );
}

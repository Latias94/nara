use std::collections::BTreeMap;

use nara_core::vfs::{AssetSource, MemoryAssetSource};

use crate::ImportedProductId;

use super::{
    AssetId, AssetLoadError, AssetProductRef, NpakEntryKind, RuntimeAssetBackend, RuntimeAssetMode,
    RuntimeAssetPayload, RuntimeAssetSource, check_read_kind,
};
use crate::source::{asset_product_path, read_asset};

impl RuntimeAssetSource {
    /// Uses the virtual UUID paths returned by [`crate::source::asset_id_path`].
    pub fn from_memory(mode: RuntimeAssetMode, files: MemoryAssetSource) -> Self {
        Self::from_memory_with_kinds(mode, files, [])
    }

    /// Adds a type index for UUIDs that must be resolved through untyped dependency references.
    /// Bytes use the same virtual paths as [`Self::from_memory`].
    pub fn from_memory_with_kinds(
        mode: RuntimeAssetMode,
        files: MemoryAssetSource,
        kinds: impl IntoIterator<Item = (AssetId, NpakEntryKind)>,
    ) -> Self {
        Self::from_memory_products(
            mode,
            files,
            kinds
                .into_iter()
                .map(|(id, kind)| (AssetProductRef::primary(id), kind)),
        )
    }

    /// Uses [`crate::source::asset_product_path`] for both primary and auxiliary products.
    pub fn from_memory_products(
        mode: RuntimeAssetMode,
        files: MemoryAssetSource,
        kinds: impl IntoIterator<Item = (AssetProductRef, NpakEntryKind)>,
    ) -> Self {
        Self::new(MemoryBackend {
            mode,
            entries: MemoryBackend::index(&files),
            files,
            kinds: kinds.into_iter().collect(),
        })
    }
}

struct MemoryBackend {
    mode: RuntimeAssetMode,
    files: MemoryAssetSource,
    kinds: BTreeMap<AssetProductRef, NpakEntryKind>,
    // UUID-named directories are tracked too, so an overlay only falls back for absent keys.
    entries: BTreeMap<AssetProductRef, bool>,
}

impl MemoryBackend {
    fn index(files: &MemoryAssetSource) -> BTreeMap<AssetProductRef, bool> {
        files
            .list_dir(&nara_core::vfs::VfsPath::ROOT)
            .into_iter()
            .flatten()
            .filter_map(|path| {
                let (source, product) = match path.as_str().split_once('.') {
                    Some((source, product)) => {
                        (source, ImportedProductId::parse_subproduct(product).ok()?)
                    }
                    None => (path.as_str(), ImportedProductId::PRIMARY),
                };
                let id: AssetId = source.parse().ok()?;
                if id.as_uuid().hyphenated().encode_lower(&mut [0; 36]) != source {
                    return None;
                }
                let is_file = files.list_dir(&path).is_err();
                Some((AssetProductRef::new(id, product), is_file))
            })
            .collect()
    }
}

impl RuntimeAssetBackend for MemoryBackend {
    fn mode(&self) -> RuntimeAssetMode {
        self.mode
    }

    fn residency_generation(&self) -> Option<u64> {
        Some(0)
    }

    fn has_product_kind_index(&self) -> bool {
        !self.kinds.is_empty()
    }

    fn read_asset(
        &self,
        id: AssetId,
        expected: Option<NpakEntryKind>,
    ) -> Result<Vec<u8>, AssetLoadError> {
        let reference = AssetProductRef::primary(id);
        check_read_kind(self, id, expected)?;
        let bytes = read_asset(&self.files, id).map_err(|source| {
            if source.kind() == std::io::ErrorKind::NotFound {
                AssetLoadError::NotFound { reference }
            } else {
                AssetLoadError::Read { id, source }
            }
        })?;
        Ok(bytes)
    }

    fn kind(&self, id: AssetId) -> Result<Option<NpakEntryKind>, AssetLoadError> {
        self.product_kind(AssetProductRef::primary(id))
    }

    fn product_kind(
        &self,
        reference: AssetProductRef,
    ) -> Result<Option<NpakEntryKind>, AssetLoadError> {
        Ok(self.kinds.get(&reference).copied())
    }

    fn probe_resident(
        &self,
        reference: AssetProductRef,
        expected: Option<NpakEntryKind>,
    ) -> Result<(), AssetLoadError> {
        if reference.is_primary() {
            check_read_kind(self, reference.source_id(), expected)?;
        } else if let Some(expected) = expected {
            self.validate_product_kind(reference, expected)?;
        }
        match self.entries.get(&reference) {
            Some(true) => Ok(()),
            Some(false) => {
                let source = std::io::ErrorKind::IsADirectory.into();
                Err(if reference.is_primary() {
                    AssetLoadError::Read {
                        id: reference.source_id(),
                        source,
                    }
                } else {
                    AssetLoadError::ReadProduct { reference, source }
                })
            }
            None => Err(AssetLoadError::NotFound { reference }),
        }
    }

    fn read_product(
        &self,
        reference: AssetProductRef,
        expected: Option<NpakEntryKind>,
    ) -> Result<RuntimeAssetPayload, AssetLoadError> {
        if reference.is_primary() {
            let bytes = self.read_asset(reference.source_id(), expected)?;
            return Ok(RuntimeAssetPayload::new(bytes, self.mode));
        }
        if let Some(expected) = expected {
            self.validate_product_kind(reference, expected)?;
        }
        let bytes = self
            .files
            .read_bytes(&asset_product_path(reference))
            .map_err(|source| {
                if source.kind() == std::io::ErrorKind::NotFound {
                    AssetLoadError::NotFound { reference }
                } else {
                    AssetLoadError::ReadProduct { reference, source }
                }
            })?;
        Ok(RuntimeAssetPayload::new(bytes, self.mode))
    }
}

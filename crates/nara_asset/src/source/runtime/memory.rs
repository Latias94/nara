use std::{collections::BTreeMap, io, sync::Arc};

use nara_core::{ReopenableBytes, vfs::MemoryAssetSource};

use crate::ImportedProductId;

use super::{
    AssetId, AssetLoadError, AssetProductRef, NpakEntryKind, ProductSnapshot,
    ProductSnapshotResolution, RuntimeAssetBackend, RuntimeAssetMode, RuntimeAssetPayload,
    RuntimeAssetSource, SharedArcBytes, check_read_kind, next_source_revision, slice_arc_range,
};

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
            entries: MemoryBackend::index(files),
            kinds: kinds.into_iter().collect(),
            revision: next_source_revision(),
        })
    }
}

struct MemoryBackend {
    mode: RuntimeAssetMode,
    kinds: BTreeMap<AssetProductRef, NpakEntryKind>,
    // UUID-named directories are stored as `Err(IsADirectory)` so an overlay only falls back for
    // absent keys while files share immutable `Arc<[u8]>` slices with zero cloning on slice opens.
    entries: BTreeMap<AssetProductRef, Result<Arc<[u8]>, io::ErrorKind>>,
    revision: u64,
}

impl MemoryBackend {
    fn check_kind(
        &self,
        reference: AssetProductRef,
        expected: Option<NpakEntryKind>,
    ) -> Result<(), AssetLoadError> {
        if reference.is_primary() {
            check_read_kind(self, reference.source_id(), expected)?;
        } else if let Some(expected) = expected {
            self.validate_product_kind(reference, expected)?;
        }
        Ok(())
    }

    fn index(
        files: MemoryAssetSource,
    ) -> BTreeMap<AssetProductRef, Result<Arc<[u8]>, io::ErrorKind>> {
        let mut entries = BTreeMap::new();
        for (path, bytes) in files.into_files() {
            // Only root entries participate in lookup. A nested file makes its first
            // component a directory, even if the file itself has a valid product name.
            let (name, directory) = match path.as_str().split_once('/') {
                Some((dir, _)) => (dir, true),
                None => (path.as_str(), false),
            };
            if let Some(reference) = Self::parse_name(name) {
                let entry = if directory {
                    Err(io::ErrorKind::IsADirectory)
                } else {
                    Ok(Arc::from(bytes))
                };
                entries.insert(reference, entry);
            }
        }
        entries
    }

    fn parse_name(name: &str) -> Option<AssetProductRef> {
        let (source, product) = match name.split_once('.') {
            Some((source, product)) => (source, ImportedProductId::parse_subproduct(product).ok()?),
            None => (name, ImportedProductId::PRIMARY),
        };
        let id: AssetId = source.parse().ok()?;
        (id.as_uuid().hyphenated().encode_lower(&mut [0; 36]) == source)
            .then_some(AssetProductRef::new(id, product))
    }
}

impl RuntimeAssetBackend for MemoryBackend {
    fn estimated_read_bytes(&self, product: AssetProductRef) -> Option<u64> {
        Some((self.entries.get(&product)?.as_ref().ok()?.len() as u64).max(1))
    }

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
        self.read_product(AssetProductRef::primary(id), expected)
            .map(|payload| payload.bytes)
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
        self.check_kind(reference, expected)?;
        match self.entries.get(&reference) {
            Some(Ok(_)) => Ok(()),
            Some(Err(kind)) => Err(read_error(reference, (*kind).into())),
            None => Err(AssetLoadError::NotFound { reference }),
        }
    }

    fn read_product(
        &self,
        reference: AssetProductRef,
        expected: Option<NpakEntryKind>,
    ) -> Result<RuntimeAssetPayload, AssetLoadError> {
        self.check_kind(reference, expected)?;
        match self.entries.get(&reference) {
            Some(Ok(bytes)) => Ok(RuntimeAssetPayload::new(bytes.to_vec(), self.mode)),
            Some(Err(kind)) => Err(read_error(reference, (*kind).into())),
            None => Err(AssetLoadError::NotFound { reference }),
        }
    }

    fn read_product_range(
        &self,
        product: AssetProductRef,
        offset: u64,
        len: usize,
    ) -> io::Result<Option<Vec<u8>>> {
        match self.entries.get(&product) {
            Some(Ok(bytes)) => slice_arc_range(bytes, offset, len).map(Some),
            Some(Err(kind)) => Err((*kind).into()),
            None => Err(io::ErrorKind::NotFound.into()),
        }
    }

    fn open_product_slice(
        &self,
        product: AssetProductRef,
    ) -> io::Result<Option<Arc<dyn ReopenableBytes>>> {
        match self.entries.get(&product) {
            Some(Ok(bytes)) => Ok(Some(Arc::new(SharedArcBytes(Arc::clone(bytes))))),
            Some(Err(kind)) => Err((*kind).into()),
            None => Err(io::ErrorKind::NotFound.into()),
        }
    }

    fn product_uncompressed_len(&self, product: AssetProductRef) -> io::Result<Option<u64>> {
        match self.entries.get(&product) {
            Some(Ok(bytes)) => Ok(Some(bytes.len() as u64)),
            Some(Err(kind)) => Err((*kind).into()),
            None => Err(io::ErrorKind::NotFound.into()),
        }
    }

    fn resolve_product_snapshot(
        &self,
        reference: AssetProductRef,
        expected: Option<NpakEntryKind>,
    ) -> Result<ProductSnapshotResolution, AssetLoadError> {
        self.check_kind(reference, expected)?;
        match self.entries.get(&reference) {
            Some(Ok(bytes)) => Ok(ProductSnapshotResolution::Resolved(
                ProductSnapshot::from_shared_bytes(
                    reference,
                    self.mode,
                    self.kinds.get(&reference).copied(),
                    self.revision,
                    Arc::clone(bytes),
                ),
            )),
            Some(Err(kind)) => Err(read_error(reference, (*kind).into())),
            None => Err(AssetLoadError::NotFound { reference }),
        }
    }
}

fn read_error(reference: AssetProductRef, source: std::io::Error) -> AssetLoadError {
    if source.kind() == std::io::ErrorKind::NotFound {
        AssetLoadError::NotFound { reference }
    } else if reference.is_primary() {
        AssetLoadError::Read {
            id: reference.source_id(),
            source,
        }
    } else {
        AssetLoadError::ReadProduct { reference, source }
    }
}

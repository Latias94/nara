use std::io;

use nara_core::ReopenableBytes;

use super::{
    Arc, AssetId, AssetLoadError, AssetPath, AssetProductRef, NpakEntryKind, ProductSnapshot,
    ProductSnapshotResolution, RuntimeAssetBackend, RuntimeAssetMode, RuntimeAssetPayload,
    RuntimeAssetSource, check_resident_kind, next_source_revision,
};

impl RuntimeAssetSource {
    #[cfg(all(feature = "cooked-portable", any(unix, windows)))]
    pub fn from_npak(path: impl AsRef<std::path::Path>) -> Result<Self, AssetLoadError> {
        let archive = crate::cooked::NpakArchive::open(path)?;
        Ok(Self::from_npak_archive(Arc::new(archive)))
    }

    /// Mounts an immutable cooked archive already loaded into memory.
    #[cfg(feature = "cooked-portable")]
    pub fn from_npak_bytes(bytes: impl Into<Arc<[u8]>>) -> Result<Self, AssetLoadError> {
        let archive = crate::cooked::NpakArchive::from_bytes(bytes)?;
        Ok(Self::from_npak_archive(Arc::new(archive)))
    }
    #[cfg(feature = "cooked-portable")]
    pub fn from_npak_archive(archive: Arc<crate::cooked::NpakArchive>) -> Self {
        Self::new(ArchiveBackend(archive, next_source_revision()))
    }
}

struct ArchiveBackend(Arc<crate::cooked::NpakArchive>, u64);

impl RuntimeAssetBackend for ArchiveBackend {
    fn estimated_read_bytes(&self, product: AssetProductRef) -> Option<u64> {
        self.0
            .product_byte_len(product)
            .map(|(bytes, _)| bytes.max(1))
    }

    fn mode(&self) -> RuntimeAssetMode {
        RuntimeAssetMode::Cooked
    }

    fn residency_generation(&self) -> Option<u64> {
        Some(0)
    }

    fn resolve_path(&self, path: &AssetPath) -> Option<AssetId> {
        self.0.resolve_path_str(path.as_str())
    }

    fn supports_path_lookup(&self) -> bool {
        self.0.has_path_index()
    }

    fn has_product_kind_index(&self) -> bool {
        true
    }

    fn read_asset(
        &self,
        id: AssetId,
        kind: Option<NpakEntryKind>,
    ) -> Result<Vec<u8>, AssetLoadError> {
        self.read_product(AssetProductRef::primary(id), kind)
            .map(|payload| payload.bytes)
    }

    fn kind(&self, id: AssetId) -> Result<Option<NpakEntryKind>, AssetLoadError> {
        self.product_kind(AssetProductRef::primary(id))
    }

    fn product_kind(
        &self,
        reference: AssetProductRef,
    ) -> Result<Option<NpakEntryKind>, AssetLoadError> {
        Ok(self.0.entry_product(reference).map(|entry| entry.kind))
    }

    fn probe_resident(
        &self,
        reference: AssetProductRef,
        expected: Option<NpakEntryKind>,
    ) -> Result<(), AssetLoadError> {
        let entry = self
            .0
            .entry_product(reference)
            .ok_or(AssetLoadError::NotFound { reference })?;
        check_resident_kind(reference, expected, entry.kind)
    }

    fn read_product(
        &self,
        reference: AssetProductRef,
        expected: Option<NpakEntryKind>,
    ) -> Result<RuntimeAssetPayload, AssetLoadError> {
        let result = match expected {
            Some(kind) => self.0.read_product_kind(reference, kind),
            None => self.0.read_product(reference),
        };
        let bytes = result.map_err(|error| match error {
            crate::cooked::NpakError::NotFound(reference) => AssetLoadError::NotFound { reference },
            error => error.into(),
        })?;
        Ok(RuntimeAssetPayload::new(bytes, self.mode()))
    }

    fn read_product_range(
        &self,
        product: AssetProductRef,
        offset: u64,
        len: usize,
    ) -> io::Result<Option<Vec<u8>>> {
        self.0.read_product_range(product, offset, len)
    }

    fn open_product_slice(
        &self,
        product: AssetProductRef,
    ) -> io::Result<Option<Arc<dyn ReopenableBytes>>> {
        self.0.open_product_slice(product)
    }

    fn product_uncompressed_len(&self, product: AssetProductRef) -> io::Result<Option<u64>> {
        match self.0.product_byte_len(product) {
            Some((len, crate::cooked::NpakCompression::None)) => Ok(Some(len)),
            Some(_) => Ok(None),
            None => Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("NPAK does not contain product '{product}'"),
            )),
        }
    }

    fn resolve_product_snapshot(
        &self,
        reference: AssetProductRef,
        expected: Option<NpakEntryKind>,
    ) -> Result<ProductSnapshotResolution, AssetLoadError> {
        let entry = self
            .0
            .entry_product(reference)
            .ok_or(AssetLoadError::NotFound { reference })?;
        check_resident_kind(reference, expected, entry.kind)?;
        if entry.compression != crate::cooked::NpakCompression::None {
            return Ok(ProductSnapshotResolution::WholeReadRequired);
        }
        let Some(positional) = self.0.open_product_positional(reference)? else {
            return Ok(ProductSnapshotResolution::WholeReadRequired);
        };
        let Some(reopenable) = self.0.open_product_slice(reference)? else {
            return Ok(ProductSnapshotResolution::WholeReadRequired);
        };
        Ok(ProductSnapshotResolution::Resolved(
            ProductSnapshot::from_positional_and_reopenable(
                reference,
                RuntimeAssetMode::Cooked,
                Some(entry.kind),
                self.1,
                positional,
                reopenable,
            ),
        ))
    }
}

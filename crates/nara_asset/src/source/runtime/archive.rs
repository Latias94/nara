use super::{
    Arc, AssetId, AssetLoadError, AssetPath, AssetProductRef, NpakEntryKind, RuntimeAssetBackend,
    RuntimeAssetMode, RuntimeAssetPayload, RuntimeAssetSource, check_resident_kind,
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
        Self::new(ArchiveBackend(archive))
    }
}

struct ArchiveBackend(Arc<crate::cooked::NpakArchive>);

impl RuntimeAssetBackend for ArchiveBackend {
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
}

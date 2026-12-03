use std::collections::BTreeMap;

use nara_core::AssetId;

use super::{
    RuntimeAssetBackend, RuntimeAssetMode, RuntimeAssetPayload, RuntimeAssetSource,
    check_read_kind, validate_kind, validate_product_kind,
};
use crate::{AssetError, AssetLoadError, AssetPath, AssetProductRef, NpakEntryKind};

impl RuntimeAssetSource {
    /// Replaces exact products with cooked bytes and preserves this source's mode, paths, and
    /// metadata. The optional fallback serves products reported absent by the primary source.
    pub fn with_product_overrides(
        self,
        overrides: impl IntoIterator<Item = (AssetProductRef, NpakEntryKind, Vec<u8>)>,
        fallback: Option<Self>,
    ) -> Self {
        let overrides: BTreeMap<_, _> = overrides
            .into_iter()
            .map(|(reference, kind, bytes)| (reference, (kind, bytes)))
            .collect();
        #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
        let (import_project, product_overrides) = {
            let mut references = self.product_overrides.clone();
            std::sync::Arc::make_mut(&mut references).extend(overrides.keys().copied());
            (self.import_project.clone(), references)
        };
        Self {
            backend: std::sync::Arc::new(ProductOverlay {
                primary: self,
                overrides,
                fallback,
            }),
            #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
            import_project,
            #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
            product_overrides,
        }
    }
}

struct ProductOverlay {
    primary: RuntimeAssetSource,
    overrides: BTreeMap<AssetProductRef, (NpakEntryKind, Vec<u8>)>,
    fallback: Option<RuntimeAssetSource>,
}

impl ProductOverlay {
    fn source_for_kind(
        &self,
        reference: AssetProductRef,
    ) -> Result<&dyn RuntimeAssetBackend, AssetLoadError> {
        let primary = self.primary.backend();
        if let Some(fallback) = &self.fallback {
            match primary.product_kind(reference) {
                Ok(Some(_)) => return Ok(primary),
                Err(AssetLoadError::NotFound { reference: missing }) if missing == reference => {
                    return Ok(fallback.backend());
                }
                Err(error) => return Err(error),
                Ok(None) => {}
            }
            match primary.read_product(reference, None) {
                Err(AssetLoadError::NotFound { reference: missing }) if missing == reference => {
                    return Ok(fallback.backend());
                }
                Err(error) => return Err(error),
                Ok(_) => {}
            }
        }
        Ok(primary)
    }
}

impl RuntimeAssetBackend for ProductOverlay {
    fn mode(&self) -> RuntimeAssetMode {
        self.primary.backend().mode()
    }

    fn read_asset(
        &self,
        id: AssetId,
        expected: Option<NpakEntryKind>,
    ) -> Result<Vec<u8>, AssetLoadError> {
        self.read_product(AssetProductRef::primary(id), expected)
            .map(|payload| payload.bytes)
    }

    fn read_product(
        &self,
        reference: AssetProductRef,
        expected: Option<NpakEntryKind>,
    ) -> Result<RuntimeAssetPayload, AssetLoadError> {
        if let Some((_, bytes)) = self.overrides.get(&reference) {
            if reference.is_primary() {
                check_read_kind(self, reference.source_id(), expected)?;
            } else if let Some(expected) = expected {
                self.validate_product_kind(reference, expected)?;
            }
            return Ok(RuntimeAssetPayload::new(
                bytes.clone(),
                RuntimeAssetMode::Cooked,
            ));
        }
        match self.primary.backend().read_product(reference, expected) {
            Err(AssetLoadError::NotFound { reference: missing }) if missing == reference => self
                .fallback
                .as_ref()
                .map_or(Err(AssetLoadError::NotFound { reference }), |fallback| {
                    fallback.backend().read_product(reference, expected)
                }),
            result => result,
        }
    }

    fn kind(&self, id: AssetId) -> Result<Option<NpakEntryKind>, AssetLoadError> {
        let reference = AssetProductRef::primary(id);
        match self.overrides.get(&reference) {
            Some((kind, _)) => Ok(Some(*kind)),
            None => self.source_for_kind(reference)?.kind(id),
        }
    }

    fn product_kind(
        &self,
        reference: AssetProductRef,
    ) -> Result<Option<NpakEntryKind>, AssetLoadError> {
        match self.overrides.get(&reference) {
            Some((kind, _)) => Ok(Some(*kind)),
            None => self.source_for_kind(reference)?.product_kind(reference),
        }
    }

    fn validate_kind(&self, id: AssetId, expected: NpakEntryKind) -> Result<(), AssetError> {
        let reference = AssetProductRef::primary(id);
        match self.overrides.get(&reference) {
            Some((kind, _)) => validate_kind(id, expected, Some(*kind)),
            None => self
                .source_for_kind(reference)
                .map_err(|error| error.into_kind_request(reference))?
                .validate_kind(id, expected),
        }
    }

    fn validate_product_kind(
        &self,
        reference: AssetProductRef,
        expected: NpakEntryKind,
    ) -> Result<(), AssetError> {
        match self.overrides.get(&reference) {
            Some((kind, _)) if reference.is_primary() => {
                validate_kind(reference.source_id(), expected, Some(*kind))
            }
            Some((kind, _)) => validate_product_kind(reference, expected, Some(*kind)),
            None => self
                .source_for_kind(reference)
                .map_err(|error| error.into_kind_request(reference))?
                .validate_product_kind(reference, expected),
        }
    }

    fn resolve_path(&self, path: &AssetPath) -> Option<AssetId> {
        self.primary.backend().resolve_path(path)
    }

    #[cfg(feature = "authoring")]
    fn meta(&self, id: AssetId) -> Option<crate::AssetMeta> {
        self.primary.backend().meta(id)
    }
}

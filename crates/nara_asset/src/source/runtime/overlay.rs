use std::{collections::BTreeMap, sync::Arc};

use nara_core::AssetId;

use super::{
    AssetLeaseRegistry, GpuStagingLease, RuntimeAssetBackend, RuntimeAssetMode,
    RuntimeAssetPayload, RuntimeAssetSource, check_read_kind, validate_kind, validate_product_kind,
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
            match primary.probe_resident(reference, None) {
                Err(AssetLoadError::NotFound { reference: missing }) if missing == reference => {
                    return Ok(fallback.backend());
                }
                Err(error) => return Err(error),
                Ok(_) => {}
            }
        }
        Ok(primary)
    }

    fn read<T>(
        &self,
        reference: AssetProductRef,
        expected: Option<NpakEntryKind>,
        overridden: impl FnOnce(&[u8]) -> T,
        read: impl Fn(&dyn RuntimeAssetBackend) -> Result<T, AssetLoadError>,
    ) -> Result<T, AssetLoadError> {
        if let Some((_, bytes)) = self.overrides.get(&reference) {
            if reference.is_primary() {
                check_read_kind(self, reference.source_id(), expected)?;
            } else if let Some(expected) = expected {
                self.validate_product_kind(reference, expected)?;
            }
            return Ok(overridden(bytes));
        }
        match read(self.primary.backend()) {
            Err(AssetLoadError::NotFound { reference: missing }) if missing == reference => self
                .fallback
                .as_ref()
                .map_or(Err(AssetLoadError::NotFound { reference }), |fallback| {
                    read(fallback.backend())
                }),
            result => result,
        }
    }
}

impl RuntimeAssetBackend for ProductOverlay {
    fn mode(&self) -> RuntimeAssetMode {
        self.primary.backend().mode()
    }

    fn attach_lease_registry(&self, leases: &Arc<AssetLeaseRegistry>) {
        self.primary.backend().attach_lease_registry(leases);
        if let Some(fallback) = &self.fallback {
            fallback.backend().attach_lease_registry(leases);
        }
    }

    fn reserve_gpu_staging(&self, bytes: usize) -> Result<Option<GpuStagingLease>, AssetLoadError> {
        match (self.primary.reserve_gpu_staging(bytes)?, &self.fallback) {
            (None, Some(fallback)) => fallback.reserve_gpu_staging(bytes),
            (lease, _) => Ok(lease),
        }
    }

    fn has_verified_product_kinds(&self) -> bool {
        self.primary.backend().has_verified_product_kinds()
            || self
                .fallback
                .as_ref()
                .is_some_and(|fallback| fallback.backend().has_verified_product_kinds())
    }

    fn has_product_kind_index(&self) -> bool {
        self.primary.backend().has_product_kind_index()
            && self
                .fallback
                .as_ref()
                .is_none_or(|fallback| fallback.backend().has_product_kind_index())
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
        self.read(reference, expected, cooked_payload, |backend| {
            backend.read_product(reference, expected)
        })
    }

    fn read_resident(
        &self,
        reference: AssetProductRef,
        expected: Option<NpakEntryKind>,
    ) -> Result<RuntimeAssetPayload, AssetLoadError> {
        self.read(reference, expected, cooked_payload, |backend| {
            backend.read_resident(reference, expected)
        })
    }

    fn probe_resident(
        &self,
        reference: AssetProductRef,
        expected: Option<NpakEntryKind>,
    ) -> Result<(), AssetLoadError> {
        self.read(
            reference,
            expected,
            |_| (),
            |backend| backend.probe_resident(reference, expected),
        )
    }

    #[cfg(feature = "cooked")]
    fn request<'a>(
        &'a self,
        reference: AssetProductRef,
        cancel: &'a super::SegmentCancellation,
    ) -> super::RuntimeAssetRequest<'a> {
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(super::SegmentError::Cancelled.into());
            }
            if self.overrides.contains_key(&reference) {
                return Ok(());
            }
            match self.primary.request_product(reference, cancel).await {
                Err(AssetLoadError::NotFound { reference: missing }) if missing == reference => {
                    let fallback = self
                        .fallback
                        .as_ref()
                        .ok_or(AssetLoadError::NotFound { reference })?;
                    fallback.request_product(reference, cancel).await
                }
                result => result,
            }
        })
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

    fn supports_path_lookup(&self) -> bool {
        self.primary.backend().supports_path_lookup()
    }

    #[cfg(feature = "authoring")]
    fn meta(&self, id: AssetId) -> Option<crate::AssetMeta> {
        self.primary.backend().meta(id)
    }
}

fn cooked_payload(bytes: &[u8]) -> RuntimeAssetPayload {
    RuntimeAssetPayload::new(bytes.to_vec(), RuntimeAssetMode::Cooked)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    struct Backend {
        calls: Arc<Mutex<Vec<(&'static str, bool)>>>,
        name: &'static str,
        uncached: AssetProductRef,
    }

    impl RuntimeAssetBackend for Backend {
        fn mode(&self) -> RuntimeAssetMode {
            RuntimeAssetMode::Cooked
        }

        fn read_asset(
            &self,
            id: AssetId,
            kind: Option<NpakEntryKind>,
        ) -> Result<Vec<u8>, AssetLoadError> {
            self.read_product(AssetProductRef::primary(id), kind)
                .map(|payload| payload.bytes)
        }

        fn read_product(
            &self,
            _: AssetProductRef,
            _: Option<NpakEntryKind>,
        ) -> Result<RuntimeAssetPayload, AssetLoadError> {
            self.calls.lock().unwrap().push((self.name, false));
            Ok(RuntimeAssetPayload::new(b"ordinary".to_vec(), self.mode()))
        }

        fn read_resident(
            &self,
            reference: AssetProductRef,
            _: Option<NpakEntryKind>,
        ) -> Result<RuntimeAssetPayload, AssetLoadError> {
            self.calls.lock().unwrap().push((self.name, true));
            if self.name == "fallback" {
                Ok(RuntimeAssetPayload::new(b"resident".to_vec(), self.mode()))
            } else if reference == self.uncached {
                Err(AssetLoadError::NotResident { reference })
            } else {
                Err(AssetLoadError::NotFound { reference })
            }
        }
    }

    #[test]
    fn overlay_forwards_resident_reads_and_falls_back_only_for_missing_keys() {
        let [overridden, absent, uncached] = [
            "0193a100-1111-7000-8000-000000000001",
            "0193a100-1111-7000-8000-000000000002",
            "0193a100-1111-7000-8000-000000000003",
        ]
        .map(|id| AssetProductRef::primary(id.parse().unwrap()));
        let calls = Arc::new(Mutex::new(Vec::new()));
        let source = |name| {
            RuntimeAssetSource::new(Backend {
                calls: calls.clone(),
                name,
                uncached,
            })
        };
        let overlay = source("primary").with_product_overrides(
            [(overridden, NpakEntryKind::Raw, b"override".to_vec())],
            Some(source("fallback")),
        );
        let backend = overlay.backend();
        assert_eq!(
            backend
                .read_resident(overridden, Some(NpakEntryKind::Raw))
                .unwrap()
                .bytes,
            b"override"
        );
        assert_eq!(
            backend.read_resident(absent, None).unwrap().bytes,
            b"resident"
        );
        assert!(
            matches!(backend.read_resident(uncached, None), Err(AssetLoadError::NotResident { reference }) if reference == uncached)
        );
        assert_eq!(
            backend.read_product(absent, None).unwrap().bytes,
            b"ordinary"
        );
        assert_eq!(
            *calls.lock().unwrap(),
            [
                ("primary", true),
                ("fallback", true),
                ("primary", true),
                ("primary", false)
            ]
        );
    }
}

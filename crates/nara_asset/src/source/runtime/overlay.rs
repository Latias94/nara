use std::{collections::BTreeMap, sync::Arc};

use nara_core::AssetId;

use super::{
    AssetLeaseRegistry, GpuStagingLease, RuntimeAssetBackend, RuntimeAssetMode,
    RuntimeAssetPayload, RuntimeAssetSource, check_read_kind, validate_kind, validate_product_kind,
};
use crate::{
    AssetError, AssetLoadError, AssetPath, AssetProductRef, AssetResidency, NpakEntryKind,
};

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
            residency: Arc::default(),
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
            match self.primary.residency(reference, None) {
                AssetResidency::Missing(missing) if missing == reference => {
                    return Ok(fallback.backend());
                }
                AssetResidency::Unknown | AssetResidency::Resident => {}
                other => other.into_result(reference)?,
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

    #[cfg(feature = "cooked-portable")]
    fn segment_id(&self, reference: AssetProductRef) -> Option<crate::cooked::SegmentId> {
        if self.overrides.contains_key(&reference) {
            return None;
        }
        self.source_for_kind(reference).ok()?.segment_id(reference)
    }

    fn residency_generation(&self) -> Option<u64> {
        let primary = self.primary.backend().residency_generation()?;
        match &self.fallback {
            Some(fallback) => {
                Some(primary.wrapping_add(fallback.backend().residency_generation()?))
            }
            None => Some(primary),
        }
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
            |backend| {
                backend
                    .residency(reference, expected)
                    .into_result(reference)
            },
        )
    }

    #[cfg(feature = "cooked-portable")]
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

    #[cfg(all(feature = "authoring", not(target_family = "wasm")))]
    fn meta(&self, id: AssetId) -> Option<crate::AssetMeta> {
        self.primary.backend().meta(id)
    }
}

fn cooked_payload(bytes: &[u8]) -> RuntimeAssetPayload {
    RuntimeAssetPayload::new(bytes.to_vec(), RuntimeAssetMode::Cooked)
}

#[cfg(feature = "cooked-portable")]
mod distribution {
    use super::*;
    use crate::{
        OverlayAssetBackend, OverlayLayer, RuntimeAssetRequest, SegmentCancellation, SegmentError,
        cooked::{DistributionError, DistributionRootV1, PatchMode, PatchPolicy, TombstoneSet},
    };

    impl OverlayAssetBackend {
        pub fn new(base: RuntimeAssetSource, base_build_id: [u8; 32]) -> Self {
            Self {
                base_build_id,
                base,
                patches: Vec::new(),
            }
        }

        /// The caller verifies the patch manifest and its source before mounting.
        pub fn mount_patch(
            &mut self,
            source: RuntimeAssetSource,
            root: DistributionRootV1,
        ) -> Result<(), DistributionError> {
            root.validate()?;
            root.verify_parent(self.base_build_id)?;
            let policy = root
                .patch_policy
                .ok_or(DistributionError::Invalid("missing patch policy"))?;
            self.mount_layer(source, policy, root.tombstones);
            Ok(())
        }

        /// Mounts a trusted in-memory layer. Later mounts win ties.
        pub fn mount_layer(
            &mut self,
            source: RuntimeAssetSource,
            policy: PatchPolicy,
            tombstones: TombstoneSet,
        ) {
            let index = self
                .patches
                .partition_point(|p| p.policy.priority > policy.priority);
            self.patches.insert(
                index,
                OverlayLayer {
                    source,
                    policy,
                    tombstones,
                },
            );
        }

        fn layers(&self) -> impl Iterator<Item = (&RuntimeAssetSource, Option<&TombstoneSet>)> {
            let snapshot = self
                .patches
                .iter()
                .position(|layer| layer.policy.mode == PatchMode::FullSnapshot);
            let visible = snapshot.map_or(self.patches.len(), |index| index + 1);
            self.patches[..visible]
                .iter()
                .map(|layer| (&layer.source, Some(&layer.tombstones)))
                .chain(snapshot.is_none().then_some((&self.base, None)))
        }

        fn candidates(&self, key: AssetProductRef) -> impl Iterator<Item = &RuntimeAssetSource> {
            self.layers()
                .take_while(move |(_, deleted)| !deleted.is_some_and(|set| set.contains(&key)))
                .map(|(source, _)| source)
        }

        fn lookup<T>(
            &self,
            reference: AssetProductRef,
            read: impl Fn(&dyn RuntimeAssetBackend) -> Result<T, AssetLoadError>,
        ) -> Result<T, AssetLoadError> {
            for source in self.candidates(reference) {
                match read(source.backend()) {
                    Err(AssetLoadError::NotFound { reference: key }) if key == reference => {}
                    result => return result,
                }
            }
            Err(AssetLoadError::NotFound { reference })
        }
    }

    impl RuntimeAssetBackend for OverlayAssetBackend {
        fn mode(&self) -> RuntimeAssetMode {
            self.base.backend().mode()
        }

        fn segment_id(&self, reference: AssetProductRef) -> Option<crate::cooked::SegmentId> {
            self.lookup(reference, |backend| {
                if let AssetResidency::Missing(key) = backend.residency(reference, None) {
                    return Err(AssetLoadError::NotFound { reference: key });
                }
                Ok(backend.segment_id(reference))
            })
            .ok()
            .flatten()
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
            self.lookup(reference, |backend| {
                backend.read_product(reference, expected)
            })
        }

        fn read_resident(
            &self,
            reference: AssetProductRef,
            expected: Option<NpakEntryKind>,
        ) -> Result<RuntimeAssetPayload, AssetLoadError> {
            self.lookup(reference, |backend| {
                backend.read_resident(reference, expected)
            })
        }

        fn probe_resident(
            &self,
            reference: AssetProductRef,
            expected: Option<NpakEntryKind>,
        ) -> Result<(), AssetLoadError> {
            self.lookup(reference, |backend| {
                backend
                    .residency(reference, expected)
                    .into_result(reference)
            })
        }

        fn request<'a>(
            &'a self,
            reference: AssetProductRef,
            cancel: &'a SegmentCancellation,
        ) -> RuntimeAssetRequest<'a> {
            Box::pin(async move {
                for source in self.candidates(reference) {
                    if cancel.is_cancelled() {
                        return Err(SegmentError::Cancelled.into());
                    }
                    match source.request_product(reference, cancel).await {
                        Err(AssetLoadError::NotFound { reference: key }) if key == reference => {}
                        result => return result,
                    }
                }
                Err(AssetLoadError::NotFound { reference })
            })
        }

        fn resolve_path(&self, path: &AssetPath) -> Option<AssetId> {
            let (index, id) = self
                .layers()
                .enumerate()
                .find_map(|(index, (source, _))| source.resolve_path(path).map(|id| (index, id)))?;
            // A pathless higher layer can replace or delete the indexed primary.
            let key = AssetProductRef::primary(id);
            for (source, deleted) in self.layers().take(index + 1) {
                if deleted.is_some_and(|set| set.contains(&key)) {
                    return None;
                }
                if matches!(
                    source.residency(key, None),
                    AssetResidency::Resident | AssetResidency::Cold(_)
                ) {
                    break;
                }
            }
            Some(id)
        }

        fn supports_path_lookup(&self) -> bool {
            self.layers()
                .any(|(source, _)| source.supports_path_lookup())
        }

        fn kind(&self, id: AssetId) -> Result<Option<NpakEntryKind>, AssetLoadError> {
            self.product_kind(AssetProductRef::primary(id))
        }

        fn product_kind(
            &self,
            reference: AssetProductRef,
        ) -> Result<Option<NpakEntryKind>, AssetLoadError> {
            self.lookup(reference, |backend| {
                let kind = backend.product_kind(reference)?;
                if kind.is_none()
                    && (backend.has_product_kind_index()
                        || matches!(
                            backend.residency(reference, None),
                            AssetResidency::Missing(k) if k == reference
                        ))
                {
                    return Err(AssetLoadError::NotFound { reference });
                }
                Ok(kind)
            })
        }

        fn has_product_kind_index(&self) -> bool {
            self.layers()
                .all(|(source, _)| source.backend().has_product_kind_index())
        }

        fn has_verified_product_kinds(&self) -> bool {
            self.layers()
                .any(|(source, _)| source.backend().has_verified_product_kinds())
        }

        fn attach_lease_registry(&self, leases: &Arc<AssetLeaseRegistry>) {
            for (source, _) in self.layers() {
                source.backend().attach_lease_registry(leases);
            }
        }

        fn reserve_gpu_staging(
            &self,
            bytes: usize,
        ) -> Result<Option<GpuStagingLease>, AssetLoadError> {
            for (source, _) in self.layers() {
                if let Some(lease) = source.reserve_gpu_staging(bytes)? {
                    return Ok(Some(lease));
                }
            }
            Ok(None)
        }
    }
}

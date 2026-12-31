use std::{collections::BTreeMap, io, sync::Arc};

use nara_core::{AssetId, ReopenableBytes};

use super::{
    AssetLeaseRegistry, GpuStagingLease, ProductSnapshot, ProductSnapshotResolution,
    RuntimeAssetBackend, RuntimeAssetMode, RuntimeAssetPayload, RuntimeAssetSource, SharedArcBytes,
    check_read_kind, next_source_revision, slice_arc_range, validate_kind, validate_product_kind,
};
use crate::{
    AssetError, AssetLoadError, AssetPath, AssetProductRef, AssetResidency, AssetResidencyPolicy,
    AssetResidencyStats, NpakEntryKind,
};

fn merge_residency_stats(
    lhs: Option<AssetResidencyStats>,
    rhs: Option<AssetResidencyStats>,
) -> Option<AssetResidencyStats> {
    match (lhs, rhs) {
        (Some(a), Some(b)) => Some(AssetResidencyStats {
            resident_count: a.resident_count.saturating_add(b.resident_count),
            resident_bytes: a.resident_bytes.saturating_add(b.resident_bytes),
            peak_resident_bytes: a.peak_resident_bytes.saturating_add(b.peak_resident_bytes),
            pinned_count: a.pinned_count.saturating_add(b.pinned_count),
            evicted_count: a.evicted_count.saturating_add(b.evicted_count),
            evicted_bytes: a.evicted_bytes.saturating_add(b.evicted_bytes),
        }),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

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
            .map(|(reference, kind, bytes)| (reference, (kind, Arc::<[u8]>::from(bytes))))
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
                override_revision: next_source_revision(),
                fallback,
            }),
            residency: Arc::default(),
            source_revision: next_source_revision(),
            #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
            import_project,
            #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
            product_overrides,
        }
    }
}

struct ProductOverlay {
    primary: RuntimeAssetSource,
    overrides: BTreeMap<AssetProductRef, (NpakEntryKind, Arc<[u8]>)>,
    override_revision: u64,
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
    fn import_kind(&self, reference: AssetProductRef) -> Option<Option<NpakEntryKind>> {
        if self.overrides.contains_key(&reference) {
            return None;
        }
        let primary = self.primary.backend();
        if let Some(kind) = primary.import_kind(reference) {
            return Some(kind);
        }
        let fallback = self.fallback.as_ref()?.backend().import_kind(reference)?;
        match primary.product_kind(reference) {
            Ok(Some(_)) => None,
            Err(AssetLoadError::NotFound { reference: key }) if key == reference => Some(fallback),
            Ok(None) => Some(None),
            Err(_) => None,
        }
    }

    fn estimated_read_bytes(&self, product: AssetProductRef) -> Option<u64> {
        if let Some((_, bytes)) = self.overrides.get(&product) {
            return Some((bytes.len() as u64).max(1));
        }
        if self.primary.backend().import_kind(product).is_some() {
            return None;
        }
        self.source_for_kind(product)
            .ok()?
            .estimated_read_bytes(product)
    }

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

    fn attach_memory_ledger(&self, ledger: &nara_core::MemoryLedger) {
        self.primary.backend().attach_memory_ledger(ledger);
        if let Some(fallback) = &self.fallback {
            fallback.backend().attach_memory_ledger(ledger);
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

    fn read_product_range(
        &self,
        product: AssetProductRef,
        offset: u64,
        len: usize,
    ) -> io::Result<Option<Vec<u8>>> {
        if let Some((_, bytes)) = self.overrides.get(&product) {
            return slice_arc_range(bytes, offset, len).map(Some);
        }
        match self
            .primary
            .backend()
            .read_product_range(product, offset, len)
        {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                self.fallback.as_ref().map_or(Err(error), |fallback| {
                    fallback.backend().read_product_range(product, offset, len)
                })
            }
            Ok(None)
                if self.fallback.is_some()
                    && matches!(
                        self.primary.residency(product, None),
                        AssetResidency::Missing(missing) if missing == product
                    ) =>
            {
                self.fallback
                    .as_ref()
                    .expect("checked fallback")
                    .backend()
                    .read_product_range(product, offset, len)
            }
            result => result,
        }
    }

    fn open_product_slice(
        &self,
        product: AssetProductRef,
    ) -> io::Result<Option<Arc<dyn ReopenableBytes>>> {
        if let Some((_, bytes)) = self.overrides.get(&product) {
            return Ok(Some(Arc::new(SharedArcBytes(Arc::clone(bytes)))));
        }
        match self.primary.backend().open_product_slice(product) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                self.fallback.as_ref().map_or(Err(error), |fallback| {
                    fallback.backend().open_product_slice(product)
                })
            }
            Ok(None)
                if self.fallback.is_some()
                    && matches!(
                        self.primary.residency(product, None),
                        AssetResidency::Missing(missing) if missing == product
                    ) =>
            {
                self.fallback
                    .as_ref()
                    .expect("checked fallback")
                    .backend()
                    .open_product_slice(product)
            }
            result => result,
        }
    }

    fn product_uncompressed_len(&self, product: AssetProductRef) -> io::Result<Option<u64>> {
        if let Some((_, bytes)) = self.overrides.get(&product) {
            return Ok(Some(bytes.len() as u64));
        }
        match self.primary.backend().product_uncompressed_len(product) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                self.fallback.as_ref().map_or(Err(error), |fallback| {
                    fallback.backend().product_uncompressed_len(product)
                })
            }
            Ok(None)
                if self.fallback.is_some()
                    && matches!(
                        self.primary.residency(product, None),
                        AssetResidency::Missing(missing) if missing == product
                    ) =>
            {
                self.fallback
                    .as_ref()
                    .expect("checked fallback")
                    .backend()
                    .product_uncompressed_len(product)
            }
            result => result,
        }
    }

    fn resolve_product_snapshot(
        &self,
        reference: AssetProductRef,
        expected: Option<NpakEntryKind>,
    ) -> Result<ProductSnapshotResolution, AssetLoadError> {
        if let Some((kind, bytes)) = self.overrides.get(&reference) {
            if reference.is_primary() {
                check_read_kind(self, reference.source_id(), expected)?;
            } else if let Some(expected) = expected {
                self.validate_product_kind(reference, expected)?;
            }
            return Ok(ProductSnapshotResolution::Resolved(
                ProductSnapshot::from_shared_bytes(
                    reference,
                    RuntimeAssetMode::Cooked,
                    Some(*kind),
                    self.override_revision,
                    Arc::clone(bytes),
                ),
            ));
        }
        match self.primary.resolve_product_snapshot(reference, expected) {
            Ok(Some(snapshot)) => Ok(ProductSnapshotResolution::Resolved(snapshot)),
            Ok(None) => Ok(ProductSnapshotResolution::WholeReadRequired),
            Err(AssetLoadError::NotFound { reference: missing }) if missing == reference => {
                let Some(fallback) = &self.fallback else {
                    return Err(AssetLoadError::NotFound { reference });
                };
                match fallback.resolve_product_snapshot(reference, expected)? {
                    Some(snapshot) => Ok(ProductSnapshotResolution::Resolved(snapshot)),
                    None => Ok(ProductSnapshotResolution::WholeReadRequired),
                }
            }
            Err(error) => Err(error),
        }
    }

    fn maintain_residency(&self, policy: AssetResidencyPolicy) -> Option<AssetResidencyStats> {
        let primary = self.primary.maintain_residency(policy);
        let fallback = self
            .fallback
            .as_ref()
            .filter(|fallback| !Arc::ptr_eq(&self.primary.backend, &fallback.backend))
            .and_then(|fallback| fallback.maintain_residency(policy));
        merge_residency_stats(primary, fallback)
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
        fn import_kind(&self, reference: AssetProductRef) -> Option<Option<NpakEntryKind>> {
            // A lower layer's catalogue cannot establish the winning kind.
            for (index, source) in self.candidates(reference).enumerate() {
                if let Some(kind) = source.backend().import_kind(reference) {
                    return Some(if index == 0 { kind } else { None });
                }
            }
            None
        }

        fn estimated_read_bytes(&self, product: AssetProductRef) -> Option<u64> {
            self.lookup(product, |backend| {
                if backend.import_kind(product).is_some() {
                    return Ok(None);
                }
                if let AssetResidency::Missing(reference) = backend.residency(product, None) {
                    return Err(AssetLoadError::NotFound { reference });
                }
                Ok(backend.estimated_read_bytes(product))
            })
            .ok()
            .flatten()
        }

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

        fn attach_memory_ledger(&self, ledger: &nara_core::MemoryLedger) {
            for (source, _) in self.layers() {
                source.backend().attach_memory_ledger(ledger);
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

        fn read_product_range(
            &self,
            product: AssetProductRef,
            offset: u64,
            len: usize,
        ) -> io::Result<Option<Vec<u8>>> {
            for source in self.candidates(product) {
                match source.backend().read_product_range(product, offset, len) {
                    Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                    Ok(None)
                        if matches!(
                            source.residency(product, None),
                            AssetResidency::Missing(key) if key == product
                        ) =>
                    {
                        continue;
                    }
                    result => return result,
                }
            }
            Err(io::ErrorKind::NotFound.into())
        }

        fn open_product_slice(
            &self,
            product: AssetProductRef,
        ) -> io::Result<Option<Arc<dyn ReopenableBytes>>> {
            for source in self.candidates(product) {
                match source.backend().open_product_slice(product) {
                    Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                    Ok(None)
                        if matches!(
                            source.residency(product, None),
                            AssetResidency::Missing(key) if key == product
                        ) =>
                    {
                        continue;
                    }
                    result => return result,
                }
            }
            Err(io::ErrorKind::NotFound.into())
        }

        fn product_uncompressed_len(&self, product: AssetProductRef) -> io::Result<Option<u64>> {
            for source in self.candidates(product) {
                match source.backend().product_uncompressed_len(product) {
                    Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                    Ok(None)
                        if matches!(
                            source.residency(product, None),
                            AssetResidency::Missing(key) if key == product
                        ) =>
                    {
                        continue;
                    }
                    result => return result,
                }
            }
            Err(io::ErrorKind::NotFound.into())
        }

        fn resolve_product_snapshot(
            &self,
            reference: AssetProductRef,
            expected: Option<NpakEntryKind>,
        ) -> Result<ProductSnapshotResolution, AssetLoadError> {
            for source in self.candidates(reference) {
                match source.resolve_product_snapshot(reference, expected) {
                    Err(AssetLoadError::NotFound { reference: key }) if key == reference => {}
                    Ok(Some(snapshot)) => {
                        return Ok(ProductSnapshotResolution::Resolved(snapshot));
                    }
                    Ok(None) => return Ok(ProductSnapshotResolution::WholeReadRequired),
                    Err(error) => return Err(error),
                }
            }
            Err(AssetLoadError::NotFound { reference })
        }

        fn maintain_residency(&self, policy: AssetResidencyPolicy) -> Option<AssetResidencyStats> {
            let mut seen = std::collections::HashSet::new();
            self.layers()
                .filter(|(source, _)| seen.insert(std::sync::Arc::as_ptr(&source.backend)))
                .fold(None, |acc, (source, _)| {
                    merge_residency_stats(acc, source.maintain_residency(policy))
                })
        }
    }
}

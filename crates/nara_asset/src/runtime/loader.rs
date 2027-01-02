#[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
use crate::source::ImportPayload;
#[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
use std::collections::BTreeMap;
use std::{error::Error, fmt, sync::Arc};

use nara_core::AssetId;
use nara_ecs::World;

#[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
use crate::AssetStates;
use crate::{
    AssetDependencyEdge, AssetDependencyKind, AssetError, AssetHandleId, AssetProductRef,
    AssetServer, Assets, Handle, NpakEntryKind, RuntimeAssetMode, RuntimeAssetPayload,
    RuntimeAssetSource, dependency::normalize_edges,
};

#[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
use super::project_reload::{
    AssetReloaded, ProductFingerprint, ProjectImportObservations, ProjectLoad,
    ProjectReloadCandidate, RawProductFingerprint, ReloadAsset, ReloadInput, ReloadValue,
    StagedProjectReload,
};
use super::{
    AssetLoadContext, AssetLoadError, AssetLoader, AssetLoaderRegistry, DecodedAsset,
    MAX_DEPENDENCY_DECODE_DEPTH, PreparedAsset, Request, catch_asset_load,
    io_scheduler::ReserveError,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TransientLoadError {
    NotResident(AssetProductRef),
    IoBusy {
        reference: AssetProductRef,
        required_bytes: u64,
    },
}

impl AssetLoadError {
    // Peel loader-to-loader propagation while keeping a concrete decoder's own source.
    pub(super) fn into_inner_load(self) -> Self {
        match self {
            Self::Decode { reference, source } => match source.downcast::<Self>() {
                Ok(inner) if inner.blocking_product().is_some() => inner.into_inner_load(),
                Ok(source) => Self::Decode { reference, source },
                Err(source) => Self::Decode { reference, source },
            },
            error => error,
        }
    }

    /// Deepest exact product identified by the decoder or a wrapped asset error.
    pub fn blocking_product(&self) -> Option<AssetProductRef> {
        let mut cause: Option<&(dyn Error + 'static)> = Some(self);
        let mut product = None;
        while let Some(error) = cause {
            if let Some(load) = error.downcast_ref::<Self>() {
                product = match load {
                    Self::Read { id, .. } | Self::WrongKind { id, .. } => {
                        Some(AssetProductRef::primary(*id))
                    }
                    Self::Request(
                        AssetError::WrongRuntimeProductKind { reference, .. }
                        | AssetError::RuntimeProductLookup { reference, .. }
                        | AssetError::UnknownRuntimeProductKind(reference),
                    )
                    | Self::IoAdmission { reference, .. }
                    | Self::IoBusy { reference }
                    | Self::ReadProduct { reference, .. }
                    | Self::NotFound { reference }
                    | Self::NotResident { reference }
                    | Self::ResidencyUnknown { reference }
                    | Self::Decode { reference, .. }
                    | Self::DependencyDecodeCycle { reference }
                    | Self::DependencyDecodeDepth { reference, .. }
                    | Self::LoaderPanicked { reference, .. }
                    | Self::PreviouslyFailed { reference, .. } => Some(*reference),
                    #[cfg(all(feature = "authoring", not(target_family = "wasm")))]
                    Self::ImportProduct { reference, .. } => Some(*reference),
                    _ => product,
                };
            }
            cause = error.source();
        }
        product
    }

    pub(crate) fn kind_mismatch(&self) -> Option<(NpakEntryKind, NpakEntryKind)> {
        match self {
            Self::WrongKind {
                expected, actual, ..
            }
            | Self::Request(
                AssetError::WrongRuntimeKind {
                    expected, actual, ..
                }
                | AssetError::WrongRuntimeProductKind {
                    expected, actual, ..
                },
            ) => Some((*expected, *actual)),
            #[cfg(feature = "cooked-portable")]
            Self::Archive(crate::cooked::NpakError::WrongKind {
                expected, actual, ..
            }) => Some((*expected, *actual)),
            Self::ResidencyProbe(inner) => inner.kind_mismatch(),
            _ => None,
        }
    }

    fn from_loader(reference: AssetProductRef, source: impl Error + Send + Sync + 'static) -> Self {
        let mut cause: &(dyn Error + 'static) = &source;
        loop {
            if let Some(Self::IoAdmission {
                reference,
                estimated_bytes,
                limits,
            }) = cause.downcast_ref::<Self>()
            {
                return Self::IoAdmission {
                    reference: *reference,
                    estimated_bytes: *estimated_bytes,
                    limits: *limits,
                };
            }
            if let Some(Self::IoBusy { reference }) = cause.downcast_ref::<Self>() {
                return Self::IoBusy {
                    reference: *reference,
                };
            }
            if let Some(Self::NotResident { reference }) = cause.downcast_ref::<Self>() {
                return Self::NotResident {
                    reference: *reference,
                };
            }
            let Some(next) = cause.source() else { break };
            cause = next;
        }
        Self::Decode {
            reference,
            source: Box::new(source),
        }
    }

    pub(crate) fn into_kind_request(self, reference: AssetProductRef) -> AssetError {
        match self {
            Self::Request(error) => error,
            error => AssetError::RuntimeProductLookup {
                reference,
                message: error.to_string(),
            },
        }
    }
}

impl AssetLoadContext<'_> {
    #[must_use]
    pub const fn id(&self) -> AssetId {
        self.reference.source_id()
    }

    #[must_use]
    pub(crate) fn streaming_source(&self) -> RuntimeAssetSource {
        self.source.clone()
    }
    pub(crate) fn record_snapshot(
        &mut self,
        snapshot: &crate::ProductSnapshot,
    ) -> Result<(), AssetLoadError> {
        self.mode = snapshot.mode();
        self.record_import_dependencies(snapshot.kind(), [], snapshot.import_edges.clone())
    }
    pub const fn reference(&self) -> AssetProductRef {
        self.reference
    }

    #[must_use]
    pub const fn mode(&self) -> RuntimeAssetMode {
        self.mode
    }

    /// Resolves a single-layer pinned [`crate::ProductSnapshot`] for streaming/positional loads.
    ///
    /// Returns `Ok(None)` when the winning source layer requires a full-entry read.
    pub fn resolve_product_snapshot(
        &mut self,
        reference: AssetProductRef,
        expected: Option<NpakEntryKind>,
    ) -> Result<Option<crate::ProductSnapshot>, AssetLoadError> {
        self.last_transient_error = None;
        self.source
            .resolve_product_snapshot(reference, expected)
            .inspect_err(|error| {
                if let AssetLoadError::NotResident { reference } = error {
                    self.last_transient_error = Some(TransientLoadError::NotResident(*reference));
                }
            })
    }

    #[cfg(all(feature = "authoring", not(target_family = "wasm")))]
    #[must_use]
    pub fn meta(&mut self) -> Option<crate::AssetMeta> {
        self.meta_for(self.id())
    }

    #[cfg(all(feature = "authoring", not(target_family = "wasm")))]
    #[must_use]
    pub fn meta_for(&mut self, id: AssetId) -> Option<crate::AssetMeta> {
        #[cfg(all(feature = "hot-reload", any(unix, windows)))]
        if let Some(catalogue) = &self.catalogue {
            self.project_inputs.watched.insert(id);
            return catalogue.record_for_stable_id(id)?.meta().cloned();
        }
        self.source.backend().meta(id)
    }

    /// Checks a reference using the mounted source's kind metadata.
    pub fn validate_dependency_kind(
        &mut self,
        id: AssetId,
        expected: NpakEntryKind,
    ) -> Result<(), AssetError> {
        self.validate_product_dependency_kind(AssetProductRef::primary(id), expected)
    }

    pub fn validate_product_dependency_kind(
        &mut self,
        reference: AssetProductRef,
        expected: NpakEntryKind,
    ) -> Result<(), AssetError> {
        self.last_transient_error = None;
        #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
        if self.watches(reference)
            && let Some(import) = self
                .observed_import(reference)
                .map_err(|error| error.into_kind_request(reference))?
            && import.bundle.get(reference).is_some()
        {
            return import.validate_product_kind(reference, expected);
        }
        self.source
            .backend()
            .validate_product_kind(reference, expected)
    }

    /// Records a linked product after validating its known kind. Its bytes load independently.
    pub fn depend_on_product(
        &mut self,
        reference: AssetProductRef,
        expected: NpakEntryKind,
    ) -> Result<(), AssetError> {
        self.validate_product_dependency_kind(reference, expected)?;
        self.record_dependency(AssetDependencyEdge::new(
            reference,
            Some(expected),
            AssetDependencyKind::Hard,
        ));
        Ok(())
    }

    /// Declares a typed link for this publication. The caller can validate its kind separately.
    /// These observations stay local to the candidate until its loader commits successfully.
    pub fn record_dependency(&mut self, edge: AssetDependencyEdge) {
        self.dependencies.push(edge);
    }

    fn record_import_dependencies(
        &mut self,
        owner_kind: Option<NpakEntryKind>,
        references: impl IntoIterator<Item = AssetProductRef>,
        edges: Vec<AssetDependencyEdge>,
    ) -> Result<(), AssetLoadError> {
        #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
        for edge in &edges {
            self.watches(edge.target);
        }
        for &edge in &edges {
            self.validate_import_edge(edge)?;
        }
        self.dependencies.extend(
            references
                .into_iter()
                // Mix products enumerate all clips for Cook. Explicit typed links
                // carry their runtime residency policy, including deferred streams.
                .filter(|reference| {
                    owner_kind != Some(NpakEntryKind::AudioMix)
                        || !edges.iter().any(|edge| {
                            edge.target == *reference
                                && edge.expected_kind == Some(NpakEntryKind::Audio)
                        })
                })
                .map(|reference| AssetDependencyEdge::embedded(reference, None)),
        );
        self.dependencies.extend(edges);
        Ok(())
    }

    fn validate_import_edge(&mut self, edge: AssetDependencyEdge) -> Result<(), AssetLoadError> {
        self.last_transient_error = None;
        let target = edge.target;
        if edge.kind.is_required() {
            #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
            if self.watches(target) {
                return self
                    .probe_link(target, edge.expected_kind, true)
                    .inspect_err(|error| {
                        if let AssetLoadError::NotResident { reference } = error {
                            self.last_transient_error =
                                Some(TransientLoadError::NotResident(*reference));
                        }
                    });
            }
            return self
                .source
                .require_resident(target, edge.expected_kind)
                .inspect_err(|error| {
                    if let AssetLoadError::NotResident { reference } = error {
                        self.last_transient_error =
                            Some(TransientLoadError::NotResident(*reference));
                    }
                });
        }
        let Some(expected) = edge.expected_kind else {
            return Ok(());
        };
        // Deferred links do not require a readable target. Reject an incompatible product
        // when its kind is known, and keep observing the reference even if it is absent.
        #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
        if self.watches(target) {
            if target.is_primary()
                && let Some(actual) = self
                    .catalogue
                    .as_ref()
                    .unwrap()
                    .record_for_stable_id(target.source_id())
                    .and_then(|record| {
                        crate::direct_source_kind(record.meta()?.importer(), record.path())
                    })
            {
                return check_link_kind(target, expected, actual);
            }
            match self.observed_import(target) {
                Ok(Some(import)) => {
                    if let Some(product) = import.bundle.get(target) {
                        return check_link_kind(target, expected, product.kind);
                    }
                }
                Err(_) => return Ok(()),
                _ => {}
            }
        }
        if let Ok(Some(actual)) = self.source.backend().product_kind(target) {
            check_link_kind(target, expected, actual)?;
        }
        Ok(())
    }

    pub fn read_dependency(
        &mut self,
        id: AssetId,
        expected_cooked_kind: Option<NpakEntryKind>,
    ) -> Result<Vec<u8>, AssetLoadError> {
        self.read_product_dependency(AssetProductRef::primary(id), expected_cooked_kind)
    }

    pub fn read_product_dependency(
        &mut self,
        reference: AssetProductRef,
        expected_cooked_kind: Option<NpakEntryKind>,
    ) -> Result<Vec<u8>, AssetLoadError> {
        let payload = self.read_payload(reference, expected_cooked_kind)?;
        self.record_import_dependencies(
            expected_cooked_kind,
            payload.dependencies,
            payload.dependency_edges,
        )?;
        self.record_dependency(AssetDependencyEdge::embedded(
            reference,
            expected_cooked_kind,
        ));
        Ok(payload.bytes)
    }

    /// Decodes a linked product with its own source mode and metadata in the current load.
    /// The linked value is returned without reserving or publishing a separate runtime handle.
    pub fn decode_product_dependency<L: AssetLoader>(
        &mut self,
        reference: AssetProductRef,
        loader: &L,
    ) -> Result<L::Asset, AssetLoadError> {
        self.last_transient_error = None;
        if reference == self.reference || self.active_decodes.contains(&reference) {
            return Err(AssetLoadError::DependencyDecodeCycle { reference });
        }
        if self.active_decodes.len() >= MAX_DEPENDENCY_DECODE_DEPTH - 1 {
            return Err(AssetLoadError::DependencyDecodeDepth {
                reference,
                limit: MAX_DEPENDENCY_DECODE_DEPTH,
            });
        }
        let kind = loader.cooked_kind();
        if loader.streaming_required() {
            self.reserve_dependency(reference)?;
            let checkpoint = self.dependencies.len();
            self.record_dependency(AssetDependencyEdge::embedded(reference, kind));
            let result = self.decode_link(reference, self.mode, |context| {
                loader
                    .try_load_streaming(context)?
                    .ok_or(AssetLoadError::StreamingRequired { reference })
            });
            if result.is_err() {
                self.dependencies.truncate(checkpoint)
            }
            return result;
        }
        let payload = self.read_payload(reference, kind)?;
        let checkpoint = self.dependencies.len();
        self.record_dependency(AssetDependencyEdge::embedded(reference, kind));
        let result = self
            .record_import_dependencies(kind, payload.dependencies, payload.dependency_edges)
            .and_then(|()| {
                self.decode_link(reference, payload.mode, |context| {
                    loader
                        .load(&payload.bytes, context)
                        .map_err(|source| context.loader_error(reference, source))
                })
            });
        if result.is_err() {
            self.dependencies.truncate(checkpoint);
        }
        result
    }

    fn decode_link<T>(
        &mut self,
        reference: AssetProductRef,
        mode: RuntimeAssetMode,
        decode: impl FnOnce(&mut Self) -> Result<T, AssetLoadError>,
    ) -> Result<T, AssetLoadError> {
        let previous = std::mem::replace(&mut self.reference, reference);
        let previous_mode = std::mem::replace(&mut self.mode, mode);
        self.active_decodes.push(previous);
        let result = catch_asset_load(reference, || decode(self));
        self.active_decodes.pop();
        self.reference = previous;
        self.mode = previous_mode;
        match &result {
            Ok(_) => self.last_transient_error = None,
            Err(AssetLoadError::NotResident { reference }) => {
                self.last_transient_error = Some(TransientLoadError::NotResident(*reference));
            }
            Err(AssetLoadError::IoBusy { reference }) => {
                if !matches!(
                    self.last_transient_error,
                    Some(TransientLoadError::IoBusy {
                        reference: recorded,
                        ..
                    }) if recorded == *reference
                ) {
                    self.last_transient_error = None;
                }
            }
            Err(_) => self.last_transient_error = None,
        }
        result
    }

    fn reserve_additional(
        &mut self,
        reference: AssetProductRef,
        extra: u64,
    ) -> Result<(), AssetLoadError> {
        self.last_transient_error = None;
        if let Some(permit) = &mut self.permit
            && let Err(error) = permit.try_reserve_additional(reference, extra)
        {
            return match error {
                ReserveError::Busy {
                    reference,
                    required_bytes,
                } => {
                    self.last_transient_error = Some(TransientLoadError::IoBusy {
                        reference,
                        required_bytes,
                    });
                    Err(AssetLoadError::IoBusy { reference })
                }
                ReserveError::Failed(error) => Err(error),
            };
        }
        self.estimated_bytes = self.estimated_bytes.saturating_add(extra);
        Ok(())
    }

    fn reserve_dependency(&mut self, reference: AssetProductRef) -> Result<u64, AssetLoadError> {
        self.last_transient_error = None;
        let bytes = super::io_scheduler::charge(self.source, reference);
        self.reserve_additional(reference, bytes)?;
        Ok(bytes)
    }

    fn read_payload(
        &mut self,
        reference: AssetProductRef,
        expected: Option<NpakEntryKind>,
    ) -> Result<RuntimeAssetPayload, AssetLoadError> {
        let reserved = self.reserve_dependency(reference)?;
        self.read_admitted_payload(reference, expected, reserved)
    }

    fn read_admitted_payload(
        &mut self,
        reference: AssetProductRef,
        expected: Option<NpakEntryKind>,
        reserved: u64,
    ) -> Result<RuntimeAssetPayload, AssetLoadError> {
        let payload = self.fetch_payload(reference, expected)?;
        // A compressed pack or an unindexed source can expand beyond the quote.
        let actual = payload.bytes.len() as u64;
        if actual > reserved {
            self.reserve_additional(reference, actual - reserved)?;
        }
        Ok(payload)
    }

    fn fetch_payload(
        &mut self,
        reference: AssetProductRef,
        expected: Option<NpakEntryKind>,
    ) -> Result<RuntimeAssetPayload, AssetLoadError> {
        self.last_transient_error = None;
        #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
        if self.watches(reference) {
            let result = if let Some(import) = self.observed_import(reference)? {
                import.read_product(reference, expected)
            } else {
                self.source
                    .read_project_raw(reference, expected, self.catalogue.as_ref().unwrap())
                    .map(|(payload, meta)| {
                        self.project_inputs.raw_products.insert(
                            reference,
                            RawProductFingerprint {
                                content: blake3::hash(&payload.bytes),
                                sidecar: blake3::hash(meta.as_ron().as_bytes()),
                            },
                        );
                        payload
                    })
            };
            if !matches!(result, Err(AssetLoadError::NotFound { reference: missing }) if missing == reference)
            {
                return result.inspect_err(|error| {
                    if let AssetLoadError::NotResident { reference } = error {
                        self.last_transient_error =
                            Some(TransientLoadError::NotResident(*reference));
                    }
                });
            }
        }
        self.source
            .backend()
            .read_resident(reference, expected)
            .inspect_err(|error| {
                if let AssetLoadError::NotResident { reference } = error {
                    self.last_transient_error = Some(TransientLoadError::NotResident(*reference));
                }
            })
    }

    fn loader_error(
        &mut self,
        reference: AssetProductRef,
        source: impl Error + Send + Sync + 'static,
    ) -> AssetLoadError {
        // Explicit admission or transient errors in the loader's error chain always win.
        // Fall back to the most recent transient context failure only when an adapter
        // erased the cause into a generic Decode error.
        let error = AssetLoadError::from_loader(reference, source);
        if matches!(error, AssetLoadError::Decode { .. })
            && let Some(transient) = self.last_transient_error
        {
            return match transient {
                TransientLoadError::NotResident(reference) => {
                    AssetLoadError::NotResident { reference }
                }
                TransientLoadError::IoBusy { reference, .. } => {
                    AssetLoadError::IoBusy { reference }
                }
            };
        }
        match &error {
            AssetLoadError::NotResident { reference } => {
                self.last_transient_error = Some(TransientLoadError::NotResident(*reference));
            }
            AssetLoadError::IoBusy { reference } => {
                if !matches!(
                    self.last_transient_error,
                    Some(TransientLoadError::IoBusy {
                        reference: recorded,
                        ..
                    }) if recorded == *reference
                ) {
                    self.last_transient_error = None;
                }
            }
            _ => {
                self.last_transient_error = None;
            }
        }
        error
    }

    #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
    fn watches(&mut self, reference: AssetProductRef) -> bool {
        if self.catalogue.is_none() || self.source.has_product_override(reference) {
            return false;
        }
        self.project_inputs.watched.insert(reference.source_id());
        true
    }

    #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
    fn observed_import(
        &mut self,
        reference: AssetProductRef,
    ) -> Result<Option<Arc<super::ProjectImport>>, AssetLoadError> {
        let id = reference.source_id();
        if let Some(import) = self.project_imports.get(&id) {
            return Ok(Some(Arc::clone(import)));
        }
        let import = match self
            .staged_imports
            .as_deref()
            .and_then(|imports| imports.get(&id))
        {
            Some(import) => Some(Arc::clone(import)),
            None => self
                .source
                .project_read(reference, self.catalogue.as_ref().unwrap())
                .inspect_err(|error| {
                    if matches!(error, AssetLoadError::ImportProduct { .. }) {
                        self.project_inputs.incomplete_import_inputs = true;
                    }
                })?,
        };
        if let Some(import) = &import {
            if let Some(staged) = self.staged_imports.as_deref_mut() {
                staged.entry(id).or_insert_with(|| Arc::clone(import));
            }
            self.project_inputs
                .imports
                .insert(id, Arc::clone(&import.inputs));
            self.project_imports.insert(id, Arc::clone(import));
        }
        Ok(import)
    }

    #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
    fn observe_project_links(&mut self, kind: Option<NpakEntryKind>) -> Result<(), AssetLoadError> {
        use NpakEntryKind::*;

        if !matches!(
            kind,
            Some(
                Scene
                    | Material2d
                    | TileSet
                    | Prefab
                    | AnimationGraph
                    | Timeline
                    | AudioMix
                    | LocalizationCatalog
                    | DataTable
            )
        ) || !self.project_inputs.root.is_some_and(|root| root.in_project)
        {
            return Ok(());
        }
        let edges = self.dependencies.clone();
        for edge in edges {
            let target = edge.target;
            if target == self.reference {
                continue;
            }
            let watched = self.watches(target);
            if !edge.kind.is_required() {
                continue;
            }
            if matches!(kind, Some(Material2d | TileSet)) {
                // A slot edit invalidates the binding even before the linked image has a handle.
                // Imported images already carry their own tracked input fingerprints.
                if watched
                    && edge.expected_kind == Some(Image)
                    && !self
                        .project_inputs
                        .imports
                        .contains_key(&target.source_id())
                    && !self.project_inputs.raw_products.contains_key(&target)
                {
                    let (content, sidecar) = self
                        .source
                        .project_image_fingerprint(target, self.catalogue.as_ref().unwrap())?;
                    self.project_inputs
                        .raw_products
                        .insert(target, RawProductFingerprint { content, sidecar });
                }
                continue;
            }
            if kind == Some(AnimationGraph) && edge.expected_kind == Some(PropertyAnimation) {
                let payload = self.read_payload(target, edge.expected_kind)?;
                let decoder = self
                    .registry
                    .ok_or(AssetError::MissingKindLoader(PropertyAnimation))?
                    .kind_loader(PropertyAnimation)?;
                self.decode_link(target, payload.mode, |context| {
                    decoder.0.validate(&payload.bytes, context)
                })?;
            } else if !self.project_inputs.raw_products.contains_key(&target) {
                self.probe_link(target, edge.expected_kind, watched)?;
            }
        }
        Ok(())
    }

    #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
    fn probe_link(
        &mut self,
        target: AssetProductRef,
        expected: Option<NpakEntryKind>,
        watched: bool,
    ) -> Result<(), AssetLoadError> {
        if watched {
            let result = if let Some(import) = self.observed_import(target)? {
                import.product(target, expected).map(drop)
            } else {
                self.source
                    .probe_project_raw(target, expected, self.catalogue.as_ref().unwrap())
            };
            if !matches!(result, Err(AssetLoadError::NotFound { reference }) if reference == target)
            {
                return result;
            }
        }
        self.source.require_resident(target, expected)
    }
}

fn check_link_kind(
    reference: AssetProductRef,
    expected: NpakEntryKind,
    actual: NpakEntryKind,
) -> Result<(), AssetLoadError> {
    if expected != actual {
        return Err(AssetError::WrongRuntimeProductKind {
            reference,
            expected,
            actual,
        }
        .into());
    }
    Ok(())
}

/// Decodes an asset without publishing it. Authoring workflows can validate a replacement
/// against a staged byte source before changing the live world.
pub fn prepare_asset<L: AssetLoader>(
    source: &RuntimeAssetSource,
    id: AssetId,
    loader: &L,
) -> Result<PreparedAsset<L::Asset>, AssetLoadError> {
    prepare_asset_product(source, AssetProductRef::primary(id), loader)
}

/// Decodes an exact product without publishing it.
pub fn prepare_asset_product<L: AssetLoader>(
    source: &RuntimeAssetSource,
    reference: AssetProductRef,
    loader: &L,
) -> Result<PreparedAsset<L::Asset>, AssetLoadError> {
    prepare_asset_product_inner(
        source,
        reference,
        loader,
        None,
        None,
        #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
        None,
    )
    .result
}

fn prepare_asset_product_inner<L: AssetLoader>(
    source: &RuntimeAssetSource,
    reference: AssetProductRef,
    loader: &L,
    _registry: Option<&AssetLoaderRegistry>,
    permit: Option<&mut super::io_scheduler::Permit>,
    #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))] reload: Option<
        &mut BTreeMap<AssetId, Arc<super::ProjectImport>>,
    >,
) -> LoadOutcome<PreparedAsset<L::Asset>> {
    #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
    let (catalogue, stamp) = source.project_snapshot().unzip();
    let mut context = AssetLoadContext {
        permit,
        estimated_bytes: 0,
        reference,
        mode: source.backend().mode(),
        source,
        dependencies: Vec::new(),
        active_decodes: Vec::new(),
        last_transient_error: None,
        #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
        staged_imports: reload,
        #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
        project_imports: BTreeMap::new(),
        #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
        project_inputs: ProjectImportObservations::default(),
        #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
        catalogue,
        #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
        registry: _registry,
    };
    let result = catch_asset_load(reference, || {
        let root_bytes = context.permit.as_deref().map_or_else(
            || super::io_scheduler::charge(source, reference),
            super::io_scheduler::Permit::used_bytes,
        );
        context.estimated_bytes = root_bytes;
        let kind = loader.cooked_kind();
        #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
        let allow_streaming = context.catalogue.is_none() || source.has_product_override(reference);
        #[cfg(not(all(feature = "authoring", feature = "hot-reload", any(unix, windows))))]
        let allow_streaming = true;
        if allow_streaming && let Some(value) = loader.try_load_streaming(&mut context)? {
            normalize_edges(&mut context.dependencies);
            return Ok(value);
        }
        if loader.streaming_required() {
            return Err(AssetLoadError::StreamingRequired { reference });
        }
        let payload = context.read_admitted_payload(reference, kind, root_bytes)?;
        #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
        if context.catalogue.is_some() && !source.has_product_override(reference) {
            context.project_inputs.root = Some(ProductFingerprint {
                mode: payload.mode,
                content: blake3::hash(&payload.bytes),
                in_project: context.project_inputs.raw_products.contains_key(&reference)
                    || context
                        .project_imports
                        .get(&reference.source_id())
                        .is_some_and(|import| import.bundle.get(reference).is_some()),
            });
        }
        context.mode = payload.mode;
        context.record_import_dependencies(kind, payload.dependencies, payload.dependency_edges)?;
        let value = loader
            .load(&payload.bytes, &mut context)
            .map_err(|source| context.loader_error(reference, source))?;
        normalize_edges(&mut context.dependencies);
        #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
        context.observe_project_links(kind)?;
        Ok(value)
    });
    #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
    let project = stamp
        .filter(|_| !context.project_inputs.watched.is_empty())
        .map(|stamp| ProjectLoad::new(source.clone(), stamp, reference, context.project_inputs));
    let required_bytes = match (&result, context.last_transient_error) {
        (
            Err(AssetLoadError::IoBusy { reference }),
            Some(TransientLoadError::IoBusy {
                reference: recorded,
                required_bytes,
            }),
        ) if *reference == recorded => Some(required_bytes),
        _ => None,
    };
    LoadOutcome {
        result: result.map(|value| {
            normalize_edges(&mut context.dependencies);
            let mut dependencies: Vec<_> = context
                .dependencies
                .iter()
                .map(|edge| edge.target)
                .collect();
            dependencies.dedup();
            PreparedAsset {
                value,
                dependencies,
                dependency_edges: context.dependencies,
                #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
                estimated_bytes: context.estimated_bytes,
                #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
                project: project.clone(),
            }
        }),
        required_bytes,
        #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
        project,
    }
}

#[derive(Clone)]
pub(super) struct RegisteredLoader(pub(super) Arc<dyn ErasedLoader>);

impl fmt::Debug for RegisteredLoader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RegisteredLoader").finish_non_exhaustive()
    }
}

impl PartialEq for RegisteredLoader {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for RegisteredLoader {}

pub(super) struct LoadOutcome<T> {
    pub(super) result: Result<T, AssetLoadError>,
    pub(super) required_bytes: Option<u64>,
    #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
    pub(super) project: Option<ProjectLoad>,
}

impl<T> LoadOutcome<T> {
    pub(super) fn failed(error: AssetLoadError) -> Self {
        Self {
            result: Err(error),
            required_bytes: None,
            #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
            project: None,
        }
    }
    fn map<U>(self, map: impl FnOnce(T) -> U) -> LoadOutcome<U> {
        LoadOutcome {
            result: self.result.map(map),
            required_bytes: self.required_bytes,
            #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
            project: self.project,
        }
    }
}

pub(super) trait ErasedLoader: Send + Sync {
    fn evict(&self, world: &mut World, id: AssetHandleId) -> bool;
    fn cooked_kind(&self) -> Option<NpakEntryKind>;
    fn request(
        &self,
        server: &mut AssetServer,
        reference: AssetProductRef,
    ) -> Result<AssetHandleId, AssetError>;
    fn read(
        &self,
        request: Request,
        source: &RuntimeAssetSource,
        registry: &AssetLoaderRegistry,
        permit: super::io_scheduler::Permit,
    ) -> LoadOutcome<DecodedAsset>;
    #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
    fn prepare_project_reload(
        self: Arc<Self>,
        reference: AssetProductRef,
        handle: AssetHandleId,
        source: &RuntimeAssetSource,
        input: ReloadInput<'_>,
    ) -> LoadOutcome<ProjectReloadCandidate>;
    #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
    fn reserve_reload_dependency(
        &self,
        server: &mut AssetServer,
        reference: AssetProductRef,
    ) -> Result<AssetHandleId, AssetError>;
    #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
    fn prepare_reload_dependency(
        &self,
        reference: AssetProductRef,
        handle: AssetHandleId,
        world: &World,
        source: &RuntimeAssetSource,
        registry: &AssetLoaderRegistry,
    ) -> Result<Box<dyn ReloadAsset>, AssetLoadError>;
    #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
    fn validate(
        &self,
        bytes: &[u8],
        context: &mut AssetLoadContext<'_>,
    ) -> Result<(), AssetLoadError>;
    fn slot_revision(
        &self,
        world: &World,
        handle: AssetHandleId,
    ) -> Option<crate::AssetSlotRevision> {
        self.slot_snapshot(world, handle)
            .filter(crate::AssetSlotRevision::is_resident)
    }
    fn slot_snapshot(
        &self,
        world: &World,
        handle: AssetHandleId,
    ) -> Option<crate::AssetSlotRevision>;
}

impl<L: AssetLoader> ErasedLoader for L {
    fn evict(&self, world: &mut World, id: AssetHandleId) -> bool {
        let Some(handle) = world.resource::<AssetServer>().get_handle::<L::Asset>(id) else {
            return false;
        };
        crate::plugin::evict(world, handle).is_ok_and(|value| value.is_some())
    }
    fn cooked_kind(&self) -> Option<NpakEntryKind> {
        AssetLoader::cooked_kind(self)
    }

    fn request(
        &self,
        server: &mut AssetServer,
        reference: AssetProductRef,
    ) -> Result<AssetHandleId, AssetError> {
        server.load_product::<L::Asset>(reference).map(Handle::id)
    }

    fn read(
        &self,
        request: Request,
        source: &RuntimeAssetSource,
        registry: &AssetLoaderRegistry,
        mut permit: super::io_scheduler::Permit,
    ) -> LoadOutcome<DecodedAsset> {
        if source.backend().import_kind(request.reference).is_some()
            && let Some(expected) = self.cooked_kind()
            && let Err(error) = catch_asset_load(request.reference, || {
                Ok(source
                    .backend()
                    .validate_product_kind(request.reference, expected)?)
            })
        {
            return LoadOutcome::failed(error);
        }
        prepare_asset_product_inner(
            source,
            request.reference,
            self,
            Some(registry),
            Some(&mut permit),
            #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
            None,
        )
        .map(|prepared| prepared.into_publication(request, permit.used_bytes()))
    }

    #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
    fn prepare_project_reload(
        self: Arc<Self>,
        reference: AssetProductRef,
        handle: AssetHandleId,
        source: &RuntimeAssetSource,
        input: ReloadInput<'_>,
    ) -> LoadOutcome<ProjectReloadCandidate> {
        let outcome = prepare_asset_product_inner(
            source,
            reference,
            self.as_ref(),
            Some(input.registry),
            None,
            Some(input.imports),
        );
        let previous = Arc::clone(input.previous);
        let was_loaded = input.was_loaded;
        outcome.map(|prepared| {
            let dependencies = prepared
                .dependency_edges()
                .iter()
                .filter(|edge| edge.kind.is_required())
                .map(|edge| edge.target.source_id())
                .collect();
            let stage = Box::new(move |world: &World| {
                let typed = world
                    .resource::<AssetServer>()
                    .get_handle::<L::Asset>(handle)
                    .ok_or(AssetError::UnknownAssetHandleId(handle))?;
                if let Some(project) = &prepared.project
                    && world
                        .resource::<AssetServer>()
                        .dependency_graph()
                        .dependencies_of(reference)
                        == prepared.dependency_edges()
                    && let Some(value) = world.resource::<Assets<L::Asset>>().get(typed)
                    && (self.cooked_kind() == Some(NpakEntryKind::AnimationGraph)
                        && previous.root.is_some()
                        && previous.root == project.inputs.root
                        || was_loaded
                            && (previous.same_inputs(&project.inputs)
                                || previous.tracks_import(reference.source_id())
                                    && project.inputs.tracks_import(reference.source_id())
                                    && catch_asset_load(reference, || {
                                        Ok(self.equivalent_on_reload(value, prepared.value()))
                                    })?))
                {
                    return Ok(StagedProjectReload::Retain {
                        handle,
                        project: prepared.project,
                        candidate: Box::new(prepared.value),
                    });
                }
                let value = ReloadValue::new(typed, prepared, world.resource::<AssetStates>())?;
                Ok(StagedProjectReload::Publish(
                    AssetReloaded {
                        reference,
                        handle,
                        version: value.version(),
                    },
                    value,
                ))
            });
            ProjectReloadCandidate {
                dependencies,
                stage,
            }
        })
    }

    #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
    fn reserve_reload_dependency(
        &self,
        server: &mut AssetServer,
        reference: AssetProductRef,
    ) -> Result<AssetHandleId, AssetError> {
        server
            .reserve_product::<L::Asset>(reference)
            .map(Handle::id)
    }

    #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
    fn prepare_reload_dependency(
        &self,
        reference: AssetProductRef,
        handle: AssetHandleId,
        world: &World,
        source: &RuntimeAssetSource,
        registry: &AssetLoaderRegistry,
    ) -> Result<Box<dyn ReloadAsset>, AssetLoadError> {
        let prepared =
            prepare_asset_product_inner(source, reference, self, Some(registry), None, None)
                .result?;
        let handle = world
            .resource::<AssetServer>()
            .get_handle::<L::Asset>(handle)
            .ok_or(AssetError::UnknownAssetHandleId(handle))?;
        Ok(ReloadValue::new(
            handle,
            prepared,
            world.resource::<AssetStates>(),
        )?)
    }

    #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
    fn validate(
        &self,
        bytes: &[u8],
        context: &mut AssetLoadContext<'_>,
    ) -> Result<(), AssetLoadError> {
        let reference = context.reference;
        self.load(bytes, context)
            .map(drop)
            .map_err(|source| context.loader_error(reference, source))
    }

    fn slot_snapshot(
        &self,
        world: &World,
        handle: AssetHandleId,
    ) -> Option<crate::AssetSlotRevision> {
        let handle = world
            .get_resource::<AssetServer>()?
            .get_handle::<L::Asset>(handle)?;
        let assets = world.get_resource::<Assets<L::Asset>>()?;
        Some(assets.slot_revision(handle))
    }
}

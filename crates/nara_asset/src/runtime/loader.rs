#[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
use std::collections::BTreeMap;
#[cfg(all(
    feature = "tasks",
    feature = "authoring",
    feature = "hot-reload",
    any(unix, windows),
    not(target_arch = "wasm32")
))]
use std::sync::atomic::{AtomicBool, Ordering};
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
    AssetReloaded, ProjectImportObservations, ProjectReloadCandidate, RawProductFingerprint,
    ReloadInput, StagedProjectReload,
};
use super::{
    AssetLoadContext, AssetLoadError, AssetLoader, DecodedAsset, MAX_DEPENDENCY_DECODE_DEPTH,
    PreparedAsset, Request, catch_asset_load,
};

impl AssetLoadError {
    fn from_loader(reference: AssetProductRef, source: impl Error + Send + Sync + 'static) -> Self {
        let mut cause: &(dyn Error + 'static) = &source;
        loop {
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
    pub const fn reference(&self) -> AssetProductRef {
        self.reference
    }

    #[must_use]
    pub const fn mode(&self) -> RuntimeAssetMode {
        self.mode
    }

    #[cfg(feature = "authoring")]
    #[must_use]
    pub fn meta(&self) -> Option<crate::AssetMeta> {
        self.meta_for(self.id())
    }

    #[cfg(feature = "authoring")]
    #[must_use]
    pub fn meta_for(&self, id: AssetId) -> Option<crate::AssetMeta> {
        #[cfg(all(
            feature = "tasks",
            feature = "hot-reload",
            any(unix, windows),
            not(target_arch = "wasm32")
        ))]
        self.observe_project_catalogue();
        self.source.backend().meta(id)
    }

    /// Checks a reference using the mounted source's kind metadata.
    pub fn validate_dependency_kind(
        &self,
        id: AssetId,
        expected: NpakEntryKind,
    ) -> Result<(), AssetError> {
        self.validate_product_dependency_kind(AssetProductRef::primary(id), expected)
    }

    pub fn validate_product_dependency_kind(
        &self,
        reference: AssetProductRef,
        expected: NpakEntryKind,
    ) -> Result<(), AssetError> {
        #[cfg(all(
            feature = "tasks",
            feature = "authoring",
            feature = "hot-reload",
            any(unix, windows),
            not(target_arch = "wasm32")
        ))]
        if !self.source.has_product_override(reference) {
            self.observe_project_catalogue();
        }
        #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
        if !self.source.has_product_override(reference)
            && let Some(import) = self
                .project_imports
                .get(&reference.source_id())
                .or_else(|| {
                    self.staged_imports
                        .as_deref()
                        .and_then(|imports| imports.get(&reference.source_id()))
                })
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
        references: impl IntoIterator<Item = AssetProductRef>,
    ) {
        self.dependencies.extend(
            references
                .into_iter()
                .map(|reference| AssetDependencyEdge::embedded(reference, None)),
        );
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
        self.record_dependency(AssetDependencyEdge::embedded(
            reference,
            expected_cooked_kind,
        ));
        self.record_import_dependencies(payload.dependencies);
        Ok(payload.bytes)
    }

    /// Decodes a linked product with its own source mode and metadata in the current load.
    /// The linked value is returned without reserving or publishing a separate runtime handle.
    pub fn decode_product_dependency<L: AssetLoader>(
        &mut self,
        reference: AssetProductRef,
        loader: &L,
    ) -> Result<L::Asset, AssetLoadError> {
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
        let payload = self.read_payload(reference, kind)?;
        let checkpoint = self.dependencies.len();
        self.record_dependency(AssetDependencyEdge::embedded(reference, kind));
        self.record_import_dependencies(payload.dependencies);
        let previous = std::mem::replace(&mut self.reference, reference);
        let previous_mode = std::mem::replace(&mut self.mode, payload.mode);
        self.active_decodes.push(previous);
        let result = catch_asset_load(reference, || {
            loader
                .load(&payload.bytes, self)
                .map_err(|source| self.loader_error(reference, source))
        });
        self.active_decodes.pop();
        self.reference = previous;
        self.mode = previous_mode;
        if result.is_err() {
            self.dependencies.truncate(checkpoint);
        }
        result
    }

    fn read_payload(
        &mut self,
        reference: AssetProductRef,
        expected: Option<NpakEntryKind>,
    ) -> Result<RuntimeAssetPayload, AssetLoadError> {
        #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
        if !self.source.has_product_override(reference) {
            #[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
            self.observe_project_catalogue();
            let id = reference.source_id();
            if let Some(import) = self.project_imports.get(&id)
                && import.bundle.get(reference).is_some()
            {
                return import.read_product(reference, expected);
            }
            let import = match self
                .staged_imports
                .as_deref()
                .and_then(|imports| imports.get(&id))
            {
                Some(import) => Some(Arc::clone(import)),
                None => self.source.project_import(reference)?,
            };
            if let Some(import) = import
                && import.bundle.get(reference).is_some()
            {
                let payload = import.read_product(reference, expected)?;
                if let Some(staged) = self.staged_imports.as_deref_mut() {
                    staged.entry(id).or_insert_with(|| Arc::clone(&import));
                }
                self.project_imports.insert(id, import);
                return Ok(payload);
            }
        }
        let payload = self
            .source
            .backend()
            .read_resident(reference, expected)
            .inspect_err(|error| {
                if let AssetLoadError::NotResident { reference } = error {
                    self.not_resident = Some(*reference);
                }
            })?;
        #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
        self.observe_raw_product(reference, &payload);
        Ok(payload)
    }

    fn loader_error(
        &self,
        reference: AssetProductRef,
        source: impl Error + Send + Sync + 'static,
    ) -> AssetLoadError {
        // Some loader error adapters erase the original cause. The context still knows which
        // resident read failed, so a retry can keep using the parent's existing handle.
        match self.not_resident {
            Some(reference) => AssetLoadError::NotResident { reference },
            None => AssetLoadError::from_loader(reference, source),
        }
    }

    #[cfg(all(
        feature = "tasks",
        feature = "authoring",
        feature = "hot-reload",
        any(unix, windows),
        not(target_arch = "wasm32")
    ))]
    fn observe_project_catalogue(&self) {
        if self.source.project_import_watch_root().is_some() {
            self.used_project_catalogue.store(true, Ordering::Relaxed);
        }
    }

    #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
    fn observe_raw_product(&mut self, reference: AssetProductRef, payload: &RuntimeAssetPayload) {
        if payload.mode == RuntimeAssetMode::Source
            && self.source.project_import_watch_root().is_some()
        {
            self.raw_products.entry(reference).or_insert_with(|| {
                RawProductFingerprint::new(self.source, reference, &payload.bytes)
            });
        }
    }

    #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
    fn observe_project_links(
        &mut self,
        kind: Option<NpakEntryKind>,
    ) -> Result<BTreeMap<AssetProductRef, Option<NpakEntryKind>>, AssetLoadError> {
        use NpakEntryKind::*;

        if !matches!(
            kind,
            Some(
                Scene
                    | Prefab
                    | AnimationGraph
                    | Timeline
                    | AudioMix
                    | LocalizationCatalog
                    | DataTable
            )
        ) || !(self.raw_products.contains_key(&self.reference)
            || self
                .project_imports
                .contains_key(&self.reference.source_id()))
        {
            return Ok(BTreeMap::new());
        }
        let mut links = BTreeMap::new();
        for edge in &self.dependencies {
            if edge.target != self.reference && !self.raw_products.contains_key(&edge.target) {
                let expected = links.entry(edge.target).or_insert(None);
                *expected = edge.expected_kind.or(*expected);
            }
        }
        for (&target, &expected) in &links {
            if kind == Some(AnimationGraph) {
                // A clip edit can affect a resident graph even when its own bytes are unchanged.
                self.read_payload(target, expected)?;
            } else {
                self.source.backend().probe_resident(target, expected)?;
            }
        }
        Ok(links)
    }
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
        #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
        None,
    )
    .result
}

fn prepare_asset_product_inner<L: AssetLoader>(
    source: &RuntimeAssetSource,
    reference: AssetProductRef,
    loader: &L,
    #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))] reload: Option<
        ReloadInput<'_>,
    >,
) -> LoadOutcome<PreparedAsset<L::Asset>> {
    #[cfg(all(
        feature = "tasks",
        feature = "authoring",
        feature = "hot-reload",
        any(unix, windows),
        not(target_arch = "wasm32")
    ))]
    // Remember catalogue access even when a dependency read fails or a loader unwinds.
    let used_project_catalogue = AtomicBool::new(false);
    let result = catch_asset_load(reference, || {
        #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
        let (staged_imports, raw) =
            reload.map_or((None, None), |input| (Some(input.imports), input.raw));
        let mut context = AssetLoadContext {
            reference,
            mode: source.backend().mode(),
            source,
            dependencies: Vec::new(),
            active_decodes: Vec::new(),
            not_resident: None,
            #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
            staged_imports,
            #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
            project_imports: BTreeMap::new(),
            #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
            raw_products: BTreeMap::new(),
            #[cfg(all(
                feature = "tasks",
                feature = "authoring",
                feature = "hot-reload",
                any(unix, windows),
                not(target_arch = "wasm32")
            ))]
            used_project_catalogue: &used_project_catalogue,
        };
        let kind = loader.cooked_kind();
        #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
        let payload = match raw {
            Some(payload) => {
                context.observe_raw_product(reference, &payload);
                payload
            }
            _ => context.read_payload(reference, kind)?,
        };
        #[cfg(not(all(feature = "authoring", feature = "hot-reload", any(unix, windows))))]
        let payload = context.read_payload(reference, kind)?;
        context.mode = payload.mode;
        context.record_import_dependencies(payload.dependencies);
        let value = loader
            .load(&payload.bytes, &mut context)
            .map_err(|source| context.loader_error(reference, source))?;
        normalize_edges(&mut context.dependencies);
        #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
        let linked_products = context.observe_project_links(kind)?;
        let mut dependencies: Vec<_> = context
            .dependencies
            .iter()
            .map(|edge| edge.target)
            .collect();
        dependencies.dedup();
        Ok(PreparedAsset {
            value,
            dependencies,
            dependency_edges: context.dependencies,
            #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
            project_inputs: ProjectImportObservations {
                root: source
                    .project_import_watch_root()
                    .map(|(directory, prefix)| (directory.to_path_buf(), prefix.to_owned())),
                raw_products: context.raw_products,
                linked_products,
                imports: context
                    .project_imports
                    .into_iter()
                    .map(|(id, import)| (id, Arc::clone(&import.inputs)))
                    .collect(),
            },
        })
    });
    LoadOutcome {
        result,
        #[cfg(all(
            feature = "tasks",
            feature = "authoring",
            feature = "hot-reload",
            any(unix, windows),
            not(target_arch = "wasm32")
        ))]
        used_project_catalogue: used_project_catalogue.into_inner(),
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
    #[cfg(all(
        feature = "tasks",
        feature = "authoring",
        feature = "hot-reload",
        any(unix, windows),
        not(target_arch = "wasm32")
    ))]
    pub(super) used_project_catalogue: bool,
}

impl<T> LoadOutcome<T> {
    fn map<U>(self, map: impl FnOnce(T) -> U) -> LoadOutcome<U> {
        LoadOutcome {
            result: self.result.map(map),
            #[cfg(all(
                feature = "tasks",
                feature = "authoring",
                feature = "hot-reload",
                any(unix, windows),
                not(target_arch = "wasm32")
            ))]
            used_project_catalogue: self.used_project_catalogue,
        }
    }
}

pub(super) trait ErasedLoader: Send + Sync {
    fn cooked_kind(&self) -> Option<NpakEntryKind>;
    fn request(
        &self,
        server: &mut AssetServer,
        reference: AssetProductRef,
    ) -> Result<AssetHandleId, AssetError>;
    fn read(&self, request: Request, source: &RuntimeAssetSource) -> LoadOutcome<DecodedAsset>;
    #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
    fn prepare_project_reload(
        self: Arc<Self>,
        reference: AssetProductRef,
        handle: AssetHandleId,
        source: &RuntimeAssetSource,
        input: ReloadInput<'_>,
        may_retain: bool,
    ) -> Result<ProjectReloadCandidate, AssetLoadError>;
    fn is_resident(&self, world: &World, handle: AssetHandleId) -> bool;
    fn slot_revision(
        &self,
        world: &World,
        handle: AssetHandleId,
    ) -> Option<crate::AssetSlotRevision>;
    #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
    fn published_slot_matches(
        &self,
        world: &World,
        handle: AssetHandleId,
        slot: &crate::AssetSlotRevision,
    ) -> bool {
        self.slot_revision(world, handle).as_ref() == Some(slot)
    }
}

impl<L: AssetLoader> ErasedLoader for L {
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

    fn read(&self, request: Request, source: &RuntimeAssetSource) -> LoadOutcome<DecodedAsset> {
        prepare_asset_product_inner(
            source,
            request.reference,
            self,
            #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
            None,
        )
        .map(|prepared| prepared.into_publication(request.handle))
    }

    #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
    fn prepare_project_reload(
        self: Arc<Self>,
        reference: AssetProductRef,
        handle: AssetHandleId,
        source: &RuntimeAssetSource,
        input: ReloadInput<'_>,
        may_retain: bool,
    ) -> Result<ProjectReloadCandidate, AssetLoadError> {
        let prepared =
            prepare_asset_product_inner(source, reference, self.as_ref(), Some(input)).result?;
        let may_retain = may_retain && prepared.project_inputs.tracks_import(reference.source_id());
        Ok(Box::new(move |world| {
            if may_retain
                && world
                    .resource::<AssetServer>()
                    .dependency_graph()
                    .dependencies_of(reference)
                    == prepared.dependency_edges()
                && let Some(previous) = world
                    .resource::<Assets<L::Asset>>()
                    .get(Handle::new(handle))
                && catch_asset_load(reference, || {
                    Ok(self.equivalent_on_reload(previous, prepared.value()))
                })?
            {
                return Ok(StagedProjectReload::Retain {
                    handle,
                    inputs: prepared.project_inputs,
                    candidate: Box::new(prepared.value),
                });
            }
            Ok(StagedProjectReload::Publish(
                AssetReloaded {
                    reference,
                    handle,
                    version: world.resource::<AssetStates>().next_version(handle)?,
                },
                prepared.into_publication(handle),
            ))
        }))
    }

    fn is_resident(&self, world: &World, handle: AssetHandleId) -> bool {
        world
            .get_resource::<Assets<L::Asset>>()
            .is_some_and(|assets| assets.contains_id(handle))
    }

    fn slot_revision(
        &self,
        world: &World,
        handle: AssetHandleId,
    ) -> Option<crate::AssetSlotRevision> {
        let assets = world.get_resource::<Assets<L::Asset>>()?;
        assets
            .contains_id(handle)
            .then(|| assets.slot_revision(Handle::new(handle)))
    }
}

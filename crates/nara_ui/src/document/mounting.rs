use std::sync::Arc;
fn next_contract_revision() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

use fret_base::{BaseRuntime, CONTROL_TAGS};
use fret_core::{
    NodeId, PointerFilter, UiTree,
    layout::{EdgeInsets, Length, SafeEdge},
};
use fret_data::{
    BlueprintError, DataStore, PathPrivacy, SurfaceEnvironment,
    runtime::{BundleError, BundleMaterialBinding, BundleMountOptions, FretBundle},
};
#[cfg(any(feature = "fret-source", feature = "fret-authoring"))]
use fret_data::{
    UiBlueprint,
    patch::{CompiledModule, EnvironmentScope, MountOptions},
};
use fret_render::DrawList;

use super::{BundleProgram, DocumentMount, UiDocument, UiDocumentInner};
use crate::{FretHostBindings, UiAssetError, mounted_asset::UiResources};

// Each Fret owner has its own allocation so construction and reload staging can
// move these handles without materializing a large aggregate on the caller's stack.
pub(super) struct DocumentState {
    pub(super) tree: Box<UiTree>,
    pub(super) data: Box<DataStore>,
    controls: Box<BaseRuntime>,
}

impl DocumentState {
    pub(super) fn new() -> Self {
        let mut tree = Box::new(UiTree::new());
        tree.set_cue_capacity(1_024);
        Self {
            tree,
            data: Box::new(DataStore::new()),
            controls: Box::default(),
        }
    }
}

// A password field is now an ordinary string channel in the host ABI. Protect
// its resolved write target before publishing the document to host bindings.
fn secret_paths<'a>(
    tree: &'a UiTree,
    mount: &'a fret_data::runtime::MountedBundle,
) -> impl Iterator<Item = fret_data::PathId> + 'a {
    mount.live_nodes().filter_map(move |node| {
        if !tree.secret_text(node) {
            return None;
        }
        mount
            .write_binding(node, "value")
            .map(|binding| binding.path())
    })
}

pub(super) fn protect_path(
    data: &mut DataStore,
    path: fret_data::PathId,
) -> Result<(), BundleError> {
    let path = data.row_source_path(path);
    if data.privacy(path) != Some(PathPrivacy::Secret)
        && !data.set_privacy(path, PathPrivacy::Secret)
    {
        return Err(BundleError::Mount {
            code: "E410",
            message: "cannot protect a private editor binding",
        });
    }
    Ok(())
}

fn protect_editor_paths(
    tree: &UiTree,
    data: &mut DataStore,
    mount: &fret_data::runtime::MountedBundle,
) -> Result<(), BundleError> {
    for path in secret_paths(tree, mount) {
        protect_path(data, path)?;
    }
    Ok(())
}

// Structural settlement may install a new editor or redirect a write lens.
// Promotion is sticky across unmounts so hidden values stay out of snapshots.
pub(super) fn settle_privacy(
    tree: &UiTree,
    data: &mut DataStore,
    mount: &fret_data::runtime::MountedBundle,
    revision: &mut u64,
) -> Result<(), BlueprintError> {
    let previous = data.privacy_generation();
    let result = protect_editor_paths(tree, data, mount);
    if previous != data.privacy_generation() {
        *revision = next_contract_revision();
    }
    result.map_err(bundle_error)
}

impl BundleProgram {
    pub(crate) fn validate_host_bindings(&self) -> Result<(), UiAssetError> {
        if !self.bindings.externs.is_empty() {
            let externs = self.image.externs()?;
            for name in &self.bindings.externs {
                if !externs.iter().any(|external| external.name() == name) {
                    return Err(UiAssetError::UnknownExtern(name.clone()));
                }
            }
        }
        for name in &self.bindings.actions {
            if self.image.action_descriptor(name).is_none() {
                return Err(UiAssetError::UnknownAction(name.clone()));
            }
        }
        Ok(())
    }

    pub(crate) fn select_template(&self, requested: Option<&str>) -> Result<String, UiAssetError> {
        let mut entries = self.image.entry_names()?;
        entries.retain(|entry| {
            !self
                .internal_row_entries
                .iter()
                .any(|row| row == entry.as_str())
        });
        match requested {
            Some(name) if entries.iter().any(|entry| entry == name) => Ok(name.to_owned()),
            Some(name) => Err(UiAssetError::UnknownTemplate(name.to_owned())),
            None => match entries.as_slice() {
                [only] => Ok(only.to_string()),
                _ => Err(UiAssetError::TemplateRequired),
            },
        }
    }

    fn with_options<T>(
        &self,
        data: &mut DataStore,
        resources: &UiResources,
        environment: Option<SurfaceEnvironment>,
        apply: impl FnOnce(&mut DataStore, BundleMountOptions<'_>) -> Result<T, BundleError>,
    ) -> Result<T, BundleError> {
        let mut extern_paths = Vec::new();
        if !self.bindings.externs.is_empty() {
            for external in self.image.externs()? {
                if !self
                    .bindings
                    .externs
                    .iter()
                    .any(|name| name == external.name())
                {
                    continue;
                }
                extern_paths.push(data.path(external.name()));
            }
        }
        let actions = self
            .bindings
            .actions
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>();
        let fields = self
            .bindings
            .record_fields
            .iter()
            .map(|(&id, names)| (id, names.iter().map(String::as_str).collect::<Vec<_>>()))
            .collect::<Vec<_>>();
        let record_fields = fields
            .iter()
            .map(|(id, names)| (*id, names.as_slice()))
            .collect::<Vec<_>>();
        let materials = material_bindings(data, resources)?;
        apply(
            data,
            BundleMountOptions::default().with(|options| {
                options.extern_paths = &extern_paths;
                options.actions = &actions;
                options.tags = CONTROL_TAGS;
                options.record_fields = &record_fields;
                options.environment = environment;
                options.icons = &resources.icons;
                options.materials = &materials;
                options.capture_properties = true;
            }),
        )
    }
}

impl UiDocument {
    /// Compiles and mounts an inline source blueprint for development.
    #[cfg(any(feature = "fret-source", feature = "fret-authoring"))]
    pub fn new(blueprint: UiBlueprint, template: &str) -> Result<Self, BlueprintError> {
        Self::mount_source(
            DocumentState::new(),
            blueprint.compile(CONTROL_TAGS)?,
            template,
            Arc::default(),
            None,
            None,
        )
    }

    /// Verifies and mounts a named template from a precompiled Fret v1 image.
    ///
    /// Use this in `nara`'s `full-2d` and `full-3d` profiles or with `nara_ui/runtime`.
    /// Declared extern and action names are bound automatically. Use
    /// [`Self::from_fretb_with_bindings`] to allowlist specific names.
    /// Cook carries those bindings and asset links for [`crate::mount_ui_asset`].
    pub fn from_fretb(bytes: &[u8], template: &str) -> Result<Self, BundleError> {
        let bundle = FretBundle::from_fretb(bytes, &Default::default())?;
        Self::from_bundle(&bundle, template)
    }

    /// Mounts a verified Fret image with an independent tree, data store, and declared host names.
    pub fn from_bundle(bundle: &FretBundle, template: &str) -> Result<Self, BundleError> {
        let bindings = FretHostBindings {
            externs: bundle
                .externs()?
                .into_iter()
                .map(|external| external.name().to_owned())
                .collect(),
            actions: bundle
                .actions()
                .into_iter()
                .filter_map(|action| action.name().map(str::to_owned))
                .collect(),
            ..Default::default()
        };
        Self::with_resources(
            BundleProgram {
                image: bundle.clone(),
                bindings: Arc::new(bindings),
                internal_row_entries: Arc::default(),
            },
            template,
            Arc::default(),
        )
    }

    /// Mounts a precompiled image with explicit names for host data and actions.
    /// Every supplied name must match its authored host key in the image. Supply the
    /// bindings the host uses. The host controls path privacy in the data store.
    pub fn from_fretb_with_bindings(
        bytes: &[u8],
        template: &str,
        bindings: FretHostBindings,
    ) -> Result<Self, UiAssetError> {
        let bundle = FretBundle::from_fretb(bytes, &Default::default())?;
        Self::from_bundle_with_bindings(&bundle, template, bindings)
    }

    /// Mounts a template from a verified image with an explicit host allowlist.
    /// Each mount validates the supplied names and owns its tree and data store.
    pub fn from_bundle_with_bindings(
        bundle: &FretBundle,
        template: &str,
        bindings: FretHostBindings,
    ) -> Result<Self, UiAssetError> {
        let program = BundleProgram {
            image: bundle.clone(),
            bindings: Arc::new(bindings),
            internal_row_entries: Arc::default(),
        };
        program.validate_host_bindings()?;
        Ok(Self::with_resources(program, template, Arc::default())?)
    }

    pub(crate) fn with_resources(
        program: BundleProgram,
        template: &str,
        resources: Arc<UiResources>,
    ) -> Result<Self, BundleError> {
        Self::mount_bundle(DocumentState::new(), program, template, resources, None)
    }

    pub(super) fn mount_bundle(
        mut state: DocumentState,
        program: BundleProgram,
        template: &str,
        resources: Arc<UiResources>,
        environment: Option<SurfaceEnvironment>,
    ) -> Result<Self, BundleError> {
        let mount =
            program.with_options(&mut state.data, &resources, environment, |data, options| {
                program
                    .image
                    .mount(template, &mut state.tree, data, options)
                    .map(Box::new)
            })?;
        protect_editor_paths(&state.tree, &mut state.data, &mount)?;
        state
            .controls
            .attach_bundle(&mut state.tree, &mut state.data, &mount)?;
        let mut mount = mount;
        state
            .controls
            .flush_bundle(&mut state.tree, &mut state.data, &mut mount)?;
        protect_editor_paths(&state.tree, &mut state.data, &mount)?;
        configure_root(&mut state.tree, mount.root()).map_err(|_| BundleError::Mount {
            code: "E410",
            message: "could not configure document root",
        })?;
        Ok(Self::from_mount(
            state,
            DocumentMount::Bundle { program, mount },
            template,
            resources,
        ))
    }

    #[cfg(any(feature = "fret-source", feature = "fret-authoring"))]
    pub(super) fn mount_source(
        mut state: DocumentState,
        program: Arc<CompiledModule>,
        template: &str,
        resources: Arc<UiResources>,
        namespace: Option<fret_data::MountId>,
        environment: Option<SurfaceEnvironment>,
    ) -> Result<Self, BlueprintError> {
        let options = MountOptions::default().with(|options| {
            options.namespace = namespace;
            options.track_changes = true;
            options.environment =
                environment.map_or(EnvironmentScope::Surface, EnvironmentScope::Initial);
        });
        let materials = material_bindings(&mut state.data, &resources).map_err(bundle_error)?;
        let mut mount = Box::new(program.mount_with_admission(
            &mut state.tree,
            &mut state.data,
            template,
            options.with_materials(materials),
        )?);
        protect_editor_paths(&state.tree, &mut state.data, &mount).map_err(bundle_error)?;
        state
            .controls
            .attach(&mut state.tree, &mut state.data, &mount)?;
        state
            .controls
            .flush(&mut state.tree, &mut state.data, &mut mount)?;
        protect_editor_paths(&state.tree, &mut state.data, &mount).map_err(bundle_error)?;
        configure_root(&mut state.tree, mount.root())?;
        Ok(Self::from_mount(
            state,
            DocumentMount::Source(mount),
            template,
            resources,
        ))
    }

    fn from_mount(
        state: DocumentState,
        mount: DocumentMount,
        template: &str,
        resources: Arc<UiResources>,
    ) -> Self {
        let draw_list = DrawList::new();
        let mut document = Self {
            inner: Box::new(UiDocumentInner {
                observation: Default::default(),
                collections: Default::default(),
                contract_revision: next_contract_revision(),
                tree: state.tree,
                data: state.data,
                controls: state.controls,
                mount: Some(mount),
                template: template.into(),
                text: Default::default(),
                paint: Default::default(),
                draw_fingerprint: draw_list.fingerprint(),
                draw_list,
                scratch_draw_list: DrawList::new(),
                scratch_synced: true,
                prepared: None,
                clock: fret_core::FrameClockSample {
                    frame_epoch: 0,
                    dt_seconds: 0.0,
                    monotonic_ns: 0,
                },
                #[cfg(feature = "wgpu")]
                consumed_extraction: None,
                prepared_revision: 0,
                layout_revision: 0,
                prepared_inputs: (0, 0),
                resources: Arc::clone(&resources),
                installed_faces: Default::default(),
                registered_fonts: Vec::new(),
                language: None,
                input_handler: None,
                #[cfg(feature = "debug-hud")]
                inspection: None,
                #[cfg(feature = "wgpu")]
                atlas_regions: Default::default(),
                #[cfg(feature = "wgpu")]
                atlas_scratch: Default::default(),
                #[cfg(feature = "wgpu")]
                sprite_resources: Default::default(),
            }),
        };
        document.install_fonts(&resources);
        document
    }

    /// Applies a validated source blueprint, retaining state for surviving nodes.
    #[cfg(any(feature = "fret-source", feature = "fret-authoring"))]
    pub fn patch(&mut self, blueprint: UiBlueprint) -> Result<(), BlueprintError> {
        let inner = &mut self.inner;
        let Some(DocumentMount::Source(mount)) = inner.mount.as_mut() else {
            return Err(BlueprintError::new(
                Default::default(),
                "source patches require a source-mounted document",
            ));
        };
        inner
            .controls
            .reload(&mut inner.tree, &mut inner.data, mount, blueprint)?;
        protect_editor_paths(&inner.tree, &mut inner.data, mount).map_err(bundle_error)?;
        inner.contract_revision = next_contract_revision();
        Ok(())
    }

    pub(crate) fn bundle_candidate(
        &self,
        program: BundleProgram,
        resources: &Arc<UiResources>,
    ) -> Result<Self, UiAssetError> {
        let mut candidate = self.detached()?;
        candidate.reload_bundle(program, Arc::clone(resources))?;
        Ok(candidate)
    }

    pub(crate) fn reload_bundle(
        &mut self,
        next: BundleProgram,
        resources: Arc<UiResources>,
    ) -> Result<(), UiAssetError> {
        let inner = &mut self.inner;
        let Some(DocumentMount::Bundle { program, mount }) = inner.mount.as_mut() else {
            return Err(BundleError::Mount {
                code: "E410",
                message: "binary patches require a bundle-mounted document",
            }
            .into());
        };
        next.select_template(Some(&inner.template))?;
        next.with_options(&mut inner.data, &resources, None, |data, options| {
            inner.controls.reload_bundle(
                &mut inner.tree,
                data,
                mount,
                &next.image,
                &inner.template,
                options,
            )
        })?;
        protect_editor_paths(&inner.tree, &mut inner.data, mount)?;
        inner.contract_revision = next_contract_revision();
        *program = next;
        self.replace_resources(resources);
        Ok(())
    }
}

pub(super) fn bundle_error(error: BundleError) -> BlueprintError {
    BlueprintError::new(Default::default(), error.to_string())
}

pub(crate) fn material_path(data: &mut DataStore, name: &str) -> fret_data::PathId {
    data.path(&format!("nara.material/{name}"))
}

fn material_bindings(
    data: &mut DataStore,
    resources: &UiResources,
) -> Result<Vec<BundleMaterialBinding>, BundleError> {
    resources
        .shaders
        .keys()
        .map(|name| {
            let path = material_path(data, name);
            BundleMaterialBinding::new(name.as_str(), path, &[]).map_err(|_| BundleError::Mount {
                code: "E410",
                message: "invalid document material binding",
            })
        })
        .collect()
}

fn configure_root(tree: &mut UiTree, root: NodeId) -> Result<(), BlueprintError> {
    tree.node_mut(root)
        .and_then(|mut root| {
            root.edit_style(|style| {
                style.pointer_filter = PointerFilter::IgnoreSelf;
                style.padding = EdgeInsets {
                    left: Some(Length::SafeInset(SafeEdge::Left, 0.0)),
                    top: Length::SafeInset(SafeEdge::Top, 0.0),
                    right: Some(Length::SafeInset(SafeEdge::Right, 0.0)),
                    bottom: Length::SafeInset(SafeEdge::Bottom, 0.0),
                    ..EdgeInsets::ZERO
                };
            })
        })
        .map(|_| ())
        .map_err(|error| BlueprintError::new(Default::default(), error.to_string()))
}

impl UiDocument {
    pub(crate) fn contract_revision(&self) -> u64 {
        self.inner.contract_revision
    }
    /// Reflect the public Fret host bus. Local state, tokens and private paths stay inside Fret.
    pub fn host_contract(&self) -> crate::UiDataSource {
        let mut contract = crate::UiDataSource::default();
        match self.inner.mount() {
            DocumentMount::Bundle { program, .. } => {
                contract.paths.extend(
                    program
                        .image
                        .externs()
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|e| program.bindings.externs.iter().any(|name| name == e.name()))
                        .map(|e| e.name().to_owned()),
                );
                contract.actions.extend(
                    program
                        .image
                        .actions()
                        .into_iter()
                        .filter_map(|a| a.name().map(str::to_owned))
                        .filter(|name| program.bindings.actions.contains(name)),
                );
            }
            #[cfg(any(feature = "fret-source", feature = "fret-authoring"))]
            DocumentMount::Source(mount) => {
                let module = mount.module().expect("source module");
                contract.paths.extend(
                    module
                        .public_bundle_externs()
                        .unwrap_or_default()
                        .into_iter()
                        .map(|(name, _, _)| name.to_owned()),
                );
                contract.actions.extend(
                    module
                        .bundle_actions()
                        .into_iter()
                        .filter_map(|a| a.name().map(str::to_owned)),
                );
            }
        }
        contract.paths.retain(|name| {
            self.data()
                .find_path(name)
                .and_then(|path| self.data().privacy(path))
                != Some(PathPrivacy::Secret)
        });
        contract
    }
}

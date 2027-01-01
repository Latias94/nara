use std::{
    fmt,
    sync::{Mutex, PoisonError},
    task::{Context, Poll, Waker},
    time::Duration,
};

use nara_app::{
    App, CoreStage, FrameCleanup, FrameCleanupSet, FrameIntent, FrameIntentSet, PluginError,
    RealTime,
};
use nara_asset::{
    AssetError, AssetLease, AssetLoadError, AssetProductRef, AssetResolver, AssetServer, AssetSlot,
    AssetSlotRevision, AssetStates, Assets, Handle, LoadState, RuntimeAssetRequest,
    SegmentCancellation, SegmentError,
};
use nara_core::AssetId;
use nara_ecs::{
    Component, Entity, IntoScheduleConfigs, NonSendMut, Query, Res, ResMut,
    bevy_ecs::{
        entity_disabling::Disabled,
        query::{Allow, Has},
    },
};
use nara_input::InputSet;
use nara_render_core::{RenderTarget, view::RenderExtractSet};
use nara_scene::spatial::SpatialExtractSet;

use crate::{
    Ui, UiAssetError, UiDocument, UiDocumentAsset, UiId, UiSurfaceMode, binding, mounted_asset,
};

/// Mount state for an entity-owned UI document.
#[derive(Debug)]
#[non_exhaustive]
pub enum UiOverlayStatus {
    Pending,
    Mounted,
    Failed(UiOverlayError),
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum UiOverlayError {
    #[error("the mounted UI document was retired and has no reloadable source")]
    DocumentRetired,
    #[error("could not request the UI document: {0}")]
    Request(#[source] AssetError),
    #[error("could not load the UI document: {message}")]
    Load { message: String },
    #[error("could not mount the UI document: {0}")]
    Mount(#[source] UiAssetError),
    #[error("could not prefetch UI product {reference}: {source}")]
    Prefetch {
        reference: AssetProductRef,
        #[source]
        source: AssetLoadError,
    },
}

#[derive(Debug)]
enum OverlaySource {
    Ready(UiDocument),
    Asset {
        slot: AssetSlot<UiDocumentAsset>,
        template: String,
        failed: Option<(Handle<UiDocumentAsset>, AssetSlotRevision)>,
        prefetch: Option<Box<OverlayPrefetch>>,
    },
}

struct OverlayPrefetch {
    reference: AssetProductRef,
    generation: u64,
    job: Mutex<Option<RuntimeAssetRequest<'static>>>,
    cancellation: SegmentCancellation,
    retry_at: Option<Duration>,
    retry_step: u32,
    lease: Option<AssetLease>,
}

impl fmt::Debug for OverlayPrefetch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OverlayPrefetch")
            .field("reference", &self.reference)
            .finish_non_exhaustive()
    }
}

impl OverlayPrefetch {
    fn new(server: &AssetServer, reference: AssetProductRef) -> Self {
        let cancellation = SegmentCancellation::default();
        Self {
            reference,
            generation: server.runtime_source_generation(),
            job: Mutex::new(Some(Box::pin(
                server.prefetch_product(reference, cancellation.clone()),
            ))),
            cancellation,
            retry_at: None,
            retry_step: 0,
            lease: Some(server.acquire_lease(reference)),
        }
    }

    fn poll(&mut self, server: &AssetServer, now: Duration) -> Option<Result<(), AssetLoadError>> {
        let job = self.job.get_mut().unwrap_or_else(PoisonError::into_inner);
        if self.retry_at.is_some_and(|retry_at| now >= retry_at) {
            self.retry_at = None;
            self.lease = Some(server.acquire_lease(self.reference));
            *job = Some(Box::pin(
                server.prefetch_product(self.reference, self.cancellation.clone()),
            ));
        }
        let Poll::Ready(result) = job
            .as_mut()?
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
        else {
            return None;
        };
        *job = None;
        if let Err(error) = &result {
            // Release the transitive dependency lease on failure (including terminal errors
            // and retry backoff windows); retries re-acquire a fresh lease when starting.
            self.lease = None;
            if matches!(
                error,
                AssetLoadError::Segment(
                    SegmentError::Transport(_)
                        | SegmentError::HttpResponse
                        | SegmentError::Budget { .. }
                        | SegmentError::Allocation
                        | SegmentError::Cancelled
                ) | AssetLoadError::Io(_)
                    | AssetLoadError::ReadProduct { .. }
                    | AssetLoadError::NotResident { .. }
            ) {
                let delay = Duration::from_millis(100) * (1 << self.retry_step);
                self.retry_at = Some(now.saturating_add(delay));
                self.retry_step = (self.retry_step + 1).min(5);
            }
        }
        Some(result)
    }
}

impl Drop for OverlayPrefetch {
    fn drop(&mut self) {
        self.cancellation.cancel();
    }
}

/// An entity-owned screen overlay. Spawn it from any ECS system with `Commands::spawn`.
/// The UI plugin mounts its document and retires it when the component is removed, replaced,
/// or despawned. Hiding or disabling the entity keeps the document and its retained state.
#[derive(Debug, Component)]
pub struct UiOverlay {
    id: UiId,
    source: Option<OverlaySource>,
    status: UiOverlayStatus,
    pub target: RenderTarget,
    pub visible: bool,
    /// Higher orders paint later and receive input first. Equal orders use mount order.
    pub order: i32,
}

impl UiOverlay {
    #[must_use]
    pub fn new(document: UiDocument) -> Self {
        Self::pending(OverlaySource::Ready(document))
    }

    /// Mounts the named public template once the document handle is resident.
    #[must_use]
    pub fn from_document(handle: Handle<UiDocumentAsset>, template: impl Into<String>) -> Self {
        Self::from_slot(AssetSlot::Handle(handle), template.into())
    }

    /// Requests the primary cooked product and mounts its named public template when ready.
    #[must_use]
    pub fn from_asset(id: AssetId, template: impl Into<String>) -> Self {
        Self::from_slot(
            AssetSlot::Product(AssetProductRef::primary(id)),
            template.into(),
        )
    }

    fn from_slot(slot: AssetSlot<UiDocumentAsset>, template: String) -> Self {
        Self::pending(OverlaySource::Asset {
            slot,
            template,
            failed: None,
            prefetch: None,
        })
    }

    fn pending(source: OverlaySource) -> Self {
        Self {
            id: UiId::allocate(),
            source: Some(source),
            status: UiOverlayStatus::Pending,
            target: RenderTarget::PrimaryWindow,
            visible: true,
            order: 0,
        }
    }

    fn mount_pending(
        &mut self,
        ui: &mut Ui,
        mode: UiSurfaceMode,
        server: &mut AssetServer,
        assets: &Assets<UiDocumentAsset>,
        states: &AssetStates,
        now: Duration,
    ) -> bool {
        let Some(pending) = self.source.take() else {
            return false;
        };
        match pending {
            OverlaySource::Ready(document) => {
                ui.mount_at(self.id, document, mode, None);
                self.status = UiOverlayStatus::Mounted;
            }
            OverlaySource::Asset {
                slot,
                template,
                mut failed,
                mut prefetch,
            } => {
                if prefetch
                    .as_ref()
                    .is_some_and(|job| job.generation != server.runtime_source_generation())
                {
                    prefetch = None;
                    self.status = UiOverlayStatus::Pending;
                }
                match AssetResolver::request_from(&slot, server, Some(states), Some(assets), false)
                {
                    Ok(Some(handle)) if assets.get(handle).is_some() => {
                        prefetch = None;
                        let attempt = (handle, assets.slot_revision(handle));
                        if failed.as_ref() != Some(&attempt) {
                            match mounted_asset::instantiate(assets, handle, Some(&template)) {
                                Ok((document, asset)) => {
                                    ui.mount_at(self.id, document, mode, Some(asset));
                                    self.status = UiOverlayStatus::Mounted;
                                    failed = None;
                                }
                                Err(error) => {
                                    failed = Some(attempt);
                                    self.fail(&template, UiOverlayError::Mount(error));
                                }
                            }
                        }
                    }
                    Ok(Some(handle)) => {
                        match states.state(handle.id()).map(|state| state.load_state()) {
                            Some(LoadState::NotResident { reference }) => {
                                if prefetch
                                    .as_ref()
                                    .is_none_or(|job| job.reference != *reference)
                                {
                                    prefetch =
                                        Some(Box::new(OverlayPrefetch::new(server, *reference)));
                                    self.status = UiOverlayStatus::Pending;
                                }
                                if let Some(result) =
                                    prefetch.as_mut().and_then(|job| job.poll(server, now))
                                {
                                    match result {
                                        Ok(()) => self.status = UiOverlayStatus::Pending,
                                        Err(source) => self.fail(
                                            &template,
                                            UiOverlayError::Prefetch {
                                                reference: *reference,
                                                source,
                                            },
                                        ),
                                    }
                                }
                            }
                            Some(LoadState::Failed { message }) => {
                                prefetch = None;
                                if !matches!(self.mount_error(), Some(UiOverlayError::Load { message: previous }) if previous == message)
                                {
                                    self.fail(
                                        &template,
                                        UiOverlayError::Load {
                                            message: message.clone(),
                                        },
                                    );
                                }
                            }
                            _ if prefetch.is_none() => self.status = UiOverlayStatus::Pending,
                            _ => {}
                        }
                    }
                    Ok(None) => {}
                    Err(error) => {
                        prefetch = None;
                        if !matches!(self.mount_error(), Some(UiOverlayError::Request(previous)) if previous == &error)
                        {
                            self.fail(&template, UiOverlayError::Request(error));
                        }
                    }
                }
                self.source = Some(OverlaySource::Asset {
                    slot,
                    template,
                    failed,
                    prefetch,
                });
            }
        }
        matches!(self.status, UiOverlayStatus::Mounted)
    }

    fn fail(&mut self, template: &str, error: UiOverlayError) {
        tracing::error!(ui = ?self.id, template, %error, "UI overlay mount failed");
        self.status = UiOverlayStatus::Failed(error);
    }

    #[must_use]
    pub const fn status(&self) -> &UiOverlayStatus {
        &self.status
    }

    /// The current mount or prefetch error. A transient prefetch failure remains
    /// visible while the overlay retries with backoff.
    #[must_use]
    pub const fn mount_error(&self) -> Option<&UiOverlayError> {
        match &self.status {
            UiOverlayStatus::Failed(error) => Some(error),
            _ => None,
        }
    }

    /// The document's identity, available before the entity is mounted for binding registration.
    #[must_use]
    pub const fn id(&self) -> UiId {
        self.id
    }

    #[must_use]
    pub fn with_target(mut self, target: RenderTarget) -> Self {
        self.target = target;
        self
    }

    #[must_use]
    pub fn with_visible(mut self, visible: bool) -> Self {
        self.visible = visible;
        self
    }

    #[must_use]
    pub fn with_order(mut self, order: i32) -> Self {
        self.order = order;
        self
    }
}

/// Extract ordering for asset requests and overlay mounting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, nara_ecs::SystemSet)]
pub enum UiExtractSet {
    SyncOverlays,
}

pub(crate) fn install(app: &mut App) -> Result<&mut App, PluginError> {
    // An overlay-only host can omit both camera plugins. In that case there is no
    // camera collector to order canvas resolution after the exclusive spatial handoff.
    app.configure_sets(
        CoreStage::Extract,
        nara_render_core::CameraCanvasSet::Resolve
            .after(nara_scene::spatial::SpatialSet::ExtractPropagate),
    )?
    .add_systems(CoreStage::First, sync_overlays.before(InputSet::RouteUi))?
    .add_systems(
        FrameIntent,
        sync_overlays
            .run_if(binding::is_exact_step)
            .before(InputSet::RouteUi)
            .in_set(FrameIntentSet::Prepare),
    )?
    .add_systems(
        CoreStage::Extract,
        sync_overlays
            .in_set(UiExtractSet::SyncOverlays)
            .in_set(SpatialExtractSet::PublishViews)
            .after(RenderExtractSet::Views)
            .before(mounted_asset::patch_bundles),
    )?
    .add_systems(
        FrameCleanup,
        sync_overlays
            .run_if(binding::is_exact_step)
            .in_set(FrameCleanupSet::Prepare)
            .before(crate::WorldHudSyncSet),
    )
}

pub(crate) fn sync_overlays(
    mut ui: NonSendMut<Ui>,
    mut overlays: Query<(Entity, &mut UiOverlay, Has<Disabled>), Allow<Disabled>>,
    mut server: ResMut<AssetServer>,
    assets: Res<Assets<UiDocumentAsset>>,
    states: Res<AssetStates>,
    real: Res<RealTime>,
) {
    let mut mounts = std::mem::take(&mut ui.overlay_mounts);
    mounts.retain(|&entity, id| {
        let keep = overlays
            .get(entity)
            .is_ok_and(|(_, overlay, _)| overlay.id == *id);
        if !keep {
            ui.unmount(*id);
        }
        keep
    });
    for (entity, mut overlay, disabled) in &mut overlays {
        let id = overlay.id;
        let mode = UiSurfaceMode::ScreenOverlay {
            target: overlay.target,
        };
        if matches!(overlay.status, UiOverlayStatus::Mounted) && !ui.set_surface(id, mode) {
            mounts.remove(&entity);
            overlay.status = if overlay.source.is_some() {
                UiOverlayStatus::Pending
            } else {
                UiOverlayStatus::Failed(UiOverlayError::DocumentRetired)
            };
        }
        if !matches!(overlay.status, UiOverlayStatus::Mounted) {
            if overlay.source.is_none()
                || !overlay.mount_pending(
                    &mut ui,
                    mode,
                    &mut server,
                    &assets,
                    &states,
                    real.elapsed(),
                )
            {
                continue;
            }
            mounts.insert(entity, id);
        }
        if let Some(surface) = ui.surfaces.borrow_mut().get_mut(&id) {
            surface.overlay_z_order = overlay.order;
            surface.world.visible = overlay.visible && !disabled;
            if !surface.world.visible {
                surface.presented = None;
                #[cfg(feature = "wgpu")]
                {
                    surface.screen_owner = None;
                }
            }
        }
    }
    ui.overlay_mounts = mounts;
}

#[cfg(test)]
#[path = "../tests/unit/ui_overlay.rs"]
mod tests;

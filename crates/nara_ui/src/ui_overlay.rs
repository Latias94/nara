use std::{
    fmt,
    sync::{Mutex, PoisonError},
    task::{Context, Poll, Waker},
};

use nara_app::{
    App, CoreStage, FrameCleanup, FrameCleanupSet, FrameIntent, FrameIntentSet, PluginError,
};
use nara_asset::{
    AssetLease, AssetProductRef, AssetResolver, AssetServer, AssetSlot, AssetSlotRevision,
    AssetStates, Assets, Handle, RuntimeAssetRequest, SegmentCancellation,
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
use nara_render_core::RenderTarget;

use crate::{Ui, UiDocument, UiDocumentAsset, UiId, UiSurfaceMode, binding, mounted_asset};

#[derive(Debug)]
enum PendingDocument {
    Ready(UiDocument),
    Asset {
        slot: AssetSlot<UiDocumentAsset>,
        template: String,
        failed: Option<(Handle<UiDocumentAsset>, AssetSlotRevision)>,
        prefetch: Option<OverlayPrefetch>,
    },
}

struct OverlayPrefetch {
    reference: AssetProductRef,
    generation: u64,
    job: Mutex<Option<RuntimeAssetRequest<'static>>>,
    _lease: AssetLease,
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
        Self {
            reference,
            generation: server.runtime_source_generation(),
            job: Mutex::new(Some(Box::pin(
                server.prefetch_product(reference, SegmentCancellation::default()),
            ))),
            _lease: server.acquire_lease(reference),
        }
    }

    fn poll(&mut self) {
        let job = self.job.get_mut().unwrap_or_else(PoisonError::into_inner);
        if let Some(future) = job.as_mut()
            && let Poll::Ready(result) = future
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
        {
            // Keep the product leased until typed loading finishes. A failed request may
            // still become resident through another consumer or a replacement mount.
            let _ = result;
            *job = None;
        }
    }
}

/// An entity-owned screen overlay. Spawn it from any ECS system with `Commands::spawn`.
/// The UI plugin mounts its document and retires it when the component is removed, replaced,
/// or despawned. Hiding or disabling the entity keeps the document and its retained state.
#[derive(Debug, Component)]
pub struct UiOverlay {
    id: UiId,
    pending: Option<PendingDocument>,
    pub target: RenderTarget,
    pub visible: bool,
    /// Higher orders paint later and receive input first. Equal orders use mount order.
    pub order: i32,
}

impl UiOverlay {
    #[must_use]
    pub fn new(document: UiDocument) -> Self {
        Self::pending(PendingDocument::Ready(document))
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
        Self::pending(PendingDocument::Asset {
            slot,
            template,
            failed: None,
            prefetch: None,
        })
    }

    fn pending(source: PendingDocument) -> Self {
        Self {
            id: UiId::allocate(),
            pending: Some(source),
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
    ) -> bool {
        let Some(pending) = self.pending.take() else {
            return false;
        };
        match pending {
            PendingDocument::Ready(document) => ui.mount_at(self.id, document, mode),
            PendingDocument::Asset {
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
                }
                if let Ok(Some(handle)) =
                    AssetResolver::request_from(&slot, server, Some(states), Some(assets), false)
                {
                    if assets.get(handle).is_some() {
                        prefetch = None;
                        let attempt = (handle, assets.slot_revision(handle));
                        if failed.as_ref() != Some(&attempt) {
                            match mounted_asset::instantiate(assets, handle, Some(&template)) {
                                Ok((document, asset)) => {
                                    ui.mount_at(self.id, document, mode);
                                    ui.surfaces.borrow_mut().get_mut(&self.id).unwrap().asset =
                                        Some(asset);
                                    return true;
                                }
                                Err(_) => failed = Some(attempt),
                            }
                        }
                    } else if let Some(reference) = states
                        .state(handle.id())
                        .and_then(|state| state.deferred_product())
                    {
                        if prefetch
                            .as_ref()
                            .is_none_or(|job| job.reference != reference)
                        {
                            prefetch = Some(OverlayPrefetch::new(server, reference));
                        }
                        if let Some(job) = &mut prefetch {
                            job.poll();
                        }
                    }
                }
                self.pending = Some(PendingDocument::Asset {
                    slot,
                    template,
                    failed,
                    prefetch,
                });
                return false;
            }
        }
        true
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

pub(crate) fn install(app: &mut App) -> Result<&mut App, PluginError> {
    app.add_systems(CoreStage::First, sync_overlays.before(InputSet::RouteUi))?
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
                .before(mounted_asset::patch_bundles)
                .before(binding::UiBindingSet),
        )?
        .add_systems(
            FrameCleanup,
            sync_overlays
                .run_if(binding::is_exact_step)
                .before(binding::UiBindingSet)
                .in_set(FrameCleanupSet::Prepare),
        )
}

fn sync_overlays(
    mut ui: NonSendMut<Ui>,
    mut overlays: Query<(Entity, &mut UiOverlay, Has<Disabled>), Allow<Disabled>>,
    mut server: ResMut<AssetServer>,
    assets: Res<Assets<UiDocumentAsset>>,
    states: Res<AssetStates>,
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
        if overlay.pending.is_some()
            && overlay.mount_pending(&mut ui, mode, &mut server, &assets, &states)
        {
            mounts.insert(entity, id);
        }
        ui.set_surface(id, mode);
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

use nara_app::{
    App, CoreStage, FrameCleanup, FrameCleanupSet, FrameIntent, FrameIntentSet, PluginError,
};
use nara_ecs::{
    Component, Entity, IntoScheduleConfigs, NonSendMut, Query,
    bevy_ecs::{
        entity_disabling::Disabled,
        query::{Allow, Has},
    },
};
use nara_input::InputSet;
use nara_render_core::RenderTarget;

use crate::{Ui, UiDocument, UiId, UiSurfaceMode, binding, mounted_asset};

/// An entity-owned screen overlay. Spawn it from any ECS system with `Commands::spawn`.
/// The UI plugin mounts its document and retires it when the component is removed, replaced,
/// or despawned. Hiding or disabling the entity keeps the document and its retained state.
#[derive(Debug, Component)]
pub struct UiOverlay {
    id: UiId,
    document: Option<UiDocument>,
    pub target: RenderTarget,
    pub visible: bool,
    /// Higher orders paint later and receive input first. Equal orders use mount order.
    pub order: i32,
}

impl UiOverlay {
    #[must_use]
    pub fn new(document: UiDocument) -> Self {
        Self {
            id: UiId::allocate(),
            document: Some(document),
            target: RenderTarget::PrimaryWindow,
            visible: true,
            order: 0,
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
        if overlay.document.is_some() {
            let document = overlay
                .document
                .take()
                .expect("unmounted overlay has a document");
            ui.mount_at(id, document, mode);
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

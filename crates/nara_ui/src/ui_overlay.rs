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
mod tests {
    use std::time::Duration;

    use nara_asset::AssetPlugin;
    use nara_ecs::{Commands, ResMut, Resource, SystemResult};
    use nara_input::InputPlugin;
    use nara_window::WindowId;

    use super::*;
    use crate::{
        UiPlugin, UiValue,
        binding::{UiBindable, UiBindingAppExt},
        parse_blueprint,
    };

    fn document() -> UiDocument {
        UiDocument::new(
            parse_blueprint("@fret(1)\ntemplate Hud { box }").unwrap(),
            "Hud",
        )
        .unwrap()
    }

    #[derive(Resource, Default)]
    struct Mounted(Option<(Entity, UiId)>);

    #[test]
    fn commands_mount_retarget_hide_replace_and_despawn_an_overlay() {
        let mut app = App::new();
        app.add_plugins((AssetPlugin, InputPlugin, UiPlugin))
            .unwrap();
        app.init_resource::<Mounted>()
            .unwrap()
            .add_systems(
                CoreStage::Update,
                |mut commands: Commands, mut mounted: ResMut<Mounted>| -> SystemResult {
                    if mounted.0.is_none() {
                        let overlay = UiOverlay::new(document()).with_order(4);
                        let id = overlay.id();
                        mounted.0 = Some((commands.spawn(overlay).id(), id));
                    }
                    Ok(())
                },
            )
            .unwrap();
        app.update_with_delta(Duration::ZERO).unwrap();
        let (entity, id) = app.world().resource::<Mounted>().0.unwrap();
        let ui = app.world().non_send::<Ui>();
        assert_eq!(
            ui.surface_mode(id),
            Some(UiSurfaceMode::ScreenOverlay {
                target: RenderTarget::PrimaryWindow
            })
        );
        assert_eq!(ui.overlay_z_order(id), 4);

        let target = RenderTarget::Window(WindowId::new(2));
        let world = app.world_mut().unwrap();
        world.entity_mut(entity).insert(Disabled);
        world.get_mut::<UiOverlay>(entity).unwrap().target = target;
        app.update_with_delta(Duration::ZERO).unwrap();
        let ui = app.world().non_send::<Ui>();
        assert_eq!(
            ui.surface_mode(id),
            Some(UiSurfaceMode::ScreenOverlay { target })
        );
        assert!(!ui.surfaces.borrow()[&id].world.visible);
        assert!(ui.document(id).is_some());

        let updated = UiOverlay::new(document());
        let replacement = updated.id();
        app.world_mut()
            .unwrap()
            .entity_mut(entity)
            .remove::<Disabled>()
            .insert(updated);
        app.step_fixed(Duration::from_millis(16)).unwrap();
        let ui = app.world().non_send::<Ui>();
        assert!(ui.document(id).is_none());
        assert!(ui.document(replacement).is_some());
        app.world_mut().unwrap().despawn(entity);
        app.update_with_delta(Duration::ZERO).unwrap();
        assert!(app.world().non_send::<Ui>().document(replacement).is_none());
    }

    #[test]
    fn overlay_can_register_derived_bindings_before_mounting() {
        #[derive(UiBindable, Resource)]
        struct Readout {
            score: i32,
        }

        let mut app = App::new();
        app.add_plugins((AssetPlugin, InputPlugin, UiPlugin))
            .unwrap();
        let overlay = UiOverlay::new(document());
        let id = overlay.id();
        app.world_mut().unwrap().spawn(overlay);
        app.insert_resource(Readout { score: 42 })
            .unwrap()
            .bind_ui_resource::<Readout>(id, "hud")
            .unwrap();
        app.step_fixed(Duration::from_millis(16)).unwrap();
        let ui = app.world().non_send::<Ui>();
        let doc = ui.document(id).unwrap();
        let score = doc.data().find_path("hud.score").unwrap();
        assert_eq!(doc.data().get(score), Some(&UiValue::I64(42)));
    }
}

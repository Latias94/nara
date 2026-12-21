use nara_app::{App, CoreStage, FrameCleanup, FrameCleanupSet, PluginError};
use nara_asset::{
    AssetResolver, AssetServer, AssetSlot, AssetSlotRevision, AssetStates, Assets, Handle,
};
use nara_core::{Affine3A, Vec2};
use nara_ecs::{
    Commands, Component, Entity, IntoScheduleConfigs, NonSendMut, Query, Res, ResMut, Resource,
    With, Without,
    bevy_ecs::{
        entity::{ComponentCloneCtx, SourceComponent},
        entity_disabling::Disabled,
        lifecycle::HookContext,
        query::{Allow, Has},
        world::DeferredWorld,
    },
};
use nara_render_core::Extent2d;
use nara_render_data::CameraPresentationPoses3d;
#[cfg(feature = "wgpu")]
use nara_render_data::RenderLayers;
use nara_scene::spatial::{GlobalTransform, InheritedVisibility, SpatialExtractSet};

use crate::{
    Ui, UiAssetError, UiDocumentAsset, UiId, UiSurfaceMode, mounted_asset,
    ui_overlay::sync_overlays,
};

pub use nara_render_data::{WorldUi3d, WorldUiBillboard, WorldUiResolution, WorldUiSource};

#[cfg(feature = "wgpu")]
mod billboard;
#[cfg(feature = "wgpu")]
pub(crate) use billboard::{BillboardCamera, billboard_transform};

#[derive(Debug, Clone, PartialEq, Eq)]
enum LiveSource {
    Mounted(UiId),
    Document {
        handle: Handle<UiDocumentAsset>,
        template: Option<String>,
    },
}

/// Runtime companion for a [`WorldUi3d`]. Authored panels resolve their source by product ID.
#[derive(Debug, Default, Clone, Component)]
#[component(on_discard = discard_mount, clone_behavior = Custom(clone_document_mount))]
pub struct WorldUiMount(Option<LiveSource>);

impl WorldUiMount {
    /// Transfers an existing UI mount to a world panel.
    pub fn from_ui_id(id: UiId, size_meters: Vec2, resolution: Extent2d) -> (WorldUi3d, Self) {
        (
            Self::panel(size_meters, resolution),
            Self(Some(LiveSource::Mounted(id))),
        )
    }

    /// Instantiates the sole public template from a live handle once it is resident.
    pub fn from_document(
        handle: Handle<UiDocumentAsset>,
        size_meters: Vec2,
        resolution: Extent2d,
    ) -> (WorldUi3d, Self) {
        (
            Self::panel(size_meters, resolution),
            Self(Some(LiveSource::Document {
                handle,
                template: None,
            })),
        )
    }

    /// Selects a public template for a live document handle.
    #[must_use]
    pub fn with_template(mut self, name: impl Into<String>) -> Self {
        if let Some(LiveSource::Document { template, .. }) = &mut self.0 {
            *template = Some(name.into());
        }
        self
    }

    fn panel(size_meters: Vec2, resolution: Extent2d) -> WorldUi3d {
        WorldUi3d::new(
            WorldUiSource::External,
            size_meters,
            WorldUiResolution {
                width: resolution.width,
                height: resolution.height,
            },
        )
    }
}

fn clone_document_mount(source: &SourceComponent, context: &mut ComponentCloneCtx) {
    let cloned = match source.read::<WorldUiMount>() {
        Some(WorldUiMount(Some(document @ LiveSource::Document { .. }))) => {
            WorldUiMount(Some(document.clone()))
        }
        _ => WorldUiMount::default(),
    };
    context.write_target_component(cloned);
}

pub(crate) struct MountedWorldSurface {
    source: LiveSource,
    last: Option<PanelSnapshot>,
    #[cfg(test)]
    sync_count: usize,
    pub(crate) id: Option<UiId>,
    pub(crate) error: Option<(AssetSlotRevision, UiAssetError)>,
}

struct PanelSnapshot {
    panel: WorldUi3d,
    spatial: Option<(Affine3A, bool)>,
    mode: UiSurfaceMode,
    revision: u64,
}

#[derive(Default, Resource)]
struct DiscardedMounts(Vec<UiId>);

fn discard_mount(mut world: DeferredWorld<'_>, context: HookContext) {
    let id = world
        .get::<WorldUiMount>(context.entity)
        .and_then(|mount| match mount.0 {
            Some(LiveSource::Mounted(id)) => Some(id),
            _ => None,
        });
    if let Some(id) = id
        && let Some(mut discarded) = world.get_resource_mut::<DiscardedMounts>()
    {
        discarded.0.push(id);
    }
}

#[derive(Clone, Copy)]
pub(crate) struct WorldSurfaceSettings {
    pub(crate) visible: bool,
    #[cfg(feature = "wgpu")]
    pub(crate) interactive: bool,
    #[cfg(feature = "wgpu")]
    pub(crate) layers: Option<RenderLayers>,
    #[cfg(feature = "wgpu")]
    pub(crate) billboard: WorldUiBillboard,
}

impl Default for WorldSurfaceSettings {
    fn default() -> Self {
        Self {
            visible: true,
            #[cfg(feature = "wgpu")]
            interactive: true,
            #[cfg(feature = "wgpu")]
            layers: None,
            #[cfg(feature = "wgpu")]
            billboard: WorldUiBillboard::None,
        }
    }
}

pub(crate) fn install(app: &mut App) -> Result<&mut App, PluginError> {
    app.register_required_components::<WorldUi3d, WorldUiMount>(crate::UI_PLUGIN_ID)?;
    app.init_resource::<DiscardedMounts>()?
        .add_systems(
            CoreStage::Extract,
            (maintain_mounts, sync_world_ui)
                .chain()
                .in_set(SpatialExtractSet::PublishViews)
                .after(SpatialExtractSet::MergeViews)
                .after(sync_overlays)
                .before(mounted_asset::patch_bundles),
        )?
        .add_systems(
            FrameCleanup,
            (maintain_mounts, sync_world_ui)
                .chain()
                .in_set(FrameCleanupSet::Prepare)
                .after(sync_overlays)
                .before(crate::binding::UiBindingSet)
                .run_if(crate::binding::is_exact_step),
        )
}

type WorldUiPanelItem<'a> = (
    Entity,
    &'a WorldUi3d,
    Option<&'a WorldUiMount>,
    Has<Disabled>,
    Option<(&'a GlobalTransform, &'a InheritedVisibility)>,
);

type MissingWorldUiMount = (With<WorldUi3d>, Without<WorldUiMount>, Allow<Disabled>);
type OrphanWorldUiMount = (With<WorldUiMount>, Without<WorldUi3d>, Allow<Disabled>);

fn maintain_mounts(
    mut commands: Commands,
    panels: Query<Entity, MissingWorldUiMount>,
    orphans: Query<Entity, OrphanWorldUiMount>,
) {
    for entity in &panels {
        commands.entity(entity).try_insert(WorldUiMount::default());
    }
    for entity in &orphans {
        commands.entity(entity).try_remove::<WorldUiMount>();
    }
}

fn panel_source(
    panel: &WorldUi3d,
    mount: Option<&WorldUiMount>,
    server: &mut AssetServer,
    assets: &Assets<UiDocumentAsset>,
    states: &AssetStates,
) -> Option<LiveSource> {
    match &panel.source {
        WorldUiSource::External => {
            let source = mount?.0.clone()?;
            if let LiveSource::Document { handle, .. } = &source {
                let _ = AssetResolver::request_from(
                    &AssetSlot::Handle(*handle),
                    server,
                    Some(states),
                    Some(assets),
                    false,
                );
            }
            Some(source)
        }
        WorldUiSource::Document { asset, template } => {
            let handle = AssetResolver::request_from(
                &AssetSlot::Product(*asset),
                server,
                Some(states),
                Some(assets),
                false,
            )
            .ok()??;
            Some(LiveSource::Document {
                handle,
                template: template.clone(),
            })
        }
    }
}

fn sync_world_ui(
    mut ui: NonSendMut<Ui>,
    panels: Query<WorldUiPanelItem<'_>, Allow<Disabled>>,
    assets: (Res<Assets<UiDocumentAsset>>, Res<AssetStates>),
    mut server: ResMut<AssetServer>,
    mut discarded: ResMut<DiscardedMounts>,
    presentation: Option<Res<CameraPresentationPoses3d>>,
) {
    #[cfg(feature = "wgpu")]
    ui.retire_expired_world_images();
    let (assets, states) = assets;
    let mut mounts = std::mem::take(&mut ui.world_mounts);
    mounts.retain(|entity, mount| {
        let keep = panels.get(*entity).is_ok_and(|(_, panel, live, _, _)| {
            panel_source(panel, live, &mut server, &assets, &states).as_ref() == Some(&mount.source)
        });
        if !keep && let Some(id) = mount.id {
            ui.unmount(id);
        }
        keep
    });

    for (entity, panel, live, disabled, spatial) in &panels {
        let resolution = Extent2d::new(panel.resolution.width, panel.resolution.height);
        let pose =
            spatial
                .filter(|_| !disabled && resolution.is_some())
                .map(|(global, visibility)| {
                    (
                        presentation
                            .as_deref()
                            .map_or_else(|| global.affine(), |poses| poses.resolve(entity, global)),
                        visibility.get(),
                    )
                });
        let mount = match mounts.entry(entity) {
            std::collections::btree_map::Entry::Occupied(slot) => slot.into_mut(),
            std::collections::btree_map::Entry::Vacant(slot) => {
                let Some(source) = panel_source(panel, live, &mut server, &assets, &states) else {
                    continue;
                };
                slot.insert(MountedWorldSurface {
                    source,
                    last: None,
                    #[cfg(test)]
                    sync_count: 0,
                    id: None,
                    error: None,
                })
            }
        };
        if mount.id.is_some_and(|id| ui.surface_mode(id).is_none()) {
            mount.id = None;
        }
        if mount.id.is_none()
            && let LiveSource::Mounted(id) = mount.source
        {
            mount.id = ui.claim_world_surface(id, entity);
        }
        if let Some(id) = mount.id
            && let Some(mode) = ui.surface_mode(id)
        {
            let revision = ui
                .document(id)
                .expect("mounted document")
                .data()
                .value_revision();
            if mount.last.as_ref().is_some_and(|last| {
                last.spatial == pose
                    && last.panel == *panel
                    && last.mode == mode
                    && last.revision == revision
            }) {
                continue;
            }
            if pose.is_none() {
                ui.sync_world_surface(
                    id,
                    mode,
                    WorldSurfaceSettings {
                        visible: false,
                        #[cfg(feature = "wgpu")]
                        interactive: false,
                        #[cfg(feature = "wgpu")]
                        layers: Some(panel.render_layers),
                        #[cfg(feature = "wgpu")]
                        billboard: panel.billboard,
                    },
                );
                mount.last = Some(PanelSnapshot {
                    panel: panel.clone(),
                    spatial: None,
                    mode,
                    revision,
                });
                #[cfg(test)]
                {
                    mount.sync_count += 1;
                }
            }
        }
        let (Some((global, inherited)), Some(resolution)) = (pose, resolution) else {
            continue;
        };
        let mode = UiSurfaceMode::WorldSpace3d {
            transform: global.into(),
            size_meters: panel.size_meters,
            resolution,
            double_sided: panel.double_sided,
            depth_test: panel.depth_test,
        };
        if mount.id.is_none() {
            mount.id = match &mount.source {
                LiveSource::Mounted(_) => None,
                LiveSource::Document { handle, template } if assets.get(*handle).is_some() => {
                    let revision = assets.slot_revision(*handle);
                    if mount
                        .error
                        .as_ref()
                        .is_some_and(|(failed, _)| *failed == revision)
                    {
                        continue;
                    }
                    match mounted_asset::instantiate(&assets, *handle, template.as_deref()) {
                        Ok((document, slot)) => {
                            mount.error = None;
                            let id = ui.mount_asset(document, mode, slot);
                            ui.claim_world_surface(id, entity)
                        }
                        Err(error) => {
                            mount.error = Some((revision, error));
                            None
                        }
                    }
                }
                LiveSource::Document { .. } => None,
            };
        }
        if let Some(id) = mount.id {
            let valid_geometry = mode.world_surface().is_some();
            ui.sync_world_surface(
                id,
                mode,
                WorldSurfaceSettings {
                    visible: valid_geometry && panel.visible && inherited,
                    #[cfg(feature = "wgpu")]
                    interactive: valid_geometry && panel.interactive,
                    #[cfg(feature = "wgpu")]
                    layers: Some(panel.render_layers),
                    #[cfg(feature = "wgpu")]
                    billboard: panel.billboard,
                },
            );
            let revision = ui
                .document(id)
                .expect("claimed document")
                .data()
                .value_revision();
            mount.last = Some(PanelSnapshot {
                panel: panel.clone(),
                spatial: pose,
                mode,
                revision,
            });
            #[cfg(test)]
            {
                mount.sync_count += 1;
            }
        }
    }
    for id in discarded.0.drain(..) {
        ui.unmount_if_unclaimed(id);
    }
    ui.world_mounts = mounts;
}

#[cfg(test)]
#[path = "../tests/unit/world_ui.rs"]
mod tests;

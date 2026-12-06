use nara_app::{App, CoreStage, PluginError};
use nara_asset::{AssetServer, AssetSlotRevision, AssetStates, Assets, Handle};
use nara_core::{Mat4, Vec2, Vec3};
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
use nara_render_core::{
    Extent2d, ExtractedViews, RenderTarget, runtime_integration::RenderExtractSet,
};
use nara_render_data::RenderLayers;
use nara_scene::spatial::{GlobalTransform3d, InheritedVisibility};
use nara_window::{PrimaryWindowId, WindowId};

use crate::{Ui, UiAssetError, UiDocumentAsset, UiId, UiSurfaceMode, mounted_asset};

pub use nara_render_data::{WorldUi3d, WorldUiBillboard, WorldUiResolution, WorldUiSource};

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

    /// Instantiates a document from a live handle once it is resident.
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

    /// Selects a template for a live document handle.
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
    pub(crate) id: Option<UiId>,
    pub(crate) error: Option<(AssetSlotRevision, UiAssetError)>,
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
#[cfg_attr(not(feature = "wgpu"), allow(dead_code))]
pub(crate) struct WorldSurfaceSettings {
    pub(crate) visible: bool,
    pub(crate) interactive: bool,
    pub(crate) layers: Option<RenderLayers>,
}

impl Default for WorldSurfaceSettings {
    fn default() -> Self {
        Self {
            visible: true,
            interactive: true,
            layers: None,
        }
    }
}

pub(crate) fn install(app: &mut App) -> Result<&mut App, PluginError> {
    app.register_required_components::<WorldUi3d, WorldUiMount>(crate::UI_PLUGIN_ID)?;
    // Extract runs after PostUpdate spatial propagation and reads this frame's camera views.
    app.init_resource::<DiscardedMounts>()?.add_systems(
        CoreStage::Extract,
        (maintain_mounts, sync_world_ui)
            .chain()
            .after(RenderExtractSet::AdditionalViews)
            .after(RenderExtractSet::Views)
            .before(mounted_asset::patch_bundles)
            .before(crate::binding::UiBindingSet),
    )
}

type WorldUiPanelItem<'a> = (
    Entity,
    &'a WorldUi3d,
    Option<&'a WorldUiMount>,
    Has<Disabled>,
    Option<(&'a GlobalTransform3d, &'a InheritedVisibility)>,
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
        WorldUiSource::External => mount?.0.clone(),
        WorldUiSource::Document { asset, template } => {
            let handle = server
                .get_or_load_product(*asset, Some(assets), Some(states))
                .ok()?;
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
    view_state: (Option<Res<ExtractedViews>>, Option<Res<PrimaryWindowId>>),
    transforms: Query<&GlobalTransform3d>,
    mut discarded: ResMut<DiscardedMounts>,
) {
    let (views, primary) = view_state;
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

    let primary = primary.map_or(WindowId::PRIMARY, |window| window.0);
    let camera = views.as_deref().and_then(|views| {
        let view = views
            .as_slice()
            .iter()
            .filter(|view| view.mapping_3d().is_some())
            .min_by_key(|view| {
                let primary_view = matches!(view.target, RenderTarget::PrimaryWindow)
                    || view.target == RenderTarget::Window(primary);
                (!primary_view, view.order, view.id)
            })?;
        let pose = transforms.get(view.camera_entity).ok()?;
        let mapping = view.mapping_3d()?;
        let orthographic = mapping.world_to_clip_matrix().row(3).truncate() == Vec3::ZERO;
        Some(CameraPose {
            eye: pose.translation(),
            up: pose.up(),
            parallel_back: orthographic
                .then(|| mapping.ray(Vec2::ZERO))
                .flatten()
                .map(|ray| -ray.direction()),
        })
    });

    for (entity, panel, live, disabled, spatial) in &panels {
        let resolution = Extent2d::new(panel.resolution.width, panel.resolution.height);
        let (false, Some((global, inherited)), Some(resolution)) = (disabled, spatial, resolution)
        else {
            if let Some(id) = mounts.get(&entity).and_then(|mount| mount.id)
                && let Some(mode) = ui.surface_mode(id)
            {
                ui.sync_world_surface(
                    id,
                    mode,
                    WorldSurfaceSettings {
                        visible: false,
                        interactive: false,
                        layers: Some(panel.render_layers),
                    },
                );
            }
            continue;
        };
        let transform = billboard_transform(global, panel.billboard, camera);
        let mode = UiSurfaceMode::WorldSpace3d {
            transform,
            size_meters: panel.size_meters,
            resolution,
            double_sided: panel.double_sided,
            depth_test: panel.depth_test,
        };
        let mount = match mounts.entry(entity) {
            std::collections::btree_map::Entry::Occupied(slot) => slot.into_mut(),
            std::collections::btree_map::Entry::Vacant(slot) => {
                let Some(source) = panel_source(panel, live, &mut server, &assets, &states) else {
                    continue;
                };
                slot.insert(MountedWorldSurface {
                    source,
                    id: None,
                    error: None,
                })
            }
        };
        if mount.id.is_some_and(|id| ui.surface_mode(id).is_none()) {
            mount.id = None;
        }
        if mount.id.is_none() {
            mount.id = match &mount.source {
                LiveSource::Mounted(id) => ui.claim_world_surface(*id, entity),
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
            ui.sync_world_surface(
                id,
                mode,
                WorldSurfaceSettings {
                    visible: panel.visible && inherited.get(),
                    interactive: panel.interactive,
                    layers: Some(panel.render_layers),
                },
            );
        }
    }
    for id in discarded.0.drain(..) {
        ui.unmount_if_unclaimed(id);
    }
    ui.world_mounts = mounts;
}

#[derive(Clone, Copy)]
struct CameraPose {
    eye: Vec3,
    up: Vec3,
    parallel_back: Option<Vec3>,
}

fn billboard_transform(
    global: &GlobalTransform3d,
    billboard: WorldUiBillboard,
    camera: Option<CameraPose>,
) -> Mat4 {
    let Some(camera) = camera.filter(|_| billboard != WorldUiBillboard::None) else {
        return global.matrix();
    };
    let position = global.translation();
    let mut back = camera.parallel_back.unwrap_or(camera.eye - position);
    let mut up = camera.up;
    if billboard == WorldUiBillboard::CylindricalY {
        back.y = 0.0;
        up = Vec3::Y;
    }
    let Some(back) = back.try_normalize() else {
        return global.matrix();
    };
    let (right, up) = up.cross(back).try_normalize().map_or_else(
        || back.any_orthonormal_pair(),
        |right| (right, back.cross(right)),
    );
    let scale = global.scale().abs();
    Mat4::from_cols(
        (right * scale.x).extend(0.0),
        (up * scale.y).extend(0.0),
        (back * scale.z).extend(0.0),
        position.extend(1.0),
    )
}

#[cfg(test)]
mod tests;

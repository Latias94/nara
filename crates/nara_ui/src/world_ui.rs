use nara_app::{App, CoreStage, PluginError};
use nara_asset::{AssetSlotRevision, Assets, Handle};
use nara_core::{Mat4, Vec2, Vec3};
use nara_ecs::{
    Component, Entity, IntoScheduleConfigs, NonSendMut, Query, Res, ResMut, Resource,
    bevy_ecs::{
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

/// The document mounted for a [`WorldUi3d`] entity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorldUiSource {
    /// Transfers ownership of an existing mount to the entity. Each mount has one owner.
    Mounted(UiId),
    /// Creates an independent document once the asset becomes resident.
    Document {
        handle: Handle<UiDocumentAsset>,
        /// Can be omitted for a bundle with one template.
        template: Option<String>,
    },
}

/// Controls how the panel's local +Z face aligns with the primary 3D camera.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum WorldUiBillboard {
    #[default]
    None,
    /// Faces the camera and follows its up direction.
    Spherical,
    /// Faces the camera horizontally and keeps world +Y upright.
    CylindricalY,
}

/// A retained UI panel attached to a 3D entity. Install the 3D spatial pass to propagate its
/// transform and inherited visibility. The UI plugin owns the mount until this component leaves.
#[derive(Debug, Clone, Component)]
#[require(nara_scene::spatial::Transform3d)]
#[component(on_discard = discard_mount)]
pub struct WorldUi3d {
    pub source: WorldUiSource,
    pub size_meters: Vec2,
    pub resolution: Extent2d,
    pub billboard: WorldUiBillboard,
    pub double_sided: bool,
    pub depth_test: bool,
    pub interactive: bool,
    pub render_layers: RenderLayers,
    pub visible: bool,
}

impl WorldUi3d {
    pub fn from_ui_id(id: UiId, size_meters: Vec2, resolution: Extent2d) -> Self {
        Self::new(WorldUiSource::Mounted(id), size_meters, resolution)
    }

    pub fn from_document(
        handle: Handle<UiDocumentAsset>,
        size_meters: Vec2,
        resolution: Extent2d,
    ) -> Self {
        Self::new(
            WorldUiSource::Document {
                handle,
                template: None,
            },
            size_meters,
            resolution,
        )
    }

    pub fn new(source: WorldUiSource, size_meters: Vec2, resolution: Extent2d) -> Self {
        Self {
            source,
            size_meters,
            resolution,
            billboard: WorldUiBillboard::None,
            double_sided: false,
            depth_test: true,
            interactive: true,
            render_layers: RenderLayers::DEFAULT,
            visible: true,
        }
    }

    /// Selects a named template for an asset-backed panel.
    #[must_use]
    pub fn with_template(mut self, name: impl Into<String>) -> Self {
        if let WorldUiSource::Document { template, .. } = &mut self.source {
            *template = Some(name.into());
        }
        self
    }
}

pub(crate) struct WorldUiMount {
    source: WorldUiSource,
    pub(crate) id: Option<UiId>,
    pub(crate) error: Option<(AssetSlotRevision, UiAssetError)>,
}

#[derive(Default, Resource)]
struct DiscardedMounts(Vec<UiId>);

fn discard_mount(mut world: DeferredWorld<'_>, context: HookContext) {
    let id = world
        .get::<WorldUi3d>(context.entity)
        .and_then(|panel| match panel.source {
            WorldUiSource::Mounted(id) => Some(id),
            WorldUiSource::Document { .. } => None,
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
    // Extract runs after PostUpdate spatial propagation and reads this frame's camera views.
    app.init_resource::<DiscardedMounts>()?.add_systems(
        CoreStage::Extract,
        sync_world_ui
            .after(RenderExtractSet::AdditionalViews)
            .after(RenderExtractSet::Views)
            .before(mounted_asset::patch_bundles)
            .before(crate::binding::UiBindingSet),
    )
}

type WorldUiPanelItem<'a> = (
    Entity,
    &'a WorldUi3d,
    Has<Disabled>,
    Option<(&'a GlobalTransform3d, &'a InheritedVisibility)>,
);

fn sync_world_ui(
    mut ui: NonSendMut<Ui>,
    panels: Query<WorldUiPanelItem<'_>, Allow<Disabled>>,
    assets: Res<Assets<UiDocumentAsset>>,
    views: Option<Res<ExtractedViews>>,
    primary: Option<Res<PrimaryWindowId>>,
    transforms: Query<&GlobalTransform3d>,
    mut discarded: ResMut<DiscardedMounts>,
) {
    let mut mounts = std::mem::take(&mut ui.world_mounts);
    mounts.retain(|entity, mount| {
        let keep = panels
            .get(*entity)
            .is_ok_and(|(_, panel, _, _)| panel.source == mount.source);
        if !keep && let Some(id) = mount.id {
            ui.unmount(id);
        }
        keep
    });
    for (&entity, mount) in &mounts {
        if panels.get(entity).is_ok_and(|(_, _, disabled, _)| disabled)
            && let Some(id) = mount.id
            && let Some(mode) = ui.surface_mode(id)
        {
            ui.sync_world_surface(
                id,
                mode,
                WorldSurfaceSettings {
                    visible: false,
                    interactive: false,
                    layers: None,
                },
            );
        }
    }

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

    for (entity, panel, disabled, spatial) in &panels {
        if disabled {
            continue;
        }
        let Some((global, inherited)) = spatial else {
            continue;
        };
        let transform = billboard_transform(global, panel.billboard, camera);
        let mode = UiSurfaceMode::WorldSpace3d {
            transform,
            size_meters: panel.size_meters,
            resolution: panel.resolution,
            double_sided: panel.double_sided,
            depth_test: panel.depth_test,
        };
        let mount = mounts.entry(entity).or_insert_with(|| WorldUiMount {
            source: panel.source.clone(),
            id: None,
            error: None,
        });
        if mount.id.is_some_and(|id| ui.surface_mode(id).is_none()) {
            mount.id = None;
        }
        if mount.id.is_none() {
            mount.id = match &mount.source {
                WorldUiSource::Mounted(id) => ui.claim_world_surface(*id, entity),
                WorldUiSource::Document { handle, template } if assets.get(*handle).is_some() => {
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
                WorldUiSource::Document { .. } => None,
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

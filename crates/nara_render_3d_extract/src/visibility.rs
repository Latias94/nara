//! Per-view layer and entity filters for 3D draws.

use std::{collections::HashSet, sync::Arc};

use nara_ecs::{Entity, World};
use nara_render_data::RenderLayers;

use crate::camera::CameraEntityExclusions3d;
#[cfg(feature = "wgpu")]
use crate::gpu::instances::Draw;

/// Capture picking geometry only after all cameras have prepared their draws.
/// A camera hidden by a later clear can still contribute LOD and shadow data.
#[cfg(feature = "wgpu")]
pub fn presented_meshes(
    frame: &nara_render_core::RenderFramePacket,
    mut draws: nara_render_core::ViewDraws,
) -> nara_render_core::TargetMeshes {
    let visible = frame.composited_views();
    draws.retain(|id, _| visible.iter().any(|view| view.id == *id));
    let registration = frame.image_registration().cloned();
    let epoch = frame.presentation_epoch().cloned();
    nara_render_core::TargetMeshes::new(
        frame.presentation_stamp(),
        frame.world_origin_offset(),
        draws,
        move || {
            epoch.as_ref().is_none_or(|epoch| epoch.is_live())
                && registration.as_ref().is_none_or(|image| image.is_live())
        },
    )
}

#[derive(Default, nara_ecs::Resource)]
pub(crate) struct FrozenVisibility(
    pub std::collections::HashMap<nara_render_core::RenderViewId, ViewVisibility>,
);

#[derive(Clone, Default, PartialEq, Eq)]
pub struct ViewVisibility {
    pub layers: RenderLayers,
    excluded_entities: Option<Arc<HashSet<Entity>>>,
}

impl ViewVisibility {
    pub fn capture(world: &World, view: &nara_render_core::ExtractedView) -> Self {
        if let Some(visibility) = world
            .get_resource::<FrozenVisibility>()
            .and_then(|views| views.0.get(&view.id))
        {
            return visibility.clone();
        }
        Self::with_layers(
            world,
            view.camera_entity,
            RenderLayers::from_mask(view.view_layers),
        )
    }
    pub fn with_layers(world: &World, camera: Entity, layers: RenderLayers) -> Self {
        Self::freeze(layers, world.get::<CameraEntityExclusions3d>(camera))
    }
    pub(crate) fn freeze(
        layers: RenderLayers,
        exclusions: Option<&CameraEntityExclusions3d>,
    ) -> Self {
        Self {
            layers,
            excluded_entities: exclusions
                .filter(|set| !set.0.is_empty())
                .map(|set| Arc::new(set.0.clone())),
        }
    }
    pub fn layers(&self) -> RenderLayers {
        self.layers
    }
    pub fn sees(&self, entity: Entity, layers: RenderLayers) -> bool {
        self.layers.intersects(layers)
            && self
                .excluded_entities
                .as_ref()
                .is_none_or(|set| !set.contains(&entity))
    }
    pub fn sees_sphere(
        &self,
        entity: Entity,
        layers: RenderLayers,
        bounds: Option<(&nara_scene::spatial::Frustum, nara_core::BoundingSphere)>,
    ) -> bool {
        self.sees(entity, layers)
            && bounds.is_none_or(|(frustum, sphere)| frustum.intersects_sphere(sphere))
    }
    #[cfg(feature = "wgpu")]
    pub fn includes(&self, draw: &Draw) -> bool {
        self.sees(draw.entity, draw.layers)
    }
}

impl From<RenderLayers> for ViewVisibility {
    fn from(layers: RenderLayers) -> Self {
        Self {
            layers,
            excluded_entities: None,
        }
    }
}

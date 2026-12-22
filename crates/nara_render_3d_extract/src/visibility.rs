//! Per-view layer and entity filters for 3D draws.

use std::{collections::HashSet, sync::Arc};

use nara_ecs::{Entity, World};
use nara_render_data::RenderLayers;

use crate::camera::CameraEntityExclusions3d;
#[cfg(feature = "wgpu")]
use crate::gpu::instances::Draw;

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

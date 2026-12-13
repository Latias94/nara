use std::{collections::HashMap, ops::Range, sync::Weak};

use nara_core::{Affine2, Vec2};
use nara_ecs::{Entity, bevy_ecs::entity::Entities};
use nara_render_core::{
    ExtractedView, PresentedSpriteGeometry2d, PresentedSpriteHit2d, RenderFramePacket,
    RenderImageRegistration, RenderViewId, SpritePickPosition2d, ViewLoadOp, ViewMapping2d,
    WorldCanvasFrame, view::viewport_contains_pixel, viewport_physical_to_clip,
};

use crate::mesh2d::{Mesh2dAsset, mesh_contains_point, skin::SkinPalette};
use nara_render_data::RenderLayers;

use super::{
    QueuedSpriteItem,
    clip::{ClipEntry, ViewClip},
};

/// Original batch and instance position, including instances omitted from picking.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct DrawPosition(pub(crate) usize, pub(crate) usize);

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PickQuad2d {
    pub(crate) position: DrawPosition,
    entity: Entity,
    center: Vec2,
    x: Vec2,
    y: Vec2,
}

impl PickQuad2d {
    pub(crate) fn from_item(item: &QueuedSpriteItem, position: DrawPosition) -> Self {
        Self {
            position,
            entity: item.entity,
            center: item.instance.center,
            x: item.instance.x_axis,
            y: item.instance.y_axis,
        }
    }

    fn contains(&self, clip: Vec2) -> bool {
        let x = self.x.as_dvec2();
        let y = self.y.as_dvec2();
        let determinant = x.perp_dot(y).abs();
        let point = clip.as_dvec2() - self.center.as_dvec2();
        determinant.is_finite()
            && determinant > 0.0
            && point.perp_dot(y).abs() <= determinant
            && x.perp_dot(point).abs() <= determinant
    }
}

pub(crate) struct PickMesh2d {
    pub(crate) entity: Entity,
    pub(crate) geometry: Mesh2dAsset,
    pub(crate) affine: Affine2,
    pub(crate) layers: RenderLayers,
    pub(crate) palette: Option<SkinPalette>,
}

pub(crate) enum PresentedPick2d {
    Quad(PickQuad2d),
    Mesh(PickMesh2d),
}

impl PresentedPick2d {
    fn entity(&self) -> Entity {
        match self {
            Self::Quad(quad) => quad.entity,
            Self::Mesh(mesh) => mesh.entity,
        }
    }

    fn contains(&self, clip: Vec2, mapping: ViewMapping2d, layers: RenderLayers) -> bool {
        match self {
            Self::Quad(quad) => quad.contains(clip),
            Self::Mesh(mesh) => {
                let affine = Affine2::from_cols(
                    mapping.world_vector_to_clip(mesh.affine.matrix2.x_axis),
                    mapping.world_vector_to_clip(mesh.affine.matrix2.y_axis),
                    mapping.world_to_clip(mesh.affine.translation),
                );
                layers.intersects(mesh.layers)
                    && mesh_contains_point(&mesh.geometry, affine, clip, mesh.palette.as_deref())
            }
        }
    }
}

struct PresentedView {
    view: ExtractedView,
    layers: RenderLayers,
    draws: PresentedDraws2d,
}

#[derive(Default)]
pub(crate) struct PresentedDraws2d {
    pub(crate) geometry: Vec<PresentedPick2d>,
    pub(crate) masks: Vec<ClipEntry>,
    pub(crate) clipped_runs: Vec<(Range<usize>, ViewClip)>,
}

impl PresentedDraws2d {
    fn topmost(&self, pixel: Vec2, matches: impl Fn(&PresentedPick2d) -> bool) -> Option<Entity> {
        if self.clipped_runs.is_empty() {
            return self
                .geometry
                .iter()
                .rev()
                .find(|pick| matches(pick))
                .map(PresentedPick2d::entity);
        }
        self.clipped_runs.iter().rev().find_map(|(range, clip)| {
            if !clip.contains(pixel, &self.masks) {
                return None;
            }
            self.geometry[range.clone()]
                .iter()
                .rev()
                .find(|pick| matches(pick))
                .map(PresentedPick2d::entity)
        })
    }
}

pub(crate) type PickLiveness = dyn Fn() -> bool + Send + Sync;

pub(crate) struct PresentedTarget2d {
    registration: Option<RenderImageRegistration>,
    producer_live: Option<Weak<PickLiveness>>,
    canvas: Option<WorldCanvasFrame>,
    views: HashMap<RenderViewId, PresentedView>,
}

impl PresentedTarget2d {
    pub(crate) fn capture(frame: &RenderFramePacket) -> Self {
        let first = frame
            .views()
            .iter()
            .rposition(|view| matches!(view.load, ViewLoadOp::Clear(_)))
            .unwrap_or(0);
        let views = frame.views()[first..]
            .iter()
            .filter(|view| view.mapping_2d().is_some())
            .map(|&view| {
                (
                    view.id,
                    PresentedView {
                        view,
                        layers: RenderLayers::default(),
                        draws: PresentedDraws2d::default(),
                    },
                )
            })
            .collect();
        Self {
            registration: frame.image_registration().cloned(),
            producer_live: None,
            canvas: frame.world_canvas(),
            views,
        }
    }

    pub(crate) fn pick_list(
        &mut self,
        view: RenderViewId,
        layers: RenderLayers,
    ) -> Option<&mut PresentedDraws2d> {
        let presented = self.views.get_mut(&view)?;
        presented.layers = layers;
        Some(&mut presented.draws)
    }

    pub(crate) fn set_producer_live(&mut self, live: Weak<PickLiveness>) {
        self.producer_live = Some(live);
    }
}

impl PresentedSpriteGeometry2d for PresentedTarget2d {
    fn is_live(&self) -> bool {
        self.registration
            .as_ref()
            .is_none_or(RenderImageRegistration::is_live)
            && self
                .producer_live
                .as_ref()
                .is_none_or(|live| live.upgrade().is_some_and(|live| live()))
    }

    fn pick(
        &self,
        view: RenderViewId,
        position: SpritePickPosition2d,
        entities: &Entities,
    ) -> Option<PresentedSpriteHit2d> {
        let (raster_position, screen_position) = match position {
            SpritePickPosition2d::Raster(position) => (position, position),
            SpritePickPosition2d::Target(position) => {
                let raster = if let Some(canvas) = self.canvas {
                    let mapping = canvas.mapping();
                    let logical = position / mapping.pixels_per_point();
                    Vec2::from_array(mapping.panel_to_target(logical.to_array())?)
                } else {
                    position
                };
                (raster, position)
            }
        };
        let presented = self.views.get(&view)?;
        if !viewport_contains_pixel(presented.view.viewport, raster_position) {
            return None;
        }
        let clip = viewport_physical_to_clip(presented.view.viewport, raster_position)?;
        let mapping = presented.view.mapping_2d()?;
        let world_position = mapping.clip_to_world(clip);
        let pixel_center = raster_position.floor() + Vec2::splat(0.5);
        let entity = presented.draws.topmost(pixel_center, |pick| {
            entities.contains_spawned(pick.entity())
                && pick.contains(clip, mapping, presented.layers)
        })?;
        Some(PresentedSpriteHit2d {
            entity,
            camera: presented.view.camera_entity,
            view,
            screen_position,
            world_position,
        })
    }
}

#[cfg(test)]
#[path = "../../tests/unit/sprite_render/presentation/tests.rs"]
mod tests;

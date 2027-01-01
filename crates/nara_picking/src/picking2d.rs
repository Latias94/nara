//! Geometry-based picking for sprites and meshes using their painter order.

use crate::pointer::{PickHit, PointerPick, PointerPickEvent};
use nara_ecs::{Component, Entity, Resource};

mod coverage;
mod dispatch;
mod hierarchy;
mod mesh;
mod order;
mod plugin;
pub(crate) mod presented;
mod query;
mod sources;
mod tile_layer;
mod tilemap;
mod world;

pub use mesh::{pick_mesh_2d, pick_mesh_pointer_2d};
pub use nara_render_data::Pickable2d;
pub use nara_render_frame::PresentedSpriteHit2d as RayPickHit2d;
pub use plugin::{RAY_PICK_2D_PLUGIN_ID, RayPick2dPlugin};
pub use query::RayPickQuery2d;
pub use tile_layer::PickTileLayer2d;
pub use tilemap::PickTilemapLayer2d;
pub use world::{pick_2d, pick_2d_with_policy};

/// Marker preventing a 2D entity from intercepting picks when [`Pick2dPolicy::skip_locked`] is true.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Component)]
pub struct PickLocked2d;

/// Policy governing unified 2D picking across sprites, meshes, tilemaps, masks, and locks.
#[derive(Debug, Clone, Copy, PartialEq, Resource)]
pub struct Pick2dPolicy {
    /// Skip empty tilemap cells (`cell == 0`) so clicks pass through to lower layers.
    pub skip_empty_tiles: bool,
    /// Minimum effective alpha (`0.0..=1.0`) required for a textured sprite hit when CPU RGBA8
    /// pixel data is available. `None` tests quad geometry only.
    pub alpha_threshold: Option<f32>,
    /// Reject points outside active `ClipMask2d` / `CanvasGroup2d::clip_rect` bounds on the
    /// candidate entity or its ancestors.
    pub respect_masks: bool,
    /// Skip entities carrying [`PickLocked2d`].
    pub skip_locked: bool,
}

impl Default for Pick2dPolicy {
    fn default() -> Self {
        Self {
            skip_empty_tiles: true,
            alpha_threshold: None,
            respect_masks: true,
            skip_locked: true,
        }
    }
}

impl Pick2dPolicy {
    /// Enables non-empty tile filtering, RGBA8 alpha cutoff (`0.05`), clip masks, and lock skips.
    #[must_use]
    pub const fn strict() -> Self {
        Self {
            skip_empty_tiles: true,
            alpha_threshold: Some(0.05),
            respect_masks: true,
            skip_locked: true,
        }
    }

    #[must_use]
    pub const fn with_skip_empty_tiles(mut self, skip_empty_tiles: bool) -> Self {
        self.skip_empty_tiles = skip_empty_tiles;
        self
    }

    #[must_use]
    pub const fn with_alpha_threshold(mut self, alpha_threshold: Option<f32>) -> Self {
        self.alpha_threshold = alpha_threshold;
        self
    }

    #[must_use]
    pub const fn with_respect_masks(mut self, respect_masks: bool) -> Self {
        self.respect_masks = respect_masks;
        self
    }

    #[must_use]
    pub const fn with_skip_locked(mut self, skip_locked: bool) -> Self {
        self.skip_locked = skip_locked;
        self
    }
}

impl PickHit for RayPickHit2d {
    fn entity(&self) -> Entity {
        self.entity
    }
}

/// Optional per-camera 2D picking settings (symmetric with [`crate::RayPick3d`]).
/// 2D cameras pick by default even without this component, using `drag_threshold = 4.0`.
#[derive(Clone, Copy, Debug, PartialEq, Component)]
pub struct RayPick2d {
    /// Logical pixels of travel before a press becomes a drag instead of a click.
    pub drag_threshold: f32,
}

impl Default for RayPick2d {
    fn default() -> Self {
        Self {
            drag_threshold: 4.0,
        }
    }
}

/// A pointer and its 2D hit through a specific displayed camera view.
pub type PointerPick2d = PointerPick<RayPickHit2d>;

/// Ordered 2D scene pointer events (`Over`, `Out`, `Down`, `Drag`, `Up`, `Click`, `Cancel`)
/// after UI and cross-dimension topmost-view arbitration.
pub type PointerPickEvent2d = PointerPickEvent<RayPickHit2d>;

#[cfg(test)]
#[path = "../tests/unit/picking2d/tests.rs"]
mod tests;

#[cfg(test)]
#[path = "picking2d/tests.rs"]
mod hdr_alpha_pick_tests;

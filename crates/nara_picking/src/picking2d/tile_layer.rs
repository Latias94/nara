use super::coverage::{placed_affine, projected_affine};
use super::order::resolve_order;
use super::tilemap;
use nara_asset::TileGridProjection2d;
use nara_core::Vec2;
use nara_ecs::Component;
use nara_render_2d::camera::parallax;
use nara_render_2d::sprite::PainterOrder;
use nara_scene::spatial::{GlobalRenderOrder2d, GlobalTransform};

/// Grid occupancy and draw-order metadata for unified 2D picking over tilemap layers.
/// Cell `0` is empty; nonzero values denote occupied tiles.
#[derive(Debug, Clone, PartialEq, Component)]
pub struct PickTileLayer2d {
    pub projection: TileGridProjection2d,
    pub tile_size: Vec2,
    pub origin_x: i32,
    pub origin_y: i32,
    pub width: u32,
    pub height: u32,
    pub layer: i32,
    pub sort_key: i32,
    pub y_sort_anchor: Option<Vec2>,
    /// Dense occupancy. Sparse and rule planes are queried directly in the shared log.
    pub cells: Vec<u16>,
    pub(super) source: Option<Box<tilemap::Source>>,
}

impl PickTileLayer2d {
    #[must_use]
    pub fn new(tile_size: Vec2, width: u32, height: u32, layer: i32, cells: Vec<u16>) -> Self {
        Self {
            projection: TileGridProjection2d::Orthogonal,
            tile_size,
            origin_x: 0,
            origin_y: 0,
            width,
            height,
            layer,
            sort_key: 0,
            y_sort_anchor: None,
            cells,
            source: None,
        }
    }

    #[must_use]
    pub const fn with_projection(mut self, projection: TileGridProjection2d) -> Self {
        self.projection = projection;
        self
    }

    #[must_use]
    pub const fn with_origin(mut self, origin_x: i32, origin_y: i32) -> Self {
        self.origin_x = origin_x;
        self.origin_y = origin_y;
        self
    }

    #[must_use]
    pub const fn with_sort_key(mut self, sort_key: i32) -> Self {
        self.sort_key = sort_key;
        self
    }

    #[must_use]
    pub const fn with_y_sort_anchor(mut self, anchor: Vec2) -> Self {
        self.y_sort_anchor = Some(anchor);
        self
    }

    pub(super) fn hit_order(
        &self,
        global: &GlobalTransform,
        world_position: Vec2,
        placement: Option<parallax::ParallaxPlacement>,
        skip_empty_tiles: bool,
        (order, shift_y): (GlobalRenderOrder2d, f64),
    ) -> Option<PainterOrder> {
        let affine = placed_affine(projected_affine(global)?, placement);
        if !self.tile_size.is_finite()
            || self.tile_size.min_element() <= 0.0
            || self.width == 0
            || self.height == 0
        {
            return None;
        }
        let local = affine.matrix2.as_dmat2().inverse()
            * (world_position.as_dvec2() - affine.translation.as_dvec2());
        if !local.is_finite() {
            return None;
        }
        let offset = self.local_offset();
        let local = local - offset.as_dvec2();
        let cell = self
            .projection
            .world_to_cell_local_f64(local.to_array(), self.tile_size)?;
        let cx = i64::from(cell.x) - i64::from(self.origin_x);
        let cy = i64::from(cell.y) - i64::from(self.origin_y);
        if !(0..i64::from(self.width)).contains(&cx) || !(0..i64::from(self.height)).contains(&cy) {
            return None;
        }
        if skip_empty_tiles && !self.occupied(cell, cx as usize, cy as usize) {
            return None;
        }
        let center = self.projection.cell_center_local(cell, self.tile_size) + offset;
        let anchor = self.y_sort_anchor.map(|anchor| center + anchor);
        let mut painter = resolve_order(
            PainterOrder {
                layer: self.layer,
                sort_key: self.sort_key,
                ..Default::default()
            },
            order,
            affine,
            anchor,
            shift_y,
        )?;
        // TileChunkGeometry uses untransformed local Y for unanchored projections.
        if anchor.is_none()
            && order.y_sort_offset.is_none()
            && self.projection != TileGridProjection2d::Orthogonal
        {
            painter.sort_y = center.y;
        }
        painter.sort_y.is_finite().then_some(painter)
    }
}

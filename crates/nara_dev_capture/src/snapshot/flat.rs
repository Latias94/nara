use super::*;
use nara_asset::Assets;
use nara_render_2d::{
    prelude::{
        Mesh2d, Mesh2dAsset, Sprite, TextureRegion, TileAnimationClock, TileIndex, TileSet, Tilemap,
    },
    sprite::PainterOrder,
};
use nara_scene::spatial::{GlobalRenderOrder2d, RenderOrder2d};

impl Source<'_> {
    pub(super) fn flat(&self, out: &mut Vec<Draw>, images: &mut Images) {
        let w = self.world;
        let e = self.entity;
        let local = w.get::<RenderOrder2d>(e).copied().unwrap_or_default();
        let published = w.get::<GlobalRenderOrder2d>(e).copied().unwrap_or_default();
        let order = if published == GlobalRenderOrder2d::default() {
            GlobalRenderOrder2d {
                layer: local.layer,
                sub_order: if w.get::<RenderOrder2d>(e).is_some() {
                    local.sub_order
                } else {
                    nara_scene::spatial::effective_sub_order_2d(w, e)
                },
                sort_group: local.sort_group,
                y_sort_offset: local.y_sort_offset,
            }
        } else {
            published
        };
        let mut push = |kind, vertices, surface, mut painter: PainterOrder| {
            painter.layer = painter.layer.saturating_add(order.layer);
            painter.z += order.sub_order + self.model.w_axis.z;
            painter.sort_key = order.sort_group.unwrap_or(painter.sort_key);
            if let Some(y) = order.y_sort_offset {
                painter.sort_y = self.model.w_axis.y + self.model.y_axis.y * y;
            }
            let mut draw = self.draw(kind, vertices, surface);
            draw.order = Some(painter);
            out.push(draw);
        };
        if let Some(sprite) = w.get::<Sprite>(e) {
            let m = &sprite.material;
            let surface = images.surface(w, m.texture.as_ref(), m.sampler, m.alpha_mode, false);
            let quad = Quad {
                center: sprite.local_center(),
                size: sprite.visible_size(),
                region: sprite.texture_region.unwrap_or(TextureRegion::FULL),
                flip: [sprite.flip_x, sprite.flip_y],
                turns: 0,
                tint: rgba(m.tint),
            };
            push(
                SomDrawKind::Sprite2d,
                quad.vertices(self.model),
                surface,
                PainterOrder {
                    layer: sprite.layer,
                    z: 0.,
                    sort_key: sprite.sort_key,
                    sort_y: sprite
                        .y_sort_anchor
                        .map_or(0., |p| self.model.transform_point3(p.extend(0.)).y),
                },
            );
        }
        if let Some(mesh) = w.get::<Mesh2d>(e)
            && let Some(asset) = w
                .get_resource::<Assets<Mesh2dAsset>>()
                .and_then(|a| a.get(mesh.mesh))
        {
            let surface = images.surface(
                w,
                mesh.texture.as_ref(),
                Default::default(),
                mesh.alpha_mode,
                false,
            );
            let vertices = asset
                .indices()
                .iter()
                .map(|&i| {
                    let v = &asset.vertices()[i as usize];
                    Vertex {
                        point: self.model.transform_point3(v.position.extend(0.)),
                        normal: Vec3::Z,
                        uv: v.uv,
                        tint: Vec4::from_array(v.color) * rgba(mesh.tint),
                    }
                })
                .collect();
            push(
                SomDrawKind::Mesh2d,
                vertices,
                surface,
                PainterOrder {
                    layer: mesh.layer,
                    z: mesh.z_order,
                    sort_key: 0,
                    sort_y: 0.,
                },
            );
        }
        if let Some(map) = w.get::<Tilemap>(e) {
            let set = map
                .tileset
                .and_then(|h| w.get_resource::<Assets<TileSet>>()?.get(h));
            let elapsed = w
                .get_resource::<TileAnimationClock>()
                .map_or(0, |clock| clock.elapsed_ms);
            let material = set.map(TileSet::material).cloned().unwrap_or_default();
            let mut surface = images.surface(
                w,
                material.texture.as_ref(),
                material.sampler,
                material.alpha_mode,
                false,
            );
            surface.missing |= map.tileset.is_some() && set.is_none();
            for (coord, cell) in map.cells() {
                let center =
                    (Vec2::new(coord.x as f32, coord.y as f32) + Vec2::splat(0.5)) * map.tile_size;
                let region = set
                    .and_then(|set| {
                        set.normalized_region(TileIndex(
                            set.resolve_animated_tile(cell.tile.0, elapsed),
                        ))
                    })
                    .map_or(TextureRegion::FULL, |r| TextureRegion::new(r.min, r.size));
                let quad = Quad {
                    center,
                    size: map.tile_size,
                    region,
                    flip: [cell.flip_x, cell.flip_y],
                    turns: cell.rotation as u8,
                    tint: rgba(cell.color) * rgba(material.tint),
                };
                let sort_y = map.y_sort_anchor.map_or(0., |a| {
                    self.model.transform_point3((center + a).extend(0.)).y
                });
                push(
                    SomDrawKind::Tilemap2d,
                    quad.vertices(self.model),
                    surface.clone(),
                    PainterOrder {
                        layer: map.layer.index,
                        z: 0.,
                        sort_key: map.sort_key,
                        sort_y,
                    },
                );
            }
        }
    }
}
struct Quad {
    center: Vec2,
    size: Vec2,
    region: TextureRegion,
    flip: [bool; 2],
    turns: u8,
    tint: Vec4,
}
impl Quad {
    fn vertices(&self, model: Mat4) -> Vec<Vertex> {
        [
            Vec2::ZERO,
            Vec2::X,
            Vec2::ONE,
            Vec2::ZERO,
            Vec2::ONE,
            Vec2::Y,
        ]
        .into_iter()
        .map(|corner| {
            let point = model.transform_point3(
                (self.center + (corner - Vec2::splat(0.5)) * self.size).extend(0.),
            );
            let mut uv = Vec2::new(corner.x, 1. - corner.y);
            for _ in 0..self.turns {
                uv = Vec2::new(1. - uv.y, uv.x);
            }
            if self.flip[0] {
                uv.x = 1. - uv.x
            }
            if self.flip[1] {
                uv.y = 1. - uv.y
            }
            Vertex {
                point,
                normal: Vec3::Z,
                uv: self.region.min + uv * self.region.size,
                tint: self.tint,
            }
        })
        .collect()
    }
}

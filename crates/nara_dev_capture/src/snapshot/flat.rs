use super::*;
use nara_asset::Assets;
use nara_core::Affine2;
use nara_render_2d::{
    mesh2d::{ShaderMaterial2d, skin::world_palette},
    prelude::{
        Mesh2d, Mesh2dAsset, Sprite, TextureRegion, TileAnimationClock, TileIndex, TileSet, Tilemap,
    },
    sprite::PainterOrder,
    sprite_render::{scene_order, sprite_quads},
};
use nara_render_data::MaterialParameterOverrides;

impl Source<'_> {
    pub(super) fn flat(&self, out: &mut FrozenCaptureSnapshot, images: &mut Images) {
        let w = self.world;
        let e = self.entity;
        let sprite = w.get::<Sprite>(e);
        let mesh = w.get::<Mesh2d>(e);
        let map = w.get::<Tilemap>(e);
        if sprite.is_none() && mesh.is_none() && map.is_none() {
            return;
        }
        let xy = |axis: Vec4| axis.truncate().truncate();
        let affine = Affine2::from_cols(
            xy(self.model.x_axis),
            xy(self.model.y_axis),
            xy(self.model.w_axis),
        );
        let order = scene_order(w, e);
        let overrides = w.get::<MaterialParameterOverrides>(e);
        let tint = overrides.and_then(MaterialParameterOverrides::base_color);
        let custom_fields = overrides.is_some_and(|o| !o.shader_overrides().is_empty());
        let shader = w.get::<ShaderMaterial2d>(e);
        let mut push =
            |kind, vertices: Vec<Vertex>, mut surface: Surface, painter: Option<PainterOrder>| {
                let indices = (0..vertices.len() as u32)
                    .step_by(3)
                    .map(|i| [i, i + 1, i + 2])
                    .collect();
                let Some((geometry, painter)) =
                    Geometry::new(vertices, indices).zip(painter).filter(|_| {
                        Self::valid(self.model) && affine.matrix2.determinant().abs() > 1e-12
                    })
                else {
                    self.skip(out, true, 1, RenderLayers::default());
                    return;
                };
                // Arbitrary shader displacement and coverage cannot be reproduced by the stock pass.
                surface.missing |= custom_fields;
                if let Some(shader) = shader {
                    surface.alpha = shader.generation().declaration().alpha_mode();
                    surface.missing = true;
                }
                let mut draw = self.draw(kind, geometry, surface);
                draw.order = Some(painter);
                out.draws.push(draw);
            };
        if let Some(sprite) = sprite {
            let m = &sprite.material;
            let surface = images.surface(w, m.texture.as_ref(), m.sampler, m.alpha_mode, false);
            let mut vertices = Vec::new();
            let painter = sprite_quads(
                w,
                e,
                affine,
                surface.image.as_ref().map(|i| i.extent()),
                |center, x, y, start, span| {
                    for uv in [Vec2::Y, Vec2::ONE, Vec2::X, Vec2::Y, Vec2::X, Vec2::ZERO] {
                        let point = center + x * (2. * uv.x - 1.) + y * (1. - 2. * uv.y);
                        vertices.push(Vertex {
                            point: point.extend(0.),
                            normal: Vec3::Z,
                            uv: start + span * uv,
                            tint: rgba(tint.unwrap_or(m.tint)),
                        });
                    }
                },
            );
            push(SomDrawKind::Sprite2d, vertices, surface, painter);
        }
        if let Some(mesh) = mesh {
            let surface = images.surface(
                w,
                mesh.texture.as_ref(),
                Default::default(),
                mesh.alpha_mode,
                false,
            );
            let vertices = w
                .get_resource::<Assets<Mesh2dAsset>>()
                .and_then(|a| a.get(mesh.mesh))
                .and_then(|asset| {
                    let skin = if let Some(weights) = asset.skin_weights() {
                        Some((weights, world_palette(w)(e, affine, asset)?))
                    } else {
                        None
                    };
                    Some(
                        asset
                            .indices()
                            .iter()
                            .map(|&index| {
                                let i = index as usize;
                                let v = &asset.vertices()[i];
                                let mut position = v.position;
                                if let Some((weights, palette)) = &skin {
                                    let influence = weights[i];
                                    let total = influence.weights.iter().sum::<f32>();
                                    position = Vec2::ZERO;
                                    for (joint, weight) in
                                        influence.joints.into_iter().zip(influence.weights)
                                    {
                                        if weight > 0. {
                                            position += palette[usize::from(joint)]
                                                .transform_point2(v.position)
                                                * (weight / total);
                                        }
                                    }
                                }
                                Vertex {
                                    point: affine.transform_point2(position).extend(0.),
                                    normal: Vec3::Z,
                                    uv: v.uv,
                                    tint: Vec4::from_array(v.color)
                                        * rgba(tint.unwrap_or(mesh.tint)),
                                }
                            })
                            .collect(),
                    )
                })
                .unwrap_or_default();
            push(
                SomDrawKind::Mesh2d,
                vertices,
                surface,
                PainterOrder {
                    layer: mesh.layer,
                    z: mesh.z_order,
                    ..Default::default()
                }
                .resolve(order, affine),
            );
        }
        if let Some(map) = map {
            let set = map.resolved_tileset(w.get_resource::<Assets<TileSet>>());
            let elapsed = w
                .get_resource::<TileAnimationClock>()
                .map_or(0, |clock| clock.elapsed_ms);
            let material = set.map(TileSet::material).cloned().unwrap_or_default();
            let surface = images.surface(
                w,
                material.texture.as_ref(),
                material.sampler,
                material.alpha_mode,
                false,
            );
            let mut skipped = 0;
            for (coord, cell) in map.cells() {
                let center =
                    (Vec2::new(coord.x as f32, coord.y as f32) + Vec2::splat(0.5)) * map.tile_size;
                let region = if let Some(set) = set.filter(|_| material.texture.is_some()) {
                    let Some(region) = set.normalized_region(TileIndex(
                        set.resolve_animated_tile(cell.tile.0, elapsed),
                    )) else {
                        skipped += 1;
                        continue;
                    };
                    TextureRegion::new(region.min, region.size)
                } else if map.tileset.is_some() && set.is_none() {
                    skipped += 1;
                    continue;
                } else {
                    TextureRegion::FULL
                };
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
                    }
                    .resolve(order, affine),
                );
            }
            if skipped > 0 {
                self.skip(out, true, skipped, RenderLayers::default());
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

#[cfg(test)]
mod tests {
    use super::*;
    use nara_asset::image::{ImageColorSpace, ImageExtent, ImageFormat};
    use nara_core::Affine3A;
    use nara_render_2d::{
        mesh2d::{Bone2d, Mesh2dVertex, MeshSkin2d, Skeleton2d, SkinWeight2d},
        sprite::{NineSlice, SpriteScaleMode},
        tilemap::{TileAtlasLayout, TileCell, TileCoord},
    };
    use nara_scene::spatial::{GlobalRenderOrder2d, RenderOrder2d};
    fn image() -> ImageAsset {
        ImageAsset::new(
            ImageExtent::new(4, 4),
            ImageFormat::Rgba8,
            ImageColorSpace::Srgb,
            vec![255; 64],
        )
        .unwrap()
    }
    #[test]
    fn published_zero_and_inherited_sort_ignore_spatial_z_and_child_identity() {
        let mut w = World::new();
        let sprite = || Sprite::from_color(Vec2::ONE, Color::WHITE);
        let at = |z| GlobalTransform::from_affine(Affine3A::from_translation(Vec3::Z * z));
        let mut parent = sprite();
        parent.layer = 3;
        parent.sort_key = 11;
        let root = w
            .spawn((
                parent,
                at(0.),
                EntityIdentity("00000000-0000-4000-8000-000000000001".parse().unwrap()),
                GlobalRenderOrder2d {
                    sub_order: 2.,
                    ..Default::default()
                },
            ))
            .id();
        let mut child = sprite();
        child.inherit_sort = true;
        let kid = w.spawn((child, ChildOf(root), at(-90.))).id();
        let low = w
            .spawn((
                sprite(),
                at(100.),
                RenderOrder2d {
                    layer: 20,
                    ..Default::default()
                },
                GlobalRenderOrder2d::default(),
            ))
            .id();
        let high = w
            .spawn((
                sprite(),
                at(-100.),
                GlobalRenderOrder2d {
                    sub_order: 1.,
                    ..Default::default()
                },
            ))
            .id();
        let snap = FrozenCaptureSnapshot::extract(&w, 1);
        assert_eq!(
            snap.draws.iter().map(|d| d.entity).collect::<Vec<_>>(),
            [low, high, root, kid]
        );
        assert_eq!(snap.draws[3].order, snap.draws[2].order);
        assert!(snap.draws[3].key.is_none());
    }
    #[test]
    fn invalid_atlas_cells_are_skipped_and_sliced_sprites_keep_borders() {
        let mut w = World::new();
        let mut sets = Assets::<TileSet>::default();
        let handle = nara_asset::allocate_anonymous_handle().unwrap();
        sets.insert(
            handle,
            TileSet::from_image(
                TextureRef::inline(image()),
                TileAtlasLayout::grid(Vec2::splat(4.), 1, 1),
            ),
        );
        w.insert_resource(sets);
        let map = Tilemap::new(Vec2::ONE)
            .with_tileset(handle)
            .with_cell(TileCoord::new(0, 0), TileCell::new(TileIndex(0)))
            .with_cell(TileCoord::new(1, 0), TileCell::new(TileIndex(1)));
        w.spawn((map, GlobalTransform::default()));
        let mut sprite = Sprite::from_image(image(), Vec2::splat(8.));
        sprite.scale_mode = SpriteScaleMode::Sliced(NineSlice::new(1., 1., 1., 1.));
        w.spawn((sprite, GlobalTransform::default()));
        let snap = FrozenCaptureSnapshot::extract(&w, 1);
        assert_eq!(snap.coverage(true, u64::MAX).skipped_instances, 1);
        assert_eq!(snap.draws.len(), 2);
        let sprite = snap
            .draws
            .iter()
            .find(|d| d.kind == SomDrawKind::Sprite2d)
            .unwrap();
        assert_eq!(sprite.geometry.vertex_count(), 54);
        let v = sprite.geometry.vertices[1];
        assert_eq!((v.point.x, v.uv.x), (-3., 0.25));
    }
    #[test]
    fn skinned_mesh_follows_joint_and_material_override() {
        use nara_render_data::{MaterialAnimationTarget, MaterialParameterValue};
        let mut w = World::new();
        let bone = w
            .spawn((
                Bone2d::new(Affine2::IDENTITY),
                GlobalTransform::from_affine(Affine3A::from_translation(Vec3::X * 4.)),
            ))
            .id();
        let mut assets = Assets::<Mesh2dAsset>::default();
        let verts = [Vec2::ZERO, Vec2::X, Vec2::Y]
            .map(|position| Mesh2dVertex {
                position,
                uv: Vec2::ZERO,
                color: [1.; 4],
            })
            .to_vec();
        let mesh = Mesh2d::from_geometry(
            &mut assets,
            Mesh2dAsset::new_skinned(verts, vec![0, 1, 2], vec![SkinWeight2d::rigid(0); 3])
                .unwrap(),
        )
        .unwrap();
        w.insert_resource(assets);
        let mut overrides = MaterialParameterOverrides::default();
        overrides
            .set(
                MaterialAnimationTarget::BaseColor,
                MaterialParameterValue::Color(Color::GREEN),
            )
            .unwrap();
        w.spawn((
            mesh.clone(),
            GlobalTransform::default(),
            MeshSkin2d::default(),
            Skeleton2d {
                joints: vec![bone.into()],
            },
            overrides,
        ));
        w.spawn((mesh, GlobalTransform::default()));
        let snap = FrozenCaptureSnapshot::extract(&w, 1);
        assert_eq!(snap.coverage(true, u64::MAX).skipped_draws, 1);
        assert_eq!(snap.draws[0].bounds[0], Vec3::X * 4.);
        assert_eq!(snap.draws[0].geometry.vertices[0].tint, rgba(Color::GREEN));
    }
}

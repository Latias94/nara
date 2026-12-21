use std::sync::Arc;

use nara_asset::{AssetResolver, AssetSlot, image::ImageAsset, model::MeshAsset};
use nara_core::{Quat, Vec2, Vec3};
use nara_ecs::{CachedQuery, EntityRef, World};
use nara_render_data::{CameraPresentationPoses3d, RenderLayers};
use nara_scene::spatial::{GlobalTransform, InheritedVisibility};

use super::{
    Billboard3d, BillboardAlignment3d, FULL_UV_RECT, MAX_VFX_INSTANCES_PER_FRAME,
    ParticleEmitter3d, ParticleShape3d, Trail3d, VfxBlend3d, VfxBlendMode, nonnegative,
    particle::emitter_orientation, visible_color,
};

#[derive(Default)]
pub(crate) struct VfxQueries {
    billboards: CachedQuery<(
        EntityRef<'static>,
        &'static Billboard3d,
        &'static GlobalTransform,
    )>,
    emitters: CachedQuery<(EntityRef<'static>, &'static ParticleEmitter3d)>,
    trails: CachedQuery<(EntityRef<'static>, &'static Trail3d)>,
}

#[derive(Default)]
pub(crate) struct VfxScene {
    pub(crate) items: Vec<VfxItem>,
    pub(crate) styles: Vec<VfxStyle>,
}

pub(crate) struct VfxStyle {
    pub(crate) entity: nara_ecs::Entity,
    pub(crate) image: Option<ImageAsset>,
    pub(crate) mesh: Option<Arc<MeshAsset>>,
    pub(crate) layers: RenderLayers,
    pub(crate) blend: VfxBlendMode,
}

pub(crate) struct VfxItem {
    pub(crate) geometry: VfxGeometry,
    pub(crate) soft_depth: f32,
    pub(crate) style: usize,
    pub(crate) uv_rect: [f32; 4],
}

pub(crate) enum VfxGeometry {
    Quad {
        center: [f64; 3],
        size: Vec2,
        color: [f32; 4],
        facing: QuadFacing,
    },
    Mesh {
        center: [f64; 3],
        orientation: Quat,
        scale: f32,
        color: [f32; 4],
    },
    Ribbon {
        start: RibbonPoint,
        end: RibbonPoint,
    },
}

pub(crate) enum QuadFacing {
    Screen,
    YAxis,
    Velocity {
        velocity: Vec3,
        stretch_seconds: f32,
    },
}

#[derive(Clone, Copy)]
pub(crate) struct RibbonPoint {
    pub(crate) center: Vec3,
    pub(crate) tangent: Vec3,
    pub(crate) half_width: f32,
    pub(crate) color: [f32; 4],
    pub(crate) v: f32,
}

impl VfxScene {
    /// Checks the layers of effects that produced at least one captured instance.
    #[cfg(feature = "wgpu")]
    pub(crate) fn has_visible(&self, visibility: &nara_render_3d::ViewVisibility) -> bool {
        self.styles
            .iter()
            .any(|style| visibility.sees(style.entity, style.layers))
    }

    #[cfg(all(not(feature = "wgpu"), test))]
    pub(crate) fn has_visible(&self, layers: &RenderLayers) -> bool {
        self.styles
            .iter()
            .any(|style| layers.intersects(style.layers))
    }

    /// Builds an immutable snapshot. Planning and recording can capture the same world without
    /// advancing time, consuming bursts, or retaining obsolete texture products.
    pub(crate) fn capture_with_queries(
        &mut self,
        world: &World,
        layers: RenderLayers,
        queries: &mut VfxQueries,
    ) {
        self.items.clear();
        self.styles.clear();
        if layers.is_empty() {
            return;
        }
        // Bound each snapshot category independently. Only a view knows which candidates
        // survive its visibility mask and jittered frustum to consume the shared draw budget.
        self.capture_billboards(world, layers, queries);
        self.capture_emitters(world, layers, queries);
        self.capture_trails(world, layers, queries);
    }

    fn capture_billboards(
        &mut self,
        world: &World,
        layers: RenderLayers,
        queries: &mut VfxQueries,
    ) {
        for (entity, billboard, transform) in queries.billboards.iter(world) {
            if self.items.len() == MAX_VFX_INSTANCES_PER_FRAME {
                break;
            }
            let Some(entity_layers) = visible_layers(entity, layers) else {
                continue;
            };
            let affine = world
                .get_resource::<CameraPresentationPoses3d>()
                .map_or_else(
                    || transform.affine(),
                    |poses| poses.resolve(entity.id(), transform),
                );
            let center = Vec3::from(affine.translation);
            let size = Vec2::new(
                scaled_length(affine.transform_vector3(Vec3::X), billboard.size.x),
                scaled_length(affine.transform_vector3(Vec3::Y), billboard.size.y),
            );
            let color = visible_color(billboard.color);
            if !center.is_finite()
                || !size.is_finite()
                || size.min_element() <= 0.0
                || color[3] == 0.0
            {
                continue;
            }
            let facing = match billboard.alignment {
                BillboardAlignment3d::ScreenAligned => QuadFacing::Screen,
                BillboardAlignment3d::YAxis => QuadFacing::YAxis,
            };
            self.items.push(VfxItem {
                geometry: VfxGeometry::Quad {
                    center: center.as_dvec3().to_array(),
                    size,
                    color,
                    facing,
                },
                soft_depth: nonnegative(billboard.soft_depth),
                style: self.styles.len(),
                uv_rect: FULL_UV_RECT,
            });
            self.styles.push(style(
                world,
                billboard.texture.as_ref(),
                None,
                entity,
                entity_layers,
            ));
        }
    }

    fn capture_emitters(&mut self, world: &World, layers: RenderLayers, queries: &mut VfxQueries) {
        let limit = self.items.len() + MAX_VFX_INSTANCES_PER_FRAME;
        for (entity, emitter) in queries.emitters.iter(world) {
            if self.items.len() == limit {
                break;
            }
            let Some(entity_layers) = visible_layers(entity, layers) else {
                continue;
            };
            if emitter.particles().is_empty() {
                continue;
            }
            let settings = &emitter.settings;
            let first = self.items.len();
            let soft_depth = nonnegative(settings.soft_depth);
            let mesh = match &settings.shape {
                ParticleShape3d::Mesh(mesh) => Some(Arc::clone(mesh)),
                _ => None,
            };
            let style = style(
                world,
                settings.texture.as_ref(),
                mesh,
                entity,
                entity_layers,
            );
            let half_texel = style.image.as_ref().map_or(Vec2::ZERO, |image| {
                let extent = image.extent();
                Vec2::new(0.5 / extent.width as f32, 0.5 / extent.height as f32)
            });
            let local_frame = entity
                .get::<GlobalTransform>()
                .map(|global| {
                    world
                        .get_resource::<CameraPresentationPoses3d>()
                        .map_or_else(
                            || global.affine(),
                            |poses| poses.resolve(entity.id(), global),
                        )
                })
                .filter(|affine| affine.is_finite())
                .map(|affine| {
                    let orientation = if style.mesh.is_some() {
                        emitter_orientation(affine)
                    } else {
                        Quat::IDENTITY
                    };
                    (affine, orientation)
                });
            for particle in emitter.particles() {
                if self.items.len() == limit {
                    break;
                }
                let age = particle.normalized_age();
                let size = nonnegative(settings.size.sample(age));
                let color = visible_color(settings.color.sample(age));
                if size == 0.0 || color[3] == 0.0 {
                    continue;
                }
                let Some((center, velocity, orientation)) = particle.world_pose(local_frame) else {
                    continue;
                };
                let geometry = match &settings.shape {
                    ParticleShape3d::Mesh(_) => VfxGeometry::Mesh {
                        center,
                        orientation,
                        scale: size,
                        color,
                    },
                    shape => VfxGeometry::Quad {
                        center,
                        size: Vec2::splat(size),
                        color,
                        facing: match shape {
                            ParticleShape3d::VelocityStretched { stretch_seconds } => {
                                QuadFacing::Velocity {
                                    velocity,
                                    stretch_seconds: nonnegative(*stretch_seconds),
                                }
                            }
                            _ => QuadFacing::Screen,
                        },
                    },
                };
                self.items.push(VfxItem {
                    geometry,
                    soft_depth,
                    style: self.styles.len(),
                    uv_rect: flipbook_uv(emitter.flipbook, age, half_texel),
                });
            }
            if self.items.len() != first {
                self.styles.push(style);
            }
        }
    }

    fn capture_trails(&mut self, world: &World, layers: RenderLayers, queries: &mut VfxQueries) {
        let limit = self.items.len() + MAX_VFX_INSTANCES_PER_FRAME;
        for (entity, trail) in queries.trails.iter(world) {
            if self.items.len() == limit {
                break;
            }
            let Some(entity_layers) = visible_layers(entity, layers) else {
                continue;
            };
            let first = self.items.len();
            let soft_depth = nonnegative(trail.settings.soft_depth);
            let lifetime = nonnegative(trail.settings.lifetime);
            if lifetime == 0.0 {
                continue;
            }
            let points = trail.points();
            for (next, point) in points.iter().enumerate().skip(1) {
                if self.items.len() == limit {
                    break;
                }
                if point.break_before {
                    continue;
                }
                let start = ribbon_point(trail, next - 1, lifetime);
                let end = ribbon_point(trail, next, lifetime);
                if start.half_width.max(end.half_width) == 0.0
                    || start.color[3].max(end.color[3]) == 0.0
                {
                    continue;
                }
                self.items.push(VfxItem {
                    geometry: VfxGeometry::Ribbon { start, end },
                    soft_depth,
                    style: self.styles.len(),
                    uv_rect: FULL_UV_RECT,
                });
            }
            if self.items.len() != first {
                self.styles.push(style(
                    world,
                    trail.settings.texture.as_ref(),
                    None,
                    entity,
                    entity_layers,
                ));
            }
        }
    }
}

fn visible_layers(entity: EntityRef<'_>, active_layers: RenderLayers) -> Option<RenderLayers> {
    // Read optional components through EntityRef so capture works before they are registered.
    let layers = entity.get::<RenderLayers>().copied().unwrap_or_default();
    (active_layers.intersects(layers)
        && entity
            .get::<InheritedVisibility>()
            .is_none_or(|visibility| visibility.get()))
    .then_some(layers)
}

fn scaled_length(axis: Vec3, length: f32) -> f32 {
    (axis.as_dvec3().length() * f64::from(length)) as f32
}

fn style(
    world: &World,
    texture: Option<&AssetSlot<ImageAsset>>,
    mesh: Option<Arc<MeshAsset>>,
    entity: EntityRef<'_>,
    layers: RenderLayers,
) -> VfxStyle {
    VfxStyle {
        entity: entity.id(),
        image: AssetResolver::resolve(world, texture).value.cloned(),
        mesh,
        layers,
        blend: entity.get::<VfxBlend3d>().copied().unwrap_or_default().0,
    }
}

fn flipbook_uv(grid: Option<(u32, u32)>, age: f32, half_texel: Vec2) -> [f32; 4] {
    let Some((columns, rows)) = grid.filter(|&(columns, rows)| columns != 0 && rows != 0) else {
        return FULL_UV_RECT;
    };
    let frames = u64::from(columns) * u64::from(rows);
    let frame = ((f64::from(age) * frames as f64) as u64).min(frames - 1);
    let column = (frame % u64::from(columns)) as f32;
    let row = (frame / u64::from(columns)) as f32;
    let cell = Vec2::new(1.0 / columns as f32, 1.0 / rows as f32);
    // Keep linear sampling inside each tile at the base mip level.
    let mut inset = half_texel.min(cell * 0.5);
    if columns == 1 {
        inset.x = 0.0;
    }
    if rows == 1 {
        inset.y = 0.0;
    }
    let offset = Vec2::new(column, row) * cell + inset;
    let scale = cell - 2.0 * inset;
    [offset.x, offset.y, scale.x, scale.y]
}

fn ribbon_point(trail: &Trail3d, index: usize, lifetime: f32) -> RibbonPoint {
    let points = trail.points();
    let point = &points[index];
    let center = point.position.as_dvec3();
    let mut incoming = Vec3::ZERO;
    if index > 0 && !point.break_before {
        incoming = (center - points[index - 1].position.as_dvec3())
            .normalize_or_zero()
            .as_vec3();
    }
    let mut outgoing = Vec3::ZERO;
    if let Some(next) = points.get(index + 1).filter(|next| !next.break_before) {
        outgoing = (next.position.as_dvec3() - center)
            .normalize_or_zero()
            .as_vec3();
    }
    let tangent = (incoming + outgoing).try_normalize().unwrap_or(outgoing);
    let age = (point.age / lifetime).clamp(0.0, 1.0);
    RibbonPoint {
        center: point.position,
        tangent,
        half_width: nonnegative(trail.settings.width.sample(age)) * 0.5,
        color: visible_color(trail.settings.color.sample(age)),
        v: age,
    }
}

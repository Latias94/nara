use std::sync::Arc;

use nara_asset::{AssetResolver, AssetSlot, image::ImageAsset, model::MeshAsset};
use nara_core::{BoundingSphere, Quat, Vec2, Vec3};
use nara_ecs::{CachedQuery, Entity, EntityRef, World};
use nara_render_data::{CameraPresentationPoses, RenderLayers};
use nara_scene::spatial::{GlobalTransform, InheritedVisibility};

use super::{
    Billboard3d, BillboardAlignment3d, FULL_UV_RECT, ParticleEmitter3d, ParticleShape3d, Trail3d,
    VfxBlend3d, VfxBlendMode, nonnegative, particle::emitter_orientation, visible_color,
};

#[derive(Default)]
pub(crate) struct VfxQueries {
    billboards: CachedQuery<(
        EntityRef<'static>,
        &'static Billboard3d,
        &'static GlobalTransform,
    )>,
    emitters: CachedQuery<(EntityRef<'static>, &'static ParticleEmitter3d)>,
    sources: Vec<Entity>,
    blades: CachedQuery<(
        Entity,
        &'static super::BladeTrail3d,
        &'static super::blade::BladeHistory,
    )>,
    trails: CachedQuery<(EntityRef<'static>, &'static Trail3d)>,
}

#[derive(Default)]
pub(crate) struct VfxScene {
    pub(crate) stats: super::VfxBudgetStats,
    pub(crate) items: Vec<VfxItem>,
    pub(crate) styles: Vec<VfxStyle>,
    ranks: Vec<(std::cmp::Reverse<i32>, Entity)>,
}

pub(crate) struct VfxStyle {
    pub(crate) entity: nara_ecs::Entity,
    pub(crate) image: Option<ImageAsset>,
    pub(crate) mesh: Option<Arc<MeshAsset>>,
    pub(crate) layers: RenderLayers,
    pub(crate) blend: VfxBlendMode,
    pub(crate) lit: bool,
    pub(crate) reactive: bool,
}

#[cfg_attr(not(feature = "wgpu"), allow(dead_code))]
pub(crate) struct VfxItem {
    pub(crate) bounds: Option<BoundingSphere>,
    pub(crate) geometry: VfxGeometry,
    pub(crate) soft_depth: f32,
    pub(crate) style: usize,
    pub(crate) capture_index: u32,
    pub(crate) uv_rect: [f32; 4],
}

#[cfg_attr(not(feature = "wgpu"), allow(dead_code))]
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

#[cfg_attr(not(feature = "wgpu"), allow(dead_code))]
pub(crate) enum QuadFacing {
    Screen,
    YAxis,
    Velocity {
        velocity: Vec3,
        stretch_seconds: f32,
    },
}

#[derive(Clone, Copy)]
#[cfg_attr(not(feature = "wgpu"), allow(dead_code))]
pub(crate) struct RibbonPoint {
    pub(crate) center: Vec3,
    pub(crate) tangent: Vec3,
    pub(crate) axis: Option<Vec3>,
    pub(crate) half_width: f32,
    pub(crate) color: [f32; 4],
    pub(crate) v: f32,
}

type Eligible<'a> = dyn Fn(Entity, RenderLayers, Option<BoundingSphere>) -> bool + 'a;

struct Admission<'a> {
    eligible: &'a Eligible<'a>,
    limit: usize,
}
impl Admission<'_> {
    fn accept(
        &self,
        scene: &mut VfxScene,
        entity: Entity,
        layers: RenderLayers,
        bounds: Option<BoundingSphere>,
    ) -> bool {
        if !(self.eligible)(entity, layers, bounds) {
            scene.stats.filtered += 1;
            false
        } else if scene.items.len() >= self.limit {
            scene.stats.capture_dropped += 1;
            false
        } else {
            true
        }
    }
}

fn rank(world: &World, entity: Entity) -> (std::cmp::Reverse<i32>, Entity) {
    (
        std::cmp::Reverse(world.get::<super::VfxPriority>(entity).map_or(0, |p| p.0)),
        entity,
    )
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
    #[cfg(test)]
    pub(crate) fn capture_with_queries(
        &mut self,
        world: &World,
        layers: RenderLayers,
        queries: &mut VfxQueries,
    ) {
        self.capture_eligible(
            world,
            layers,
            queries,
            super::MAX_VFX_INSTANCES_PER_FRAME,
            &|_, _, _| true,
        );
    }

    pub(crate) fn capture_eligible(
        &mut self,
        world: &World,
        layers: RenderLayers,
        queries: &mut VfxQueries,
        limit: usize,
        eligible: &Eligible<'_>,
    ) {
        self.stats = Default::default();
        self.items.clear();
        self.styles.clear();
        if layers.is_empty() {
            return;
        }
        // Bound each snapshot category independently. Only a view knows which candidates
        // survive its visibility mask and jittered frustum to consume the shared draw budget.
        let mut admission = Admission { eligible, limit };
        self.capture_billboards(world, layers, queries, &admission);
        admission.limit = self.items.len() + limit;
        self.capture_emitters(world, layers, queries, &admission);
        admission.limit = self.items.len() + limit;
        self.capture_trails(world, layers, queries, &admission);
        admission.limit = self.items.len() + limit;
        self.capture_blades(world, layers, queries, &admission);
        self.stats.captured = self.items.len();
        if self.items.len() > limit {
            // Preserve authored particle and segment order within a source via capture_index.
            self.ranks.clear();
            self.ranks
                .extend(self.styles.iter().map(|style| rank(world, style.entity)));
            let ranks = &self.ranks;
            self.items
                .sort_unstable_by_key(|item| (ranks[item.style], item.capture_index));
        }
    }

    fn capture_blades(
        &mut self,
        world: &World,
        layers: RenderLayers,
        queries: &mut VfxQueries,
        admission: &Admission<'_>,
    ) {
        queries.sources.clear();
        queries
            .sources
            .extend(queries.blades.iter(world).map(|row| row.0));
        queries.sources.sort_unstable_by_key(|e| rank(world, *e));
        for &id in &queries.sources {
            let entity = world.entity(id);
            let Some(mask) = visible_layers(entity, layers) else {
                continue;
            };
            let blade = entity.get::<super::BladeTrail3d>().unwrap();
            let color = visible_color(blade.color);
            if nonnegative(blade.lifetime) == 0. || color[3] == 0. {
                continue;
            }
            let points = &entity.get::<super::blade::BladeHistory>().unwrap().points;
            let first = self.items.len();
            let convert = |p: &super::blade::Sample| RibbonPoint {
                center: p.center,
                tangent: Vec3::ZERO,
                axis: Some(p.axis),
                half_width: p.axis.length(),
                color,
                v: (p.age / blade.lifetime).clamp(0., 1.),
            };
            for (a, b) in points.iter().zip(points.iter().skip(1)) {
                if b.cut {
                    continue;
                }
                let bounds = BoundingSphere::new(
                    (a.center + b.center) * 0.5,
                    a.center.distance(b.center) * 0.5 + a.axis.length().max(b.axis.length()),
                );
                if admission.accept(self, id, mask, bounds) {
                    self.items.push(VfxItem {
                        bounds,
                        geometry: VfxGeometry::Ribbon {
                            start: convert(a),
                            end: convert(b),
                        },
                        soft_depth: nonnegative(blade.soft_depth),
                        style: self.styles.len(),
                        capture_index: self.items.len() as u32,
                        uv_rect: FULL_UV_RECT,
                    });
                }
            }
            if self.items.len() != first {
                let mut style = style(world, blade.texture.as_ref(), None, entity, mask);
                style.blend = entity.get::<VfxBlend3d>().map_or(blade.blend, |b| b.0);
                style.lit |= blade.lit;
                self.styles.push(style);
            }
        }
    }
    fn capture_billboards(
        &mut self,
        world: &World,
        layers: RenderLayers,
        queries: &mut VfxQueries,
        admission: &Admission<'_>,
    ) {
        let sources = &mut queries.sources;
        sources.clear();
        sources.extend(queries.billboards.iter(world).map(|row| row.0.id()));
        sources.sort_unstable_by_key(|e| rank(world, *e));
        for &id in sources.iter() {
            let entity = world.entity(id);
            let billboard = entity.get::<Billboard3d>().unwrap();
            let transform = entity.get::<GlobalTransform>().unwrap();
            let Some(entity_layers) = visible_layers(entity, layers) else {
                continue;
            };
            let affine = world.get_resource::<CameraPresentationPoses>().map_or_else(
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
            let bounds = BoundingSphere::new(center, 0.5 * size.length());
            if !admission.accept(self, entity.id(), entity_layers, bounds) {
                continue;
            }
            let facing = match billboard.alignment {
                BillboardAlignment3d::ScreenAligned => QuadFacing::Screen,
                BillboardAlignment3d::YAxis => QuadFacing::YAxis,
            };
            let capture_index = u32::try_from(self.items.len()).unwrap_or(u32::MAX);
            self.items.push(VfxItem {
                bounds,
                geometry: VfxGeometry::Quad {
                    center: center.as_dvec3().to_array(),
                    size,
                    color,
                    facing,
                },
                soft_depth: nonnegative(billboard.soft_depth),
                style: self.styles.len(),
                capture_index,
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

    fn capture_emitters(
        &mut self,
        world: &World,
        layers: RenderLayers,
        queries: &mut VfxQueries,
        admission: &Admission<'_>,
    ) {
        let sources = &mut queries.sources;
        sources.clear();
        sources.extend(queries.emitters.iter(world).map(|row| row.0.id()));
        sources.sort_unstable_by_key(|e| rank(world, *e));
        for &id in sources.iter() {
            let entity = world.entity(id);
            let emitter = entity.get::<ParticleEmitter3d>().unwrap();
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
                    world.get_resource::<CameraPresentationPoses>().map_or_else(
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
                let age = particle.normalized_age();
                let size = nonnegative(settings.size.sample(age));
                let color = visible_color(settings.color.sample(age));
                if size == 0.0 || color[3] == 0.0 {
                    continue;
                }
                let Some((center, velocity, orientation)) = particle.world_pose(local_frame) else {
                    continue;
                };
                let bounds = match &settings.shape {
                    ParticleShape3d::Mesh(mesh) => {
                        let bounds = mesh.bounds();
                        let radius =
                            (bounds.center().length() + bounds.half_extents().length()) * size;
                        particle_bounds(center, radius)
                    }
                    shape => {
                        let extra = match shape {
                            ParticleShape3d::VelocityStretched { stretch_seconds } => {
                                velocity.length() * nonnegative(*stretch_seconds)
                            }
                            _ => 0.0,
                        };
                        particle_bounds(center, size + extra)
                    }
                };
                if !admission.accept(self, entity.id(), entity_layers, bounds) {
                    continue;
                }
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
                let capture_index = u32::try_from(self.items.len()).unwrap_or(u32::MAX);
                self.items.push(VfxItem {
                    bounds,
                    geometry,
                    soft_depth,
                    style: self.styles.len(),
                    capture_index,
                    uv_rect: flipbook_uv(emitter.flipbook, age, half_texel),
                });
            }
            if self.items.len() != first {
                self.styles.push(style);
            }
        }
    }

    fn capture_trails(
        &mut self,
        world: &World,
        layers: RenderLayers,
        queries: &mut VfxQueries,
        admission: &Admission<'_>,
    ) {
        let sources = &mut queries.sources;
        sources.clear();
        sources.extend(queries.trails.iter(world).map(|row| row.0.id()));
        sources.sort_unstable_by_key(|e| rank(world, *e));
        for &id in sources.iter() {
            let entity = world.entity(id);
            let trail = entity.get::<Trail3d>().unwrap();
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
                let bounds = BoundingSphere::new(
                    (start.center + end.center) * 0.5,
                    start.center.distance(end.center) * 0.5 + start.half_width.max(end.half_width),
                );
                if !admission.accept(self, entity.id(), entity_layers, bounds) {
                    continue;
                }
                let capture_index = u32::try_from(self.items.len()).unwrap_or(u32::MAX);
                self.items.push(VfxItem {
                    bounds,
                    geometry: VfxGeometry::Ribbon { start, end },
                    soft_depth,
                    style: self.styles.len(),
                    capture_index,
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

fn particle_bounds(center: [f64; 3], radius: f32) -> Option<BoundingSphere> {
    let rounded = Vec3::from_array(center.map(|v| v as f32));
    let error = rounded.as_dvec3().distance(center.into());
    let radius = if error == 0. {
        radius
    } else {
        ((f64::from(radius) + error) as f32).next_up()
    };
    BoundingSphere::new(rounded, radius)
}

#[test]
fn rounded_particle_sphere_intersects_large_world_ortho_edge() {
    let origin = 1_048_576.0;
    let sphere = particle_bounds([origin + 1.09, 0., 0.], 0.005).unwrap();
    let relative = f64::from(sphere.center().x) - origin;
    assert!(relative > 1.1);
    assert!(relative - f64::from(sphere.radius()) <= 1.1);
}

#[test]
fn overflow_capture_unstable_sort_preserves_priority_and_capture_order() {
    let mut world = World::new();
    let low = world
        .spawn((
            Billboard3d {
                size: Vec2::ONE,
                ..Default::default()
            },
            GlobalTransform::IDENTITY,
            super::VfxPriority(1),
        ))
        .id();
    let mut trail = Trail3d::default();
    trail.settings.lifetime = 1.0;
    trail.advance(Vec3::new(0.0, 0.0, 0.0), 0.05);
    trail.advance(Vec3::new(1.0, 0.0, 0.0), 0.05);
    trail.advance(Vec3::new(2.0, 0.0, 0.0), 0.05);
    trail.advance(Vec3::new(3.0, 0.0, 0.0), 0.05);
    let high = world
        .spawn((trail, GlobalTransform::IDENTITY, super::VfxPriority(10)))
        .id();

    let mut scene = VfxScene::default();
    let mut queries = VfxQueries::default();
    scene.capture_eligible(&world, RenderLayers::ALL, &mut queries, 2, &|_, _, _| true);
    assert_eq!(scene.items.len(), 3);
    assert_eq!(scene.styles[scene.items[0].style].entity, high);
    assert_eq!(scene.styles[scene.items[1].style].entity, high);
    assert_eq!(scene.styles[scene.items[2].style].entity, low);
    // Authored segment order within the higher-priority trail is preserved.
    assert!(scene.items[0].capture_index < scene.items[1].capture_index);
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
        reactive: entity
            .get::<super::VfxLighting3d>()
            .is_some_and(|v| v.reactive),
        lit: entity.get::<super::VfxLighting3d>().is_some_and(|v| v.lit),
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
        axis: None,
        half_width: nonnegative(trail.settings.width.sample(age)) * 0.5,
        color: visible_color(trail.settings.color.sample(age)),
        v: age,
    }
}

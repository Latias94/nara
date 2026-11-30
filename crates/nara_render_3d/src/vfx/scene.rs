use std::sync::Arc;

use nara_asset::{AssetProductRef, image::ImageAsset, model::MeshAsset};
use nara_core::{Vec2, Vec3};
use nara_ecs::World;
use nara_scene::spatial::{GlobalTransform3d, InheritedVisibility};

use crate::resolve_image_product;

use super::{
    Billboard3d, BillboardAlignment3d, MAX_VFX_INSTANCES_PER_FRAME, ParticleEmitter3d,
    ParticleShape3d, Trail3d, nonnegative, visible_color,
};

#[derive(Default)]
pub(crate) struct VfxScene {
    pub(crate) items: Vec<VfxItem>,
    pub(crate) styles: Vec<VfxStyle>,
}

pub(crate) struct VfxStyle {
    pub(crate) image: Option<ImageAsset>,
    pub(crate) mesh: Option<Arc<MeshAsset>>,
}

pub(crate) struct VfxItem {
    pub(crate) geometry: VfxGeometry,
    pub(crate) soft_depth: f32,
    pub(crate) style: usize,
}

pub(crate) enum VfxGeometry {
    Quad {
        center: Vec3,
        size: Vec2,
        color: [f32; 4],
        facing: QuadFacing,
    },
    Mesh {
        center: Vec3,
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
    pub(crate) fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Builds an immutable snapshot. Planning and recording can capture the same world without
    /// advancing time, consuming bursts, or retaining obsolete texture products.
    pub(crate) fn capture(&mut self, world: &World) {
        self.items.clear();
        self.styles.clear();
        self.capture_billboards(world);
        self.capture_emitters(world);
        self.capture_trails(world);
    }

    fn capture_billboards(&mut self, world: &World) {
        let Some(mut query) = world.try_query::<(
            &Billboard3d,
            &GlobalTransform3d,
            Option<&InheritedVisibility>,
        )>() else {
            return;
        };
        for (billboard, transform, visibility) in query.iter(world) {
            if self.items.len() == MAX_VFX_INSTANCES_PER_FRAME {
                break;
            }
            if !visible(visibility) {
                continue;
            }
            let affine = transform.affine();
            let center = transform.translation();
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
                    center,
                    size,
                    color,
                    facing,
                },
                soft_depth: nonnegative(billboard.soft_depth),
                style: self.styles.len(),
            });
            self.styles.push(style(world, billboard.texture, None));
        }
    }

    fn capture_emitters(&mut self, world: &World) {
        let Some(mut query) =
            world.try_query::<(&ParticleEmitter3d, Option<&InheritedVisibility>)>()
        else {
            return;
        };
        for (emitter, visibility) in query.iter(world) {
            if self.items.len() == MAX_VFX_INSTANCES_PER_FRAME {
                break;
            }
            if !visible(visibility) {
                continue;
            }
            let settings = &emitter.settings;
            let first = self.items.len();
            let soft_depth = nonnegative(settings.soft_depth);
            for particle in emitter.particles() {
                if self.items.len() == MAX_VFX_INSTANCES_PER_FRAME {
                    break;
                }
                let age = particle.normalized_age();
                let size = nonnegative(settings.size.sample(age));
                let color = visible_color(settings.color.sample(age));
                if size == 0.0 || color[3] == 0.0 {
                    continue;
                }
                let center = particle.position;
                let geometry = match &settings.shape {
                    ParticleShape3d::Mesh(_) => VfxGeometry::Mesh {
                        center,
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
                                    velocity: particle.velocity,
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
                });
            }
            if self.items.len() != first {
                let mesh = match &settings.shape {
                    ParticleShape3d::Mesh(mesh) => Some(Arc::clone(mesh)),
                    _ => None,
                };
                self.styles.push(style(world, settings.texture, mesh));
            }
        }
    }

    fn capture_trails(&mut self, world: &World) {
        let Some(mut query) = world.try_query::<(&Trail3d, Option<&InheritedVisibility>)>() else {
            return;
        };
        for (trail, visibility) in query.iter(world) {
            if self.items.len() == MAX_VFX_INSTANCES_PER_FRAME {
                break;
            }
            if !visible(visibility) {
                continue;
            }
            let first = self.items.len();
            let soft_depth = nonnegative(trail.settings.soft_depth);
            let lifetime = nonnegative(trail.settings.lifetime);
            if lifetime == 0.0 {
                continue;
            }
            let points = trail.points();
            for (next, point) in points.iter().enumerate().skip(1) {
                if self.items.len() == MAX_VFX_INSTANCES_PER_FRAME {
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
                });
            }
            if self.items.len() != first {
                self.styles.push(style(world, trail.settings.texture, None));
            }
        }
    }
}

fn visible(visibility: Option<&InheritedVisibility>) -> bool {
    visibility.is_none_or(|visibility| visibility.get())
}

fn scaled_length(axis: Vec3, length: f32) -> f32 {
    (axis.as_dvec3().length() * f64::from(length)) as f32
}

fn style(
    world: &World,
    texture: Option<AssetProductRef>,
    mesh: Option<Arc<MeshAsset>>,
) -> VfxStyle {
    VfxStyle {
        image: texture
            .and_then(|reference| resolve_image_product(world, reference))
            .cloned(),
        mesh,
    }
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

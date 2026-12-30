use std::{
    f32::consts::{PI, TAU},
    sync::Arc,
};

use nara_asset::image::{ImageAsset, SamplerDescriptor};
use nara_core::{Affine3A, EntityUuid, Vec2, Vec3};
use nara_render_data::RenderLayers;
use nara_render_data_3d::{AreaLight3d, LightCookie3d};

use super::texture::{rgb, sample};

const MAX_RADIANCE: f32 = nara_core::MAX_HALF_FLOAT;

pub(super) struct Light {
    rgb: Vec3,
    kind: LightKind,
    cookie: Option<Cookie>,
    pub(super) layers: RenderLayers,
    pub(super) shadows_enabled: bool,
    pub(super) uuid: Option<EntityUuid>,
}

enum LightKind {
    Directional(Vec3),
    Local {
        position: Vec3,
        range: f32,
        cone: Option<Cone>,
    },
    Area {
        center: Vec3,
        offsets: [Vec3; 4],
        normal: Vec3,
        root_area: f32,
        range: f32,
        two_sided: bool,
    },
}

struct Cone {
    forward: Vec3,
    inner_cos: f32,
    outer_cos: f32,
    uv_scale: f32,
}

pub(super) struct LightSample {
    pub(super) direction: Vec3,
    pub(super) distance: f32,
    pub(super) radiance: Vec3,
}

#[derive(Clone)]
pub(super) struct Cookie {
    image: Arc<ImageAsset>,
    position: Vec3,
    axes: [Vec3; 3],
    tile_inverse: Vec2,
    uv_scale: Vec2,
    uv_offset: Vec2,
    intensity: f32,
}

impl Cookie {
    pub(super) fn new(
        image: Arc<ImageAsset>,
        component: &LightCookie3d,
        world: Affine3A,
    ) -> Option<Self> {
        // Match the rolled projector frame from LightCookie3d while retaining affine shear.
        let forward = world.transform_vector3(Vec3::NEG_Z).try_normalize()?;
        let right = world.transform_vector3(Vec3::X).try_normalize()?;
        let up = right.cross(forward).try_normalize()?;
        Some(Self {
            image,
            position: world.translation.into(),
            axes: [forward.cross(up), up, forward],
            tile_inverse: component.directional_tile_inverse()?,
            uv_scale: component.uv_scale,
            uv_offset: component.uv_offset,
            intensity: component.intensity,
        })
    }

    fn filter(&self, kind: &LightKind, point: Vec3, direction_to_light: Vec3) -> Vec3 {
        let [right, up, forward] = self.axes;
        let projected = match kind {
            LightKind::Directional(_) => {
                // Wrap in tile space before narrowing, as with the GPU camera-origin offset.
                let delta = point.as_dvec3() - self.position.as_dvec3();
                let x = delta.dot(right.as_dvec3()) * f64::from(self.tile_inverse.x) + 0.5;
                let y = -delta.dot(up.as_dvec3()) * f64::from(self.tile_inverse.y) + 0.5;
                Vec2::new((x - x.floor()) as f32, (y - y.floor()) as f32)
            }
            LightKind::Local { cone, .. } => {
                let ray = -direction_to_light;
                let (x, y, z) = (ray.dot(right), ray.dot(up), ray.dot(forward));
                if let Some(cone) = cone {
                    Vec2::new(x, -y) * (cone.uv_scale / z.max(1.0e-6)) + Vec2::splat(0.5)
                } else {
                    let longitude = if x.abs().max(z.abs()) > 1.0e-6 {
                        x.atan2(z)
                    } else {
                        0.0
                    };
                    Vec2::new(longitude / TAU + 0.5, y.clamp(-1.0, 1.0).acos() / PI)
                }
            }
            LightKind::Area { .. } => return Vec3::ONE,
        };
        let mut uv = projected * self.uv_scale + self.uv_offset;
        if !uv.is_finite() {
            return Vec3::ONE;
        }
        match kind {
            LightKind::Directional(_) => uv -= uv.floor(),
            LightKind::Local { cone: Some(_), .. } => {
                if !uv.cmpge(Vec2::ZERO).all() || !uv.cmple(Vec2::ONE).all() {
                    return Vec3::splat(1.0 - self.intensity);
                }
            }
            LightKind::Local { cone: None, .. } => uv.x -= uv.x.floor(),
            LightKind::Area { .. } => {}
        }
        let color = sample(&self.image, uv, SamplerDescriptor::LINEAR_CLAMP).truncate();
        Vec3::ONE.lerp(color, self.intensity)
    }
}

impl Light {
    pub(super) fn directional(
        forward: Vec3,
        rgb: Vec3,
        layers: RenderLayers,
        shadows_enabled: bool,
    ) -> Self {
        Self {
            rgb,
            kind: LightKind::Directional(-forward),
            layers,
            shadows_enabled,
            cookie: None,
            uuid: None,
        }
    }

    pub(super) fn local(
        position: Vec3,
        range: f32,
        rgb: Vec3,
        cone: Option<(Vec3, f32, f32)>,
        layers: RenderLayers,
        shadows_enabled: bool,
    ) -> Self {
        let cone = cone.map(|(forward, inner, outer)| {
            let (sin, cos) = outer.sin_cos();
            Cone {
                forward,
                inner_cos: inner.cos(),
                outer_cos: cos,
                uv_scale: 0.5 * cos.max(0.0) / sin.max(1.0e-6),
            }
        });
        Self {
            rgb,
            kind: LightKind::Local {
                position,
                range,
                cone,
            },
            layers,
            shadows_enabled,
            cookie: None,
            uuid: None,
        }
    }

    pub(super) fn area(light: AreaLight3d, world: Affine3A, layers: RenderLayers) -> Option<Self> {
        // Use the full affine to construct the same parallelogram and normal as world_rect.
        let right = world.transform_vector3(Vec3::X) * (light.width * 0.5);
        let up = world.transform_vector3(Vec3::Y) * (light.height * 0.5);
        let area = up.as_dvec3().cross(right.as_dvec3());
        let quarter_area = area.length() as f32;
        if !quarter_area.is_normal() {
            return None;
        }
        let mut normal = area.try_normalize()?;
        if normal.dot(world.transform_vector3(Vec3::NEG_Z).as_dvec3()) < 0.0 {
            normal = -normal;
        }
        // area_light.wesl uses two equal-weight Gauss–Legendre nodes on each axis.
        const NODE: f32 = 0.577_350_26;
        let offsets = std::array::from_fn(|index| {
            let x = if index & 1 == 0 { -NODE } else { NODE };
            let y = if index & 2 == 0 { -NODE } else { NODE };
            right * x + up * y
        });
        Some(Self {
            rgb: limit(rgb(light.color) * light.intensity),
            kind: LightKind::Area {
                center: world.translation.into(),
                offsets,
                normal: normal.as_vec3(),
                root_area: quarter_area.sqrt(),
                range: light.range,
                two_sided: light.two_sided,
            },
            layers,
            shadows_enabled: false,
            cookie: None,
            uuid: None,
        })
    }

    pub(super) fn with_cookie(mut self, cookie: Option<Cookie>) -> Self {
        self.cookie = cookie;
        self
    }

    pub(super) fn extent(&self) -> Option<(Vec3, Vec3)> {
        let (center, radius) = match self.kind {
            LightKind::Directional(_) => return None,
            LightKind::Local {
                position, range, ..
            } => (position, Vec3::splat(range)),
            LightKind::Area {
                center,
                offsets,
                range,
                ..
            } => (
                center,
                Vec3::splat(range)
                    + offsets
                        .map(Vec3::abs)
                        .into_iter()
                        .fold(Vec3::ZERO, Vec3::max),
            ),
        };
        Some((center - radius, center + radius))
    }
    pub(super) fn samples_at(&self, origin: Vec3) -> impl Iterator<Item = LightSample> + '_ {
        let count = if matches!(self.kind, LightKind::Area { .. }) {
            4
        } else {
            1
        };
        (0..count).filter_map(move |index| self.sample_at(origin, index))
    }

    fn sample_at(&self, origin: Vec3, index: usize) -> Option<LightSample> {
        let (direction, distance, attenuation) = match self.kind {
            LightKind::Directional(direction) => (direction, f32::INFINITY, 1.0),
            LightKind::Local {
                position,
                range,
                ref cone,
            } => {
                let delta = position - origin;
                let direction = delta.try_normalize()?;
                let distance = delta.length();
                let window = range_window(distance / range)?;
                let cone = cone.as_ref().map_or(1.0, |cone| {
                    let cosine = -direction.dot(cone.forward);
                    ((cosine - cone.outer_cos) / (cone.inner_cos - cone.outer_cos).max(0.00001))
                        .clamp(0.0, 1.0)
                        .powi(2)
                });
                (
                    direction,
                    distance,
                    window * cone / delta.length_squared().max(0.01),
                )
            }
            LightKind::Area {
                center,
                offsets,
                normal,
                root_area,
                range,
                two_sided,
            } => {
                let delta = center - origin + offsets[index];
                let ratio = (delta / range).length();
                let window = range_window(ratio)?;
                let direction = delta.try_normalize()?;
                let distance = ratio * range;
                let cosine = -direction.dot(normal);
                let facing = if two_sided {
                    cosine.abs()
                } else {
                    cosine.max(0.0)
                };
                let root_solid_angle = root_area / distance.max(0.1).max(root_area * 0.797_884_6);
                (
                    direction,
                    distance,
                    root_solid_angle.powi(2) * facing * window,
                )
            }
        };
        if attenuation <= 0.0 {
            return None;
        }
        let filter = self.cookie.as_ref().map_or(Vec3::ONE, |cookie| {
            cookie.filter(&self.kind, origin, direction)
        });
        Some(LightSample {
            direction,
            distance,
            radiance: limit(self.rgb * filter * attenuation),
        })
    }
}

pub(super) fn shadowmask_lights(lights: &[Light], layers: RenderLayers) -> Vec<EntityUuid> {
    let mut identities = std::collections::BTreeMap::new();
    for light in lights {
        if let Some(uuid) = light.uuid {
            let eligible = light.shadows_enabled && light.layers.intersects(layers);
            // Each channel addresses a single runtime emitter. Entities with two emitters
            // share a UUID and therefore keep their real-time visibility.
            identities
                .entry(uuid)
                .and_modify(|eligible| *eligible = false)
                .or_insert(eligible);
        }
    }
    identities
        .into_iter()
        .filter_map(|(uuid, eligible)| eligible.then_some(uuid))
        .take(4)
        .collect()
}

fn range_window(ratio: f32) -> Option<f32> {
    (ratio < 1.0).then(|| (1.0 - ratio.powi(4)).powi(2))
}

pub(super) fn limit(color: Vec3) -> Vec3 {
    color.clamp(Vec3::ZERO, Vec3::splat(MAX_RADIANCE))
}

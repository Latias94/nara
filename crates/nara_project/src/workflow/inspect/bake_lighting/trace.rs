use std::{
    f32::consts::{PI, TAU},
    sync::Arc,
};

use nara_asset::{
    image::{ImageAsset, SamplerDescriptor},
    model::{MaterialAlphaMode, TextureUvSet, UvTransform2d},
};
use nara_core::{Vec2, Vec3, Vec4};
use nara_render_data::{IrradianceSh3d, RenderLayers};

use super::{BakeError, environment::Environment, texture::sample};

const MAX_RADIANCE: f32 = 65_504.0;

#[derive(Clone)]
pub(super) struct Triangle {
    pub(super) positions: [Vec3; 3],
    pub(super) normals: [Vec3; 3],
    pub(super) normal: Vec3,
    pub(super) albedo: Vec3,
    pub(super) emissive: Vec3,
    pub(super) alpha_mode: MaterialAlphaMode,
    pub(super) double_sided: bool,
    pub(super) layers: RenderLayers,
    pub(super) casts_shadows: bool,
    pub(super) receives_shadows: bool,
    pub(super) use_vertex_colors: bool,
    pub(super) colors: [Vec3; 3],
    pub(super) color_alpha: [f32; 3],
    pub(super) base_alpha: f32,
    pub(super) uv0: Option<[Vec2; 3]>,
    pub(super) uv1: Option<[Vec2; 3]>,
    pub(super) base_texture: Option<TextureSample>,
    pub(super) emissive_texture: Option<TextureSample>,
}

#[derive(Clone)]
pub(super) struct TextureSample {
    pub(super) image: Arc<ImageAsset>,
    pub(super) sampler: SamplerDescriptor,
    pub(super) uv_set: TextureUvSet,
    pub(super) transform: UvTransform2d,
}

impl Triangle {
    pub(super) fn interpolate(values: [Vec3; 3], bary: Vec2) -> Vec3 {
        values[0] * (1.0 - bary.x - bary.y) + values[1] * bary.x + values[2] * bary.y
    }

    pub(super) fn normal_at(&self, bary: Vec2) -> Vec3 {
        Self::interpolate(self.normals, bary)
            .try_normalize()
            .unwrap_or(self.normal)
    }

    fn hit(&self, ray: Ray) -> Option<(f32, Vec2, bool)> {
        let [a, b, c] = self.positions;
        let ab = b - a;
        let ac = c - a;
        let cross = ray.direction.cross(ac);
        let det = ab.dot(cross);
        if det == 0.0 || (det < 0.0 && !self.double_sided) {
            return None;
        }
        let offset = ray.origin - a;
        let u = offset.dot(cross) / det;
        let cross = offset.cross(ab);
        let v = ray.direction.dot(cross) / det;
        let distance = ac.dot(cross) / det;
        (u >= 0.0 && v >= 0.0 && u + v <= 1.0 && distance > 0.0 && distance < ray.limit)
            .then_some((distance, Vec2::new(u, v), det > 0.0))
    }

    fn uv_at(&self, set: TextureUvSet, bary: Vec2) -> Option<Vec2> {
        let values = match set {
            TextureUvSet::Uv0 => self.uv0,
            TextureUvSet::Uv1 => self.uv1,
        }?;
        Some(Self::interpolate_uv(values, bary))
    }

    fn texture_at(&self, texture: &TextureSample, bary: Vec2) -> Vec4 {
        self.uv_at(texture.uv_set, bary)
            .map(|uv| sample(&texture.image, texture.transform.apply(uv), texture.sampler))
            .unwrap_or(Vec4::ONE)
    }

    fn opacity_at(&self, bary: Vec2) -> f32 {
        let vertex_alpha = if self.use_vertex_colors {
            Self::interpolate_scalar(self.color_alpha, bary)
        } else {
            1.0
        };
        let texture_alpha = self
            .base_texture
            .as_ref()
            .map_or(1.0, |texture| self.texture_at(texture, bary).w);
        self.base_alpha * vertex_alpha * texture_alpha
    }

    fn ray_is_blocked(&self, bary: Vec2) -> bool {
        match self.alpha_mode {
            MaterialAlphaMode::Blend => false,
            MaterialAlphaMode::Mask { cutoff } => self.opacity_at(bary) >= cutoff,
            MaterialAlphaMode::Opaque => true,
        }
    }

    fn albedo_at(&self, bary: Vec2) -> Vec3 {
        let vertex = if self.use_vertex_colors {
            Self::interpolate(self.colors, bary)
        } else {
            Vec3::ONE
        };
        let texture = self.base_texture.as_ref().map_or(Vec3::ONE, |texture| {
            self.texture_at(texture, bary).truncate()
        });
        self.albedo * vertex * texture
    }

    fn emission_at(&self, bary: Vec2) -> Vec3 {
        self.emissive_texture
            .as_ref()
            .map_or(self.emissive, |texture| {
                self.emissive * self.texture_at(texture, bary).truncate()
            })
    }

    fn interpolate_uv(values: [Vec2; 3], bary: Vec2) -> Vec2 {
        values[0] * (1.0 - bary.x - bary.y) + values[1] * bary.x + values[2] * bary.y
    }

    fn interpolate_scalar(values: [f32; 3], bary: Vec2) -> f32 {
        values[0] * (1.0 - bary.x - bary.y) + values[1] * bary.x + values[2] * bary.y
    }

    fn bounds(&self) -> Bounds {
        let [a, b, c] = self.positions;
        Bounds {
            min: a.min(b).min(c),
            max: a.max(b).max(c),
        }
    }
}

#[derive(Clone, Copy)]
struct Ray {
    origin: Vec3,
    direction: Vec3,
    limit: f32,
}

#[derive(Clone, Copy)]
struct Bounds {
    min: Vec3,
    max: Vec3,
}

impl Bounds {
    fn union(self, other: Self) -> Self {
        Self {
            min: self.min.min(other.min),
            max: self.max.max(other.max),
        }
    }

    fn intersects(self, ray: Ray) -> bool {
        let (mut near, mut far) = (0.0_f32, ray.limit);
        for axis in 0..3 {
            let (position, direction) = (ray.origin[axis], ray.direction[axis]);
            if direction == 0.0 {
                if position < self.min[axis] || position > self.max[axis] {
                    return false;
                }
            } else {
                let a = (self.min[axis] - position) / direction;
                let b = (self.max[axis] - position) / direction;
                near = near.max(a.min(b));
                far = far.min(a.max(b));
                if near > far {
                    return false;
                }
            }
        }
        true
    }
}

struct Node {
    bounds: Bounds,
    content: NodeContent,
}
enum NodeContent {
    Leaf(std::ops::Range<usize>),
    Branch(Box<[Node; 2]>),
}

impl Node {
    fn build(triangles: &[Triangle], order: &mut [usize], start: usize) -> Option<Self> {
        let bounds = order
            .iter()
            .map(|&index| triangles[index].bounds())
            .reduce(Bounds::union)?;
        let content = if order.len() <= 6 {
            NodeContent::Leaf(start..start + order.len())
        } else {
            let span = bounds.max - bounds.min;
            let axis = if span.x >= span.y && span.x >= span.z {
                0
            } else if span.y >= span.z {
                1
            } else {
                2
            };
            let center = |index: usize| {
                let [a, b, c] = triangles[index].positions;
                a[axis] / 3.0 + b[axis] / 3.0 + c[axis] / 3.0
            };
            let median = order.len() / 2;
            order.select_nth_unstable_by(median, |&a, &b| {
                center(a).total_cmp(&center(b)).then(a.cmp(&b))
            });
            let (left, right) = order.split_at_mut(median);
            NodeContent::Branch(Box::new([
                Self::build(triangles, left, start)?,
                Self::build(triangles, right, start + median)?,
            ]))
        };
        Some(Self { bounds, content })
    }

    fn hit(
        &self,
        tracer: &Tracer,
        ray: &mut Ray,
        shadow: bool,
        layers: RenderLayers,
    ) -> Option<(usize, Vec2, bool)> {
        if !self.bounds.intersects(*ray) {
            return None;
        }
        match &self.content {
            NodeContent::Leaf(range) => {
                let mut best = None;
                for &index in &tracer.order[range.clone()] {
                    let triangle = &tracer.triangles[index];
                    if !layers.intersects(triangle.layers) || shadow && !triangle.casts_shadows {
                        continue;
                    }
                    if let Some((distance, bary, front_face)) = triangle.hit(*ray)
                        && triangle.ray_is_blocked(bary)
                    {
                        if shadow {
                            return Some((index, bary, front_face));
                        }
                        ray.limit = distance;
                        best = Some((index, bary, front_face));
                    }
                }
                best
            }
            NodeContent::Branch(children) => {
                let left = children[0].hit(tracer, ray, shadow, layers);
                if shadow && left.is_some() {
                    return left;
                }
                children[1].hit(tracer, ray, shadow, layers).or(left)
            }
        }
    }
}

pub(super) struct Light {
    rgb: Vec3,
    kind: LightKind,
    layers: RenderLayers,
    shadows_enabled: bool,
}
enum LightKind {
    Directional(Vec3),
    Local {
        position: Vec3,
        range: f32,
        cone: Option<(Vec3, f32, f32)>,
    },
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
        let cone = cone.map(|(forward, inner, outer)| (forward, inner.cos(), outer.cos()));
        Self {
            rgb,
            kind: LightKind::Local {
                position,
                range,
                cone,
            },
            layers,
            shadows_enabled,
        }
    }

    fn direction_at(&self, origin: Vec3) -> Option<(Vec3, f32, Vec3)> {
        match self.kind {
            LightKind::Directional(direction) => {
                (direction != Vec3::ZERO).then_some((direction, f32::INFINITY, limit(self.rgb)))
            }
            LightKind::Local {
                position,
                range,
                cone,
            } => {
                let delta = position - origin;
                let direction = delta.try_normalize()?;
                let distance = delta.length();
                if distance >= range {
                    return None;
                }
                let fade = (1.0 - (distance / range).powi(4)).max(0.0).powi(2);
                let cone = cone.map_or(1.0, |(forward, inner, outer)| {
                    let cosine = -direction.dot(forward);
                    ((cosine - outer) / (inner - outer).max(0.00001))
                        .clamp(0.0, 1.0)
                        .powi(2)
                });
                (cone > 0.0).then_some((
                    direction,
                    distance,
                    limit(self.rgb * (fade * cone / delta.length_squared().max(0.01))),
                ))
            }
        }
    }
}

pub(super) struct Tracer {
    pub(super) triangles: Vec<Triangle>,
    lights: Vec<Light>,
    ambient: Vec<(RenderLayers, Vec3)>,
    samples: u32,
    bounces: u32,
    include_direct: bool,
    order: Vec<usize>,
    bvh: Option<Node>,
}

impl Tracer {
    pub(super) fn new(
        triangles: Vec<Triangle>,
        lights: Vec<Light>,
        ambient: Vec<(RenderLayers, Vec3)>,
        samples: u32,
        bounces: u32,
        include_direct: bool,
    ) -> Self {
        let mut order: Vec<_> = (0..triangles.len()).collect();
        let bvh = Node::build(&triangles, &mut order, 0);
        Self {
            triangles,
            lights,
            ambient,
            samples,
            bounces,
            include_direct,
            order,
            bvh,
        }
    }

    fn direct(
        &self,
        origin: Vec3,
        normal: Vec3,
        geometric: Vec3,
        layers: RenderLayers,
        receives_shadows: bool,
    ) -> Vec3 {
        let start = offset(origin, geometric);
        self.lights
            .iter()
            .filter_map(|light| {
                if !layers.intersects(light.layers) {
                    return None;
                }
                let (direction, distance, radiance) = light.direction_at(origin)?;
                let cosine = normal.dot(direction);
                (cosine > 0.0
                    && geometric.dot(direction) > 0.0
                    && self.visible(
                        start,
                        direction,
                        distance,
                        layers,
                        receives_shadows && light.shadows_enabled,
                    ))
                .then_some(radiance * (cosine / PI))
            })
            .sum()
    }

    fn ambient(&self, layers: RenderLayers) -> Vec3 {
        self.ambient
            .iter()
            .filter(|(mask, _)| layers.intersects(*mask))
            .map(|(_, rgb)| *rgb)
            .sum()
    }

    fn visible(
        &self,
        origin: Vec3,
        direction: Vec3,
        limit: f32,
        layers: RenderLayers,
        shadows: bool,
    ) -> bool {
        if !shadows {
            return true;
        }
        self.bvh.as_ref().is_none_or(|node| {
            node.hit(
                self,
                &mut Ray {
                    origin,
                    direction,
                    limit,
                },
                true,
                layers,
            )
            .is_none()
        })
    }

    fn incoming(
        &self,
        origin: Vec3,
        direction: Vec3,
        rng: &mut Sampler,
        layers: RenderLayers,
        environment: &Environment,
    ) -> Vec3 {
        let mut ray = Ray {
            origin,
            direction,
            limit: f32::INFINITY,
        };
        let mut result = Vec3::ZERO;
        let mut weight = Vec3::ONE;
        for depth in 0..=self.bounces {
            let Some((index, bary, front_face)) = self
                .bvh
                .as_ref()
                .and_then(|tree| tree.hit(self, &mut ray, false, layers))
            else {
                result += weight * environment.sample(ray.direction);
                break;
            };
            let triangle = &self.triangles[index];
            if front_face || triangle.double_sided {
                result += weight * limit(triangle.emission_at(bary));
            }
            if depth == self.bounces {
                break;
            }
            let point = ray.origin + ray.direction * ray.limit;
            let sign = if front_face { 1.0 } else { -1.0 };
            let geometric = triangle.normal * sign;
            let normal = triangle.normal_at(bary) * sign;
            weight *= triangle.albedo_at(bary);
            result +=
                weight * self.direct(point, normal, geometric, layers, triangle.receives_shadows);
            if weight.max_element() == 0.0 {
                break;
            }
            if depth >= 3 {
                let survival = weight.max_element().clamp(0.05, 0.95);
                if rng.next() >= survival {
                    break;
                }
                weight /= survival;
            }
            let direction = hemisphere(normal, rng.pair());
            if direction.dot(geometric) <= 0.0 {
                break;
            }
            ray = Ray {
                origin: offset(point, geometric),
                direction,
                limit: f32::INFINITY,
            };
        }
        limit(result)
    }

    pub(super) fn irradiance(
        &self,
        index: usize,
        bary: Vec2,
        seed: u64,
        environment: &Environment,
        stop: &impl Fn() -> bool,
    ) -> Result<Vec3, BakeError> {
        let triangle = &self.triangles[index];
        let [a, b, c] = triangle.positions.map(Vec3::as_dvec3);
        let point = (a + (b - a) * f64::from(bary.x) + (c - a) * f64::from(bary.y)).as_vec3();
        let normal = triangle.normal_at(bary);
        let start = offset(point, triangle.normal);
        let mut incoming = Vec3::ZERO;
        for sample in 0..self.samples {
            if sample.is_multiple_of(64) && stop() {
                return Err(BakeError::Interrupted);
            }
            let mut sampler = Sampler::new(seed, sample);
            let direction = hemisphere(normal, sampler.stratified(sample, self.samples));
            if direction.dot(triangle.normal) > 0.0 {
                incoming +=
                    self.incoming(start, direction, &mut sampler, triangle.layers, environment);
            }
        }
        Ok(limit(
            (if self.include_direct {
                self.ambient(triangle.layers)
                    + self.direct(
                        point,
                        normal,
                        triangle.normal,
                        triangle.layers,
                        triangle.receives_shadows,
                    )
            } else {
                Vec3::ZERO
            }) + incoming / self.samples as f32,
        ))
    }

    pub(super) fn probe(
        &self,
        position: Vec3,
        seed: u64,
        layers: RenderLayers,
        environment: &Environment,
        stop: &impl Fn() -> bool,
    ) -> Result<IrradianceSh3d, BakeError> {
        let mut bands = [Vec3::ZERO; 9];
        if self.include_direct {
            let [r, g, b] = self.ambient(layers).to_array();
            add_sh(
                &mut bands,
                IrradianceSh3d::from_constant(nara_core::Color::rgb(r, g, b)),
            );
            for light in self
                .lights
                .iter()
                .filter(|light| layers.intersects(light.layers))
            {
                if let Some((direction, distance, rgb)) = light.direction_at(position)
                    && self.visible(position, direction, distance, layers, light.shadows_enabled)
                {
                    project_radiance(&mut bands, direction, rgb);
                }
            }
        }
        for sample in 0..self.samples {
            if sample.is_multiple_of(64) && stop() {
                return Err(BakeError::Interrupted);
            }
            let mut sampler = Sampler::new(seed, sample);
            let uv = sampler.stratified(sample, self.samples);
            let y = 1.0 - 2.0 * uv.x;
            let (sin, cos) = (TAU * uv.y).sin_cos();
            let r = (1.0 - y * y).max(0.0).sqrt();
            let direction = Vec3::new(r * cos, y, r * sin);
            let rgb = self.incoming(position, direction, &mut sampler, layers, environment)
                * (4.0 * PI / self.samples as f32);
            project_radiance(&mut bands, direction, rgb);
        }
        Ok(IrradianceSh3d::from_coefficients(
            bands.map(|band| band.to_array()),
        ))
    }
}

fn project_radiance(sum: &mut [Vec3; 9], direction: Vec3, integrated: Vec3) {
    // The directional constructor applies another 1/PI after the cosine band weights.
    add_sh(
        sum,
        IrradianceSh3d::from_directional(direction, integrated * PI),
    );
}

fn add_sh(sum: &mut [Vec3; 9], sh: IrradianceSh3d) {
    for (band, &rgb) in sum.iter_mut().zip(sh.coefficients()) {
        *band += Vec3::from_array(rgb);
    }
}

fn limit(color: Vec3) -> Vec3 {
    color.clamp(Vec3::ZERO, Vec3::splat(MAX_RADIANCE))
}
fn offset(point: Vec3, normal: Vec3) -> Vec3 {
    Vec3::new(
        bias_coordinate(point.x, normal.x),
        bias_coordinate(point.y, normal.y),
        bias_coordinate(point.z, normal.z),
    )
}

fn bias_coordinate(position: f32, normal: f32) -> f32 {
    if normal == 0.0 {
        return position;
    }
    // Near zero, a few ULPs of the coordinate will not clear intersection roundoff.
    if position.abs() < 1.0 / 32.0 {
        return position + normal * (4.0 * f32::EPSILON);
    }
    let steps = (normal.abs() * 4.0).ceil() as u32;
    let bits = position.to_bits();
    let shifted = if position.is_sign_negative() == normal.is_sign_negative() {
        f32::from_bits(bits + steps)
    } else {
        f32::from_bits(bits - steps)
    };
    if shifted.is_finite() {
        shifted
    } else {
        position
    }
}

fn hemisphere(normal: Vec3, sample: Vec2) -> Vec3 {
    let tangent = normal
        .cross(if normal.z.abs() < 0.9 {
            Vec3::Z
        } else {
            Vec3::Y
        })
        .normalize();
    let (sin, cos) = (TAU * sample.y).sin_cos();
    let r = sample.x.sqrt();
    tangent * (r * cos) + normal.cross(tangent) * (r * sin) + normal * (1.0 - sample.x).sqrt()
}

struct Sampler {
    state: u64,
    scramble: u32,
}

impl Sampler {
    fn new(seed: u64, sample: u32) -> Self {
        let scramble = mix(seed) as u32;
        let state = seed.wrapping_add((u64::from(sample) + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15));
        Self { state, scramble }
    }

    fn stratified(&mut self, sample: u32, count: u32) -> Vec2 {
        Vec2::new(
            (sample as f32 + self.next()) / count as f32,
            unit(sample.reverse_bits() ^ self.scramble),
        )
        .min(Vec2::splat(1.0 - f32::EPSILON))
    }

    fn next(&mut self) -> f32 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        unit(mix(self.state) as u32)
    }

    fn pair(&mut self) -> Vec2 {
        Vec2::new(self.next(), self.next())
    }
}

fn unit(bits: u32) -> f32 {
    (bits >> 8) as f32 * (1.0 / 16_777_216.0)
}

fn mix(mut x: u64) -> u64 {
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

#[cfg(test)]
#[path = "../../../../tests/unit/bake_lighting/trace.rs"]
mod tests;

use std::{
    f32::consts::{PI, TAU},
    sync::Arc,
};

use nara_asset::{
    image::{ImageAsset, SamplerDescriptor},
    model::{AlphaMode, TextureUvSet, UvTransform2d},
};
use nara_core::{Vec2, Vec3, Vec4};
use nara_render_data::RenderLayers;
use nara_render_data_3d::{AmbientCubeGrid3d, IrradianceSh3d, LightmapPageLayout};

use super::{
    BakeError,
    environment::Environment,
    light::{Light, LightSample, limit},
    texture::sample,
};

#[derive(Clone)]
pub(super) struct Triangle {
    pub(super) positions: [Vec3; 3],
    pub(super) normals: [Vec3; 3],
    pub(super) normal: Vec3,
    pub(super) albedo: Vec3,
    pub(super) emissive: Vec3,
    pub(super) alpha_mode: AlphaMode,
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
            AlphaMode::Blend(_) => false,
            AlphaMode::Mask { cutoff } => self.opacity_at(bary) >= cutoff,
            AlphaMode::Opaque => true,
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

pub(super) const BVH_BYTES_PER_FACE: usize = 2 * size_of::<Node>() + size_of::<usize>();
struct Node {
    bounds: Bounds,
    content: NodeContent,
}
enum NodeContent {
    Leaf(std::ops::Range<usize>),
    Branch(Box<[Node; 2]>),
}

impl Node {
    fn build(
        bounds_for: &impl Fn(usize) -> Bounds,
        order: &mut [usize],
        start: usize,
        stop: &dyn Fn() -> bool,
    ) -> Result<Option<Self>, BakeError> {
        if stop() {
            return Err(BakeError::Interrupted);
        }
        let Some(&first) = order.first() else {
            return Ok(None);
        };
        let mut bounds = bounds_for(first);
        for (i, &index) in order.iter().enumerate() {
            if i % 1024 == 0 && stop() {
                return Err(BakeError::Interrupted);
            }
            bounds = bounds.union(bounds_for(index));
        }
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
            let center = |i| {
                let b = bounds_for(i);
                b.min[axis] * 0.5 + b.max[axis] * 0.5
            };
            let median = order.len() / 2;
            order.select_nth_unstable_by(median, |&a, &b| {
                center(a).total_cmp(&center(b)).then(a.cmp(&b))
            });
            let (left, right) = order.split_at_mut(median);
            NodeContent::Branch(Box::new([
                Self::build(bounds_for, left, start, stop)?.unwrap(),
                Self::build(bounds_for, right, start + median, stop)?.unwrap(),
            ]))
        };
        Ok(Some(Self { bounds, content }))
    }
    fn candidates(
        &self,
        point: Vec3,
        order: &[usize],
        out: &mut std::collections::BTreeSet<usize>,
        stop: &dyn Fn() -> bool,
    ) -> Result<(), BakeError> {
        if stop() {
            return Err(BakeError::Interrupted);
        }
        if point.cmplt(self.bounds.min).any() || point.cmpgt(self.bounds.max).any() {
            return Ok(());
        }
        match &self.content {
            NodeContent::Leaf(range) => out.extend(&order[range.clone()]),
            NodeContent::Branch(children) => {
                for child in children.iter() {
                    child.candidates(point, order, out, stop)?;
                }
            }
        }
        Ok(())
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

pub(super) struct PageLighting {
    directional: bool,
    shadowmask: Vec<usize>,
}
pub(super) struct Tracer {
    pub(super) triangles: Vec<Triangle>,
    by_uuid: std::collections::BTreeMap<nara_core::EntityUuid, usize>,
    global: Vec<usize>,
    local: Vec<usize>,
    local_tree: Option<Node>,
    lights: Vec<Light>,
    ambient: Vec<(RenderLayers, Vec3)>,
    samples: u32,
    bounces: u32,
    include_direct: bool,
    order: Vec<usize>,
    bvh: Option<Node>,
    pub(super) threads: usize,
}

impl Tracer {
    pub(super) fn new(
        triangles: Vec<Triangle>,
        lights: Vec<Light>,
        ambient: Vec<(RenderLayers, Vec3)>,
        sampling: (u32, u32, bool),
        threads: usize,
        stop: &dyn Fn() -> bool,
    ) -> Result<Self, BakeError> {
        let (samples, bounces, include_direct) = sampling;
        let mut order: Vec<_> = (0..triangles.len()).collect();
        let bvh = Node::build(&|i| triangles[i].bounds(), &mut order, 0, stop)?;
        let mut by_uuid = std::collections::BTreeMap::new();
        let mut global = Vec::new();
        let mut local = Vec::new();
        for (i, l) in lights.iter().enumerate() {
            if i % 128 == 0 && stop() {
                return Err(BakeError::Interrupted);
            }
            if let Some(id) = l.uuid {
                by_uuid.insert(id, i);
            }
            if l.extent().is_some() {
                local.push(i);
            } else {
                global.push(i);
            }
        }
        let local_tree = Node::build(
            &|i| {
                let (min, max) = lights[i].extent().unwrap();
                Bounds { min, max }
            },
            &mut local,
            0,
            stop,
        )?;
        Ok(Self {
            by_uuid,
            global,
            local,
            local_tree,
            triangles,
            lights,
            ambient,
            samples,
            bounces,
            include_direct,
            order,
            bvh,
            threads,
        })
    }

    pub(super) fn resolve(&self, layout: &LightmapPageLayout) -> PageLighting {
        PageLighting {
            directional: layout.directional,
            shadowmask: layout
                .shadowmask_lights
                .iter()
                .map(|uuid| *self.by_uuid.get(uuid).expect("planned shadowmask light"))
                .collect(),
        }
    }
    fn checked_lights<'a>(
        &'a self,
        point: Vec3,
        stop: &'a dyn Fn() -> bool,
    ) -> Result<impl Iterator<Item = Result<&'a Light, BakeError>>, BakeError> {
        // Incremental ordered insertion keeps deterministic accumulation order without
        // an uninterruptible sort of all overlapping local lights.
        let mut candidates = std::collections::BTreeSet::new();
        for chunk in self.global.chunks(128) {
            if stop() {
                return Err(BakeError::Interrupted);
            }
            candidates.extend(chunk);
        }
        if let Some(tree) = &self.local_tree {
            tree.candidates(point, &self.local, &mut candidates, stop)?;
        }
        Ok(candidates.into_iter().enumerate().map(move |(i, index)| {
            if i.is_multiple_of(32) && stop() {
                Err(BakeError::Interrupted)
            } else {
                Ok(&self.lights[index])
            }
        }))
    }

    fn direct_samples(
        &self,
        origin: Vec3,
        geometric: Vec3,
        layers: RenderLayers,
        receives_shadows: bool,
        stop: &dyn Fn() -> bool,
        mut visit: impl FnMut(LightSample),
    ) -> Result<(), BakeError> {
        let start = offset(origin, geometric);
        for light in self.checked_lights(origin, stop)? {
            let light = light?;
            if !layers.intersects(light.layers) {
                continue;
            }
            for sample in light.samples_at(origin) {
                if geometric.dot(sample.direction) > 0.0
                    && self.visible(
                        start,
                        sample.direction,
                        sample.distance,
                        layers,
                        receives_shadows && light.shadows_enabled,
                    )
                {
                    visit(sample);
                }
            }
        }
        Ok(())
    }

    fn ambient(
        &self,
        include: impl Fn(RenderLayers) -> bool,
        stop: &dyn Fn() -> bool,
    ) -> Result<Vec3, BakeError> {
        let mut sum = Vec3::ZERO;
        for (i, &(mask, rgb)) in self.ambient.iter().enumerate() {
            if i.is_multiple_of(32) && stop() {
                return Err(BakeError::Interrupted);
            }
            if include(mask) {
                sum += rgb;
            }
        }
        Ok(sum)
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
        stop: &dyn Fn() -> bool,
    ) -> Result<Vec3, BakeError> {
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
            let mut direct = Vec3::ZERO;
            self.direct_samples(
                point,
                geometric,
                layers,
                triangle.receives_shadows,
                stop,
                |sample| {
                    direct += sample.radiance * (normal.dot(sample.direction).max(0.0) / PI);
                },
            )?;
            result += weight * direct;
            if weight.max_element() == 0.0 {
                break;
            }
            rng.bounce(depth + 1);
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
        Ok(limit(result))
    }

    pub(super) fn irradiance(
        &self,
        index: usize,
        bary: Vec2,
        seed: u64,
        environment: &Environment,
        layout: &PageLighting,
        stop: &dyn Fn() -> bool,
    ) -> Result<TexelLighting, BakeError> {
        let triangle = &self.triangles[index];
        let [a, b, c] = triangle.positions.map(Vec3::as_dvec3);
        let point = (a + (b - a) * f64::from(bary.x) + (c - a) * f64::from(bary.y)).as_vec3();
        let normal = triangle.normal_at(bary);
        let start = offset(point, triangle.normal);
        let mut coefficients = [Vec3::ZERO; 4];
        for sample in 0..self.samples {
            if sample.is_multiple_of(64) && stop() {
                return Err(BakeError::Interrupted);
            }
            let mut sampler = Sampler::new(seed, sample);
            let uv = sampler.stratified(sample, self.samples);
            let direction = if layout.directional {
                // Uniform solid-angle sampling of the geometric hemisphere bounds SH variance.
                hemisphere(triangle.normal, Vec2::new(1.0 - (1.0 - uv.x).powi(2), uv.y))
            } else {
                hemisphere(normal, uv)
            };
            if direction.dot(triangle.normal) > 0.0 {
                let radiance = self.incoming(
                    start,
                    direction,
                    &mut sampler,
                    triangle.layers,
                    environment,
                    stop,
                )?;
                if layout.directional {
                    add_l1(
                        &mut coefficients,
                        direction,
                        radiance * (2.0 / self.samples as f32),
                    );
                } else {
                    coefficients[0] += radiance;
                }
            }
        }
        if !layout.directional {
            coefficients[0] /= self.samples as f32;
        }
        if self.include_direct {
            coefficients[0] += self.ambient(|mask| triangle.layers.intersects(mask), stop)?;
            self.direct_samples(
                point,
                triangle.normal,
                triangle.layers,
                triangle.receives_shadows,
                stop,
                |sample| {
                    let irradiance = sample.radiance / PI;
                    if layout.directional {
                        add_l1(&mut coefficients, sample.direction, irradiance);
                    } else {
                        coefficients[0] += irradiance * normal.dot(sample.direction).max(0.0);
                    }
                },
            )?;
        }
        let mut shadowmask = [1.0; 4];
        if triangle.receives_shadows {
            for (value, &index) in shadowmask.iter_mut().zip(&layout.shadowmask) {
                let light = &self.lights[index];
                if !light.layers.intersects(triangle.layers) {
                    continue;
                }
                *value = u8::from(light.samples_at(point).all(|sample| {
                    self.visible(
                        start,
                        sample.direction,
                        sample.distance,
                        triangle.layers,
                        true,
                    )
                })) as f32;
            }
        }
        coefficients[0] = limit(coefficients[0]);
        for coefficient in &mut coefficients[1..] {
            *coefficient = coefficient.clamp(
                Vec3::splat(-nara_core::MAX_HALF_FLOAT),
                Vec3::splat(nara_core::MAX_HALF_FLOAT),
            );
        }
        Ok(TexelLighting {
            coefficients,
            shadowmask,
        })
    }

    pub(super) fn bake_ambient_grid(
        &self,
        grid: &mut AmbientCubeGrid3d,
        seed: u64,
        layers: RenderLayers,
        stripped_layers: RenderLayers,
        environment: &Environment,
        stop: &dyn Fn() -> bool,
    ) -> Result<(), BakeError> {
        const CELLS: usize = 8;
        let span = grid.max - grid.min;
        let res = grid.resolution;
        let width = (res - nara_core::UVec3::ONE).as_vec3();
        super::tiles::run(
            grid.irradiance.0.as_chunks_mut::<6>().0.chunks_mut(CELLS),
            self.threads,
            stop,
            |tile, cells, cancelled| {
                for (offset, cell) in cells.iter_mut().enumerate() {
                    let index = tile * CELLS + offset;
                    let x = index as u32 % res.x;
                    let yz = index as u32 / res.x;
                    let fraction = Vec3::from_array([x, yz % res.y, yz / res.y].map(|n| n as f32));
                    let fraction = Vec3::select(
                        width.cmpgt(Vec3::ZERO),
                        fraction / width.max(Vec3::ONE),
                        Vec3::splat(0.5),
                    );
                    let cube = self.ambient_cube(
                        grid.min + span * fraction,
                        seed.wrapping_mul(65_537).wrapping_add(index as u64),
                        layers,
                        stripped_layers,
                        environment,
                        cancelled,
                    )?;
                    *cell = cube.map(AmbientCubeGrid3d::pack_irradiance);
                }
                Ok(())
            },
        )
    }

    fn ambient_cube(
        &self,
        point: Vec3,
        seed: u64,
        layers: RenderLayers,
        stripped_layers: RenderLayers,
        environment: &Environment,
        stop: &dyn Fn() -> bool,
    ) -> Result<[Vec3; 6], BakeError> {
        let mut cube = [Vec3::ZERO; 6];
        for sample in 0..self.samples {
            if sample.is_multiple_of(64) && stop() {
                return Err(BakeError::Interrupted);
            }
            let mut sampler = Sampler::new(seed, sample);
            let direction = sphere(sampler.stratified(sample, self.samples));
            let irradiance =
                self.incoming(point, direction, &mut sampler, layers, environment, stop)?
                    * (4.0 / self.samples as f32);
            add_cube(&mut cube, direction, irradiance);
        }
        let ambient = self.ambient(
            |mask| layers.intersects(mask) && mask.bits() & !stripped_layers.bits() == 0,
            stop,
        )?;
        for face in &mut cube {
            *face += ambient;
        }
        self.probe_direct(point, layers, stripped_layers, stop, |sample| {
            add_cube(&mut cube, sample.direction, sample.radiance / PI);
        })?;
        Ok(cube)
    }

    fn probe_direct(
        &self,
        point: Vec3,
        layers: RenderLayers,
        stripped_layers: RenderLayers,
        stop: &dyn Fn() -> bool,
        mut visit: impl FnMut(LightSample),
    ) -> Result<(), BakeError> {
        for light in self.checked_lights(point, stop)? {
            let light = light?;
            if !layers.intersects(light.layers)
                || light.layers.bits() & !stripped_layers.bits() != 0
            {
                continue;
            }
            for sample in light.samples_at(point) {
                if self.visible(
                    point,
                    sample.direction,
                    sample.distance,
                    layers,
                    light.shadows_enabled,
                ) {
                    visit(sample);
                }
            }
        }
        Ok(())
    }

    pub(super) fn probe(
        &self,
        position: Vec3,
        seed: u64,
        layers: RenderLayers,
        stripped_layers: RenderLayers,
        environment: &Environment,
        stop: &dyn Fn() -> bool,
    ) -> Result<IrradianceSh3d, BakeError> {
        if stop() {
            return Err(BakeError::Interrupted);
        }
        let mut bands = [Vec3::ZERO; 9];
        let ambient = self.ambient(
            |mask| layers.intersects(mask) && mask.bits() & !stripped_layers.bits() == 0,
            stop,
        )?;
        let [r, g, b] = ambient.to_array();
        add_sh(
            &mut bands,
            IrradianceSh3d::from_constant(nara_core::Color::rgb(r, g, b)),
        );
        self.probe_direct(position, layers, stripped_layers, stop, |sample| {
            project_radiance(&mut bands, sample.direction, sample.radiance);
        })?;
        for sample in 0..self.samples {
            if sample.is_multiple_of(64) && stop() {
                return Err(BakeError::Interrupted);
            }
            let mut sampler = Sampler::new(seed, sample);
            let direction = sphere(sampler.stratified(sample, self.samples));
            let rgb =
                self.incoming(position, direction, &mut sampler, layers, environment, stop)?
                    * (4.0 * PI / self.samples as f32);
            project_radiance(&mut bands, direction, rgb);
        }
        Ok(IrradianceSh3d::from_coefficients(
            bands.map(|band| band.to_array()),
        ))
    }
}

pub(super) struct TexelLighting {
    pub(super) coefficients: [Vec3; 4],
    pub(super) shadowmask: [f32; 4],
}

fn add_l1(coefficients: &mut [Vec3; 4], direction: Vec3, irradiance: Vec3) {
    // Real SH through L1, pre-multiplied by basis normalization at evaluation and
    // the Lambertian cosine kernel. The result evaluates as L0 + L1 · normal.
    coefficients[0] += irradiance * 0.25;
    for (band, axis) in coefficients[1..].iter_mut().zip(direction.to_array()) {
        *band += irradiance * (0.5 * axis);
    }
}

fn add_cube(cube: &mut [Vec3; 6], direction: Vec3, irradiance: Vec3) {
    for (axis, cosine) in direction.to_array().into_iter().enumerate() {
        let face = axis * 2 + usize::from(cosine < 0.0);
        cube[face] += irradiance * cosine.abs();
    }
}

fn sphere(uv: Vec2) -> Vec3 {
    let y = 1.0 - 2.0 * uv.x;
    let (sin, cos) = (TAU * uv.y).sin_cos();
    let r = (1.0 - y * y).max(0.0).sqrt();
    Vec3::new(r * cos, y, r * sin)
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
    key: u64,
    bounce: u32,
    dimension: u32,
    scramble: u32,
}
impl Sampler {
    fn new(texel: u64, sample: u32) -> Self {
        const SEED: u64 = 0x243f_6a88_85a3_08d3;
        let stream = mix(SEED ^ texel);
        let key = mix(stream ^ u64::from(sample));
        Self {
            key,
            bounce: 0,
            dimension: 0,
            scramble: stream as u32,
        }
    }
    fn bounce(&mut self, bounce: u32) {
        self.bounce = bounce;
        self.dimension = 0;
    }
    fn stratified(&mut self, sample: u32, count: u32) -> Vec2 {
        Vec2::new(
            (sample as f32 + self.next()) / count as f32,
            unit(sample.reverse_bits() ^ self.scramble),
        )
        .min(Vec2::splat(1.0 - f32::EPSILON))
    }

    fn next(&mut self) -> f32 {
        let counter = (u64::from(self.bounce) << 32) | u64::from(self.dimension);
        self.dimension += 1;
        unit(mix(self.key ^ counter) as u32)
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
#[path = "../tests/unit/bake_lighting/trace.rs"]
mod tests;

#[test]
fn adjacent_samples_do_not_shift_dimensions() {
    let mut values = std::collections::HashSet::new();
    for sample in 0..8 {
        let mut sampler = Sampler::new(41, sample);
        for bounce in 0..4 {
            sampler.bounce(bounce);
            for _ in 0..4 {
                assert!(values.insert(sampler.next().to_bits()));
            }
        }
    }
}

#[test]
fn area_node_at_cancellation_boundary_matches_exhaustive_scan() {
    let d = 2. * 0.577_350_26;
    let tiny = 2f32.powi(-27);
    let make = || {
        Light::area(
            nara_render_data_3d::AreaLight3d {
                width: 4.,
                height: 4.,
                range: 2f32.powi(-25),
                ..Default::default()
            },
            nara_core::Affine3A::from_translation(Vec3::new(-d, -d, 0.)),
            RenderLayers::DEFAULT,
        )
        .unwrap()
    };
    let point = Vec3::new(tiny, 0., -tiny);
    let tracer = Tracer::new(vec![], vec![make()], vec![], (1, 1, true), 1, &|| false).unwrap();
    let expected: Vec<_> = tracer
        .lights
        .iter()
        .flat_map(|l| l.samples_at(point))
        .map(|s| s.radiance)
        .collect();
    assert!(!expected.is_empty());
    let actual: Vec<_> = tracer
        .checked_lights(point, &|| false)
        .unwrap()
        .flat_map(|l| l.unwrap().samples_at(point))
        .map(|s| s.radiance)
        .collect();
    assert_eq!(actual, expected);
    let many = Tracer::new(
        vec![],
        (0..1024).map(|_| make()).collect(),
        vec![],
        (1, 1, true),
        1,
        &|| false,
    )
    .unwrap();
    let checks = std::cell::Cell::new(0);
    let stop = || {
        checks.set(checks.get() + 1);
        checks.get() == 5
    };
    assert!(matches!(
        many.checked_lights(point, &stop),
        Err(BakeError::Interrupted)
    ));
}

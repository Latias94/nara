use crate::{
    BakeError,
    environment::Environment,
    light::{Light, LightSample, finite_non_neg_clamped, finite_signed_clamped},
};
use nara_core::{Vec2, Vec3};
use nara_render_data::RenderLayers;
use nara_render_data_3d::{AmbientCubeGrid3d, IrradianceSh3d, LightmapPageLayout};
use std::f32::consts::PI;

mod bvh;
mod sampling;
mod triangle;
pub(super) use bvh::BVH_BYTES_PER_FACE;
use bvh::{Bounds, Node, Ray};
use sampling::{Sampler, add_cube, add_l1, add_sh, hemisphere, offset, project_radiance, sphere};
pub(super) use triangle::{TextureSample, Triangle};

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
                sum += crate::light::finite_non_neg_clamped(rgb);
            }
        }
        Ok(crate::light::finite_non_neg_clamped(sum))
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
                result += weight * finite_non_neg_clamped(environment.sample(ray.direction));
                break;
            };
            let triangle = &self.triangles[index];
            if front_face || triangle.double_sided {
                result += weight * finite_non_neg_clamped(triangle.emission_at(bary));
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
        Ok(finite_non_neg_clamped(result))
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
        sanitize_bands(&mut coefficients);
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
        Ok(cube.map(finite_non_neg_clamped))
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
        sanitize_bands(&mut bands);
        Ok(IrradianceSh3d::from_coefficients(
            bands.map(|band| band.to_array()),
        ))
    }
}

fn sanitize_bands(bands: &mut [Vec3]) {
    if let Some((l0, signed)) = bands.split_first_mut() {
        *l0 = finite_non_neg_clamped(*l0);
        for band in signed {
            *band = finite_signed_clamped(*band);
        }
    }
}

pub(super) struct TexelLighting {
    pub(super) coefficients: [Vec3; 4],
    pub(super) shadowmask: [f32; 4],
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

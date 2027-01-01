use std::cmp::Ordering;

use bytemuck::{Pod, Zeroable};
use nara_core::{Mat3, Vec3};
use nara_ecs::{Entity, World};
use nara_render_3d::prelude::{GlobalTransform, InheritedVisibility};
use nara_render_data::RenderLayers;

use crate::{
    DdgiVolume3d, GiDirtyRegion3d, GiDirtyRegionShape3d, GiEmissiveProxy3d, GiEmissiveProxyShape3d,
};

const DIRTY_CAPACITY: usize = 16;
const PROXY_CAPACITY: usize = 32;

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Volume {
    center_box: [f32; 4],
    inverse_axes: [[f32; 4]; 3],
    parameters: [f32; 4],
}

/// One storage binding shared by both cascades of a view.
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct Influences {
    counts: [u32; 4],
    dirty: [Volume; DIRTY_CAPACITY],
    proxies: [Volume; PROXY_CAPACITY],
}

struct Candidate {
    entity: Entity,
    layers: RenderLayers,
    center: Vec3,
    half_bounds: Vec3,
    radius: f64,
    flux: f64,
    volume: Volume,
}

impl Candidate {
    fn new(
        entity: Entity,
        transform: &GlobalTransform,
        layers: RenderLayers,
        extents: Vec3,
        is_box: bool,
        parameters: [f32; 4],
    ) -> Option<Self> {
        let center = transform.translation();
        let matrix = transform.matrix();
        let axes = Mat3::from_cols(
            matrix.x_axis.truncate() * extents.x,
            matrix.y_axis.truncate() * extents.y,
            matrix.z_axis.truncate() * extents.z,
        );
        let inverse = nara_render_3d::ObbInverseAxes::new(axes)?.0.transpose();
        let [x, y, z] = [axes.x_axis, axes.y_axis, axes.z_axis].map(|v| v.as_dvec3());
        let faces = x.cross(y).length() + y.cross(z).length() + z.cross(x).length();
        // Exact parallelepiped area and a three-plane estimate for transformed spheres.
        let area = faces
            * if is_box {
                8.
            } else {
                4. * std::f64::consts::PI / 3.
            };
        let luminance = f64::from(parameters[0]) * 0.2126
            + f64::from(parameters[1]) * 0.7152
            + f64::from(parameters[2]) * 0.0722;
        let radius = if is_box {
            [x + y + z, x + y - z, x - y + z, x - y - z]
                .map(|v| v.length())
                .into_iter()
                .fold(0., f64::max)
        } else {
            // Bound the largest singular value by the maximum row sum of the Gram matrix.
            [x, y, z]
                .map(|v| v.dot(x).abs() + v.dot(y).abs() + v.dot(z).abs())
                .into_iter()
                .fold(0., f64::max)
                .sqrt()
        };
        let half_bounds = axes.x_axis.abs() + axes.y_axis.abs() + axes.z_axis.abs();
        if !center.is_finite() || !half_bounds.is_finite() {
            return None;
        }
        Some(Self {
            entity,
            layers,
            center,
            half_bounds,
            radius,
            flux: luminance * area,
            volume: Volume {
                center_box: [0.0, 0.0, 0.0, if is_box { 1.0 } else { 0.0 }],
                inverse_axes: inverse
                    .to_cols_array_2d()
                    .map(|axis| Vec3::from_array(axis).extend(0.0).to_array()),
                parameters,
            },
        })
    }
}

#[derive(Default)]
pub(super) struct ExtractedInfluences {
    dirty: Vec<Candidate>,
    proxies: Vec<Candidate>,
    selection: Vec<(usize, f64)>,
}

impl ExtractedInfluences {
    pub(super) fn capture(&mut self, world: &World, active: bool) {
        self.dirty.clear();
        self.proxies.clear();
        if !active {
            return;
        }
        if let Some(mut query) = world.try_query::<(
            Entity,
            &GlobalTransform,
            Option<&InheritedVisibility>,
            &GiDirtyRegion3d,
        )>() {
            self.dirty.extend(query.iter(world).filter_map(
                |(entity, transform, visibility, dirty)| {
                    if !dirty.enabled
                        || visibility.is_some_and(|v| !v.get())
                        || dirty.validate().is_err()
                    {
                        return None;
                    }
                    let (extents, is_box) = match dirty.shape {
                        GiDirtyRegionShape3d::Sphere { radius } => (Vec3::splat(radius), false),
                        GiDirtyRegionShape3d::Box { half_extents } => (half_extents, true),
                    };
                    Candidate::new(
                        entity,
                        transform,
                        dirty.render_layers,
                        extents,
                        is_box,
                        [dirty.urgency, dirty.min_hysteresis, 0.0, 0.0],
                    )
                },
            ));
        }
        if let Some(mut query) = world.try_query::<(
            Entity,
            &GlobalTransform,
            Option<&InheritedVisibility>,
            &GiEmissiveProxy3d,
        )>() {
            self.proxies.extend(query.iter(world).filter_map(
                |(entity, transform, visibility, proxy)| {
                    if !proxy.enabled
                        || visibility.is_some_and(|v| !v.get())
                        || proxy.intensity == 0.0
                        || proxy.validate().is_err()
                    {
                        return None;
                    }
                    let [red, green, blue, _] = proxy.color.to_array();
                    let rgb = (Vec3::new(red, green, blue) * proxy.intensity)
                        .min(Vec3::splat(nara_core::MAX_HALF_FLOAT));
                    if rgb == Vec3::ZERO {
                        return None;
                    }
                    let (extents, is_box) = match proxy.shape {
                        GiEmissiveProxyShape3d::Sphere { radius } => (Vec3::splat(radius), false),
                        GiEmissiveProxyShape3d::Box { half_extents } => (half_extents, true),
                    };
                    Candidate::new(
                        entity,
                        transform,
                        proxy.render_layers,
                        extents,
                        is_box,
                        rgb.extend(proxy.range).to_array(),
                    )
                },
            ));
        }
    }

    pub(super) fn pack(
        &mut self,
        settings: DdgiVolume3d,
        visibility: &nara_render_data_3d::ViewVisibility,
        origin: Vec3,
        eye: Vec3,
    ) -> Influences {
        let mut packed = Influences::zeroed();
        let cascades = [settings.near, settings.far];
        // Covers the nearest-cell snap on either side of each lattice axis.
        let bounds = cascades
            .map(|cascade| ((cascade.counts / 2).as_vec3() + Vec3::splat(0.5)) * cascade.spacing);
        for (kind, (candidates, output)) in [
            (self.dirty.as_slice(), packed.dirty.as_mut_slice()),
            (self.proxies.as_slice(), packed.proxies.as_mut_slice()),
        ]
        .into_iter()
        .enumerate()
        {
            self.selection.clear();
            for (index, candidate) in candidates.iter().enumerate() {
                if !visibility.sees(candidate.entity, candidate.layers) {
                    continue;
                }
                let offset = candidate.center.as_dvec3() - eye.as_dvec3();
                let from_bounds = offset.abs() - candidate.half_bounds.as_dvec3();
                if !bounds.iter().zip(cascades).any(|(bounds, cascade)| {
                    let reach = if kind == 0 {
                        0.0
                    } else {
                        candidate.volume.parameters[3].min(cascade.spacing * 3.0)
                    };
                    (from_bounds - bounds.as_dvec3())
                        .max(Vec3::ZERO.as_dvec3())
                        .length_squared()
                        <= f64::from(reach).powi(2)
                }) {
                    continue;
                }
                let score = if kind == 0 {
                    offset.length_squared()
                } else {
                    let distance = (offset.length() - candidate.radius).max(0.);
                    (1. + distance * distance) / candidate.flux
                };
                self.selection.push((index, score));
            }
            let compare = |&(left, distance): &(usize, f64),
                           &(right, other_distance): &(usize, f64)| {
                let a = &candidates[left];
                let b = &candidates[right];
                distance
                    .total_cmp(&other_distance)
                    .then_with(|| {
                        if kind == 0 {
                            b.volume.parameters[0].total_cmp(&a.volume.parameters[0])
                        } else {
                            Ordering::Equal
                        }
                    })
                    .then(a.entity.cmp(&b.entity))
            };
            if self.selection.len() > output.len() {
                self.selection.select_nth_unstable_by(output.len(), compare);
                self.selection.truncate(output.len());
            }
            self.selection.sort_unstable_by(compare);
            for (&(index, _), slot) in self.selection.iter().zip(output) {
                let candidate = &candidates[index];
                // Both positions are in the same rebased world coordinates. Subtract in f64
                // before narrowing to the raster-relative f32 used by the probe lattice.
                let relative = (candidate.center.as_dvec3() - origin.as_dvec3()).as_vec3();
                *slot = candidate.volume;
                slot.center_box[..3].copy_from_slice(&relative.to_array());
                packed.counts[kind] += 1;
            }
        }
        packed
    }
}

#[cfg(test)]
mod tests {
    use nara_scene::spatial::Transform;

    use super::*;

    #[test]
    fn camera_exclusions_filter_both_kinds_of_influence_without_visibility_components() {
        use nara_render_data_3d::{CameraEntityExclusions3d, ViewVisibility};
        let mut world = World::new();
        let id = world
            .spawn((
                GlobalTransform::default(),
                GiDirtyRegion3d::default(),
                GiEmissiveProxy3d::default(),
            ))
            .id();
        world.entity_mut(id).remove::<InheritedVisibility>();
        let camera = world.spawn(CameraEntityExclusions3d([id].into())).id();
        let mut extracted = ExtractedInfluences::default();
        extracted.capture(&world, true);
        let mut counts = |visibility| {
            extracted
                .pack(DdgiVolume3d::default(), &visibility, Vec3::ZERO, Vec3::ZERO)
                .counts
        };
        assert_eq!(counts(ViewVisibility::default()), [1, 1, 0, 0]);
        assert_eq!(
            counts(ViewVisibility::with_layers(
                &world,
                camera,
                RenderLayers::DEFAULT
            )),
            [0; 4]
        );
    }

    #[test]
    fn influence_selection_is_bounded_and_stable_in_rebased_space() {
        let mut world = World::new();
        let origin = Vec3::new(-1024.0, 0.0, 0.0);
        for (index, &position) in [Vec3::ZERO, Vec3::X * 0.5, Vec3::X * 512.0]
            .iter()
            .enumerate()
        {
            let transform = Transform::from_translation(origin + position);
            for source in 0..40 {
                let layers = if index == 0 && source % 2 == 0 {
                    RenderLayers::layer(3)
                } else {
                    RenderLayers::ALL
                };
                world.spawn((
                    GlobalTransform::from_transform(transform),
                    GiDirtyRegion3d {
                        render_layers: layers,
                        urgency: source as f32 / 40.0,
                        ..Default::default()
                    },
                    GiEmissiveProxy3d {
                        render_layers: layers,
                        intensity: source as f32 + 1.0,
                        ..Default::default()
                    },
                ));
            }
        }
        let mut extracted = ExtractedInfluences::default();
        extracted.capture(&world, true);
        let pack = |storage: &mut ExtractedInfluences| {
            storage.pack(
                DdgiVolume3d::default(),
                &RenderLayers::DEFAULT.into(),
                origin,
                origin,
            )
        };
        let first = pack(&mut extracted);
        assert_eq!(first.counts, [16, 32, 0, 0]);
        assert!(first.dirty.iter().all(|region| region.center_box[0] == 0.0));
        assert_eq!(first.dirty[0].parameters[0], 39.0 / 40.0);
        assert_eq!(first.dirty[15].parameters[0], 9.0 / 40.0);
        // Both nearby spheres touch the eye. The brighter proxies win regardless of center.
        let ranked = (1..=40).rev().flat_map(|intensity| {
            std::iter::repeat_n(intensity as f32, 1 + usize::from(intensity % 2 == 0))
        });
        for (proxy, expected) in first.proxies.iter().zip(ranked) {
            assert_eq!(proxy.parameters[0], expected);
            assert!(matches!(proxy.center_box[0], 0.0 | 0.5));
            if expected % 2.0 != 0.0 {
                assert_eq!(proxy.center_box[0], 0.5);
            }
        }
        for mut transform in world.query::<&mut GlobalTransform>().iter_mut(&mut world) {
            *transform = GlobalTransform::from_transform(Transform::from_translation(
                transform.translation() - origin,
            ));
        }
        extracted.capture(&world, true);
        let rebased = extracted.pack(
            DdgiVolume3d::default(),
            &RenderLayers::DEFAULT.into(),
            Vec3::ZERO,
            Vec3::ZERO,
        );
        assert_eq!(bytemuck::bytes_of(&first), bytemuck::bytes_of(&rebased));
    }
}

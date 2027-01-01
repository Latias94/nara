use std::{collections::BTreeMap, sync::Arc};

use nara_core::{Affine3A, spline::Spline3d};
use nara_scene::spatial::DAffine3;

use super::*;
use crate::Heightfield3dAsset;

/// Widths, sample spacing and elevation offset are in world units. Distances are
/// measured in XZ. The shoulder falls smoothly from full strength to zero.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TerrainSplineCorridor {
    pub half_width: f32,
    pub shoulder_width: f32,
    pub elevation_offset: f32,
    /// Fraction of the height difference applied in the road interior, in 0..=1.
    pub flatten_strength: f32,
    /// Optional RGBA splat channel, in 0..4.
    pub road_layer: Option<usize>,
    /// Fraction of non-road weights transferred to the road, in 0..=1.
    pub road_weight: f32,
    /// Remove seeded grid foliage throughout the corridor, including its shoulders.
    pub clear_foliage: bool,
    pub sample_spacing: f32,
}

impl Default for TerrainSplineCorridor {
    fn default() -> Self {
        Self {
            half_width: 2.,
            shoulder_width: 1.,
            elevation_offset: 0.,
            flatten_strength: 1.,
            road_layer: None,
            road_weight: 1.,
            clear_foliage: false,
            sample_spacing: 0.5,
        }
    }
}

struct Projection {
    distance: f64,
    height: f64,
}

#[derive(Default)]
struct Footprint {
    samples: BTreeMap<u32, Projection>,
    trees: BTreeSet<u32>,
}

// Clip in floating point so an entirely negative interval cannot saturate to a
// nonempty strip at zero. Round outward to include partially covered tree cells.
fn clipped_axis(
    start: f64,
    end: f64,
    pad: f64,
    last: u32,
) -> Result<Option<[u32; 2]>, TerrainBrushError> {
    let lo = start.min(end) - pad;
    let hi = start.max(end) + pad;
    if !start.is_finite() || !end.is_finite() || !lo.is_finite() || !hi.is_finite() {
        return Err(TerrainBrushError::InvalidStroke);
    }
    if hi < 0.0 || lo > f64::from(last) {
        return Ok(None);
    }
    Ok(Some([lo.floor() as u32, last.min(hi.ceil() as u32)]))
}

#[test]
fn clipping_rejects_disjoint_strips_before_rounding_or_saturation() {
    assert_eq!(clipped_axis(-5., -3.01, 3., 8), Ok(None));
    assert_eq!(clipped_axis(12., 11.01, 3., 8), Ok(None));
    assert_eq!(clipped_axis(-5., -3., 3., 8), Ok(Some([0, 0])));
    assert_eq!(clipped_axis(12., 11., 3., 8), Ok(Some([8, 8])));
    assert_eq!(
        clipped_axis(0., f64::MAX, f64::MAX, 8),
        Err(TerrainBrushError::InvalidStroke)
    );
}

impl TerrainSplineCorridor {
    fn project(
        self,
        spline: &Spline3d,
        last: [u32; 2],
        world: DAffine3,
        inverse: DAffine3,
        grid: Option<&EditableTerrainGrid>,
    ) -> Result<Footprint, TerrainBrushError> {
        let length = spline.total_length();
        let steps = (f64::from(length) / f64::from(self.sample_spacing)).ceil();
        // Bound arc-length subdivision before converting to an integer. Smaller
        // intervals cannot be addressed reliably by the spline's f32 distance API.
        let dimensions = [
            self.half_width,
            self.shoulder_width,
            self.sample_spacing,
            length,
        ];
        if !dimensions.into_iter().all(|v| v.is_finite() && v > 0.)
            || !(self.half_width + self.shoulder_width).is_finite()
            || !self.elevation_offset.is_finite()
            || !(0.0..=1.).contains(&self.flatten_strength)
            || !(0.0..=1.).contains(&self.road_weight)
            || self.road_layer.is_some_and(|i| i >= 4)
            || steps > f64::from(1 << 24)
        {
            return Err(TerrainBrushError::InvalidStroke);
        }
        let steps = (steps as u32).max(spline.segment_count() as u32);
        let radius = f64::from(self.half_width) + f64::from(self.shoulder_width);
        let padding =
            [0, 2].map(|k| radius * inverse.matrix3.x_axis[k].hypot(inverse.matrix3.z_axis[k]));
        let mut footprint = Footprint::default();
        let mut previous = spline.sample_position(0.).as_dvec3();
        'segment: for i in 1..=steps {
            let b = if i == steps {
                spline.sample_position(1.)
            } else {
                spline.sample_at_distance(
                    (f64::from(length) * f64::from(i) / f64::from(steps)) as f32,
                )
            }
            .as_dvec3();
            let a = std::mem::replace(&mut previous, b);
            if !a.is_finite() || !b.is_finite() {
                return Err(TerrainBrushError::InvalidStroke);
            }
            let start = inverse.transform_point3(a);
            let end = inverse.transform_point3(b);
            let mut bounds = TerrainDirtyRect {
                min: [0; 2],
                max: last,
            };
            for (axis, k) in [0, 2].into_iter().enumerate() {
                let Some([min, max]) = clipped_axis(start[k], end[k], padding[axis], last[axis])?
                else {
                    continue 'segment;
                };
                bounds.min[axis] = min;
                bounds.max[axis] = max;
            }
            let d = b - a;
            let len2 = d.x * d.x + d.z * d.z;
            let closest = |x: f64, z: f64| {
                let base = world.translation + world.matrix3.x_axis * x + world.matrix3.z_axis * z;
                let q = base - a;
                let t = if len2 == 0. {
                    0.
                } else {
                    ((q.x * d.x + q.z * d.z) / len2).clamp(0., 1.)
                };
                Projection {
                    distance: (q.x - t * d.x).hypot(q.z - t * d.z),
                    height: (a.y + d.y * t + f64::from(self.elevation_offset) - base.y)
                        / world.matrix3.y_axis.y,
                }
            };
            for [x, z] in bounds.points() {
                let hit = closest(f64::from(x), f64::from(z));
                if hit.distance < radius {
                    let index = z * (last[0] + 1) + x;
                    // Resolve self-intersections once, with the first segment winning ties.
                    if footprint
                        .samples
                        .get(&index)
                        .is_none_or(|old| hit.distance < old.distance)
                    {
                        footprint.samples.insert(index, hit);
                    }
                }
                if let Some(grid) = grid
                    && self.clear_foliage
                    && x < last[0]
                    && z < last[1]
                {
                    let tree = grid.tree([x, z]);
                    let [u, v] = tree.position.map(f64::from);
                    if closest(u, v).distance < radius
                        && !grid.deleted_foliage_ids.contains(&tree.id)
                    {
                        footprint.trees.insert(tree.id);
                    }
                }
            }
        }
        Ok(footprint)
    }

    fn blend(
        self,
        mut sample: TerrainSample,
        hit: Projection,
    ) -> Result<TerrainSample, TerrainBrushError> {
        let t = ((hit.distance - f64::from(self.half_width)) / f64::from(self.shoulder_width))
            .clamp(0., 1.);
        let falloff = 1. - t * t * (3. - 2. * t);
        let strength = f64::from(self.flatten_strength) * falloff;
        sample.height = (f64::from(sample.height) * (1. - strength) + hit.height * strength) as f32;
        if !sample.height.is_finite() {
            return Err(TerrainBrushError::InvalidStroke);
        }
        if let Some(layer) = self.road_layer
            && self.road_weight > 0.
        {
            // Asset splats can contain arbitrary totals. Normalize cumulative
            // channel boundaries before applying the same brush as the editor.
            let sum = sample.weights.map(u32::from).into_iter().sum::<u32>();
            if sum == 0 {
                sample.weights = [255, 0, 0, 0];
            } else if sum != 255 {
                let mut cumulative = 0;
                let mut previous = 0;
                for weight in &mut sample.weights {
                    cumulative += u32::from(*weight);
                    let next = ((cumulative * 255 + sum / 2) / sum) as u8;
                    *weight = next - previous;
                    previous = next;
                }
            }
            sample.paint(layer, self.road_weight * falloff as f32);
        }
        Ok(sample)
    }
}

impl EditableTerrainGrid {
    /// Project in grid coordinates. All samples and tree IDs are committed together.
    pub fn apply_spline_corridor(
        &mut self,
        spline: &Spline3d,
        corridor: TerrainSplineCorridor,
    ) -> Result<TerrainStrokePatch, TerrainBrushError> {
        let last = self.spec.last();
        let footprint = corridor.project(
            spline,
            last,
            DAffine3::IDENTITY,
            DAffine3::IDENTITY,
            Some(self),
        )?;
        let mut patch = TerrainStrokePatch {
            spec: self.spec,
            samples: Vec::new(),
            deletes: Vec::new(),
            dirty: Default::default(),
        };
        for (index, hit) in footprint.samples {
            let before = self.samples[index as usize];
            let after = corridor.blend(before, hit)?;
            if before != after {
                patch.samples.push(TerrainDelta {
                    index,
                    before,
                    after,
                });
                let stride = last[0] + 1;
                patch
                    .dirty
                    .include(self.spec, [index % stride, index / stride], false);
            }
        }
        for index in footprint.trees {
            patch.deletes.push(TerrainDelta {
                index,
                before: false,
                after: true,
            });
            patch
                .dirty
                .include(self.spec, [index % last[0], index / last[0]], true);
        }
        self.redo_patch(&patch)?;
        Ok(patch)
    }
}

/// Bake a world-space road into a centered heightfield with an invertible transform
/// whose local Y is vertical. The asset is one tile with no navigation halo. It has
/// no seeded tree slots, so only height and splat changes are baked. A road layer
/// can exclude procedural grass via the field's existing splat filter.
pub fn bake_spline_corridor_into_heightfield(
    field: &mut Heightfield3dAsset,
    transform: Affine3A,
    spline: &Spline3d,
    corridor: TerrainSplineCorridor,
) -> Result<TerrainDirtyPropagation, TerrainBrushError> {
    let last = [(field.columns() - 1) as u32, (field.rows() - 1) as u32];
    let size = field.size().as_dvec2();
    let mut world = transform.as_daffine3();
    world.translation = world.transform_point3([-0.5 * size.x, 0., -0.5 * size.y].into());
    world.matrix3.x_axis *= size.x / f64::from(last[0]);
    world.matrix3.z_axis *= size.y / f64::from(last[1]);
    world.matrix3.y_axis *= f64::from(field.height_scale());
    let up = world.matrix3.y_axis;
    if !world.is_finite() || up.x != 0. || up.z != 0. || world.matrix3.determinant() == 0. {
        return Err(TerrainBrushError::InvalidGrid);
    }
    let inverse = world.inverse();
    if !inverse.is_finite() {
        return Err(TerrainBrushError::InvalidGrid);
    }
    let footprint = corridor.project(spline, last, world, inverse, None)?;
    let mut dirty = TerrainDirtyPropagation::default();
    let mut heights = field.heights().clone();
    let mut splats = field.splat_weights().cloned();
    for (index, hit) in footprint.samples {
        let i = index as usize;
        let before = TerrainSample {
            height: heights[i],
            weights: splats.as_ref().map_or([255, 0, 0, 0], |s| s[i]),
        };
        let after = corridor.blend(before, hit)?;
        if before == after {
            continue;
        }
        if before.height != after.height {
            Arc::make_mut(&mut heights)[i] = after.height;
        }
        if before.weights != after.weights {
            let weights = splats.get_or_insert_with(|| vec![[255, 0, 0, 0]; heights.len()].into());
            Arc::make_mut(weights)[i] = after.weights;
        }
        let stride = last[0] + 1;
        dirty.include_rects([index % stride, index / stride], last, 0, false);
    }
    if dirty.physics_rect.is_some() {
        let mut updated = if Arc::ptr_eq(&heights, field.heights()) {
            field.clone()
        } else {
            Heightfield3dAsset::new(
                field.rows(),
                field.columns(),
                field.size(),
                field.height_scale(),
                heights,
            )
            .map_err(|_| TerrainBrushError::InvalidStroke)?
        };
        if let Some(weights) = splats {
            updated = updated
                .with_splat_weights(weights)
                .map_err(|_| TerrainBrushError::InvalidStroke)?;
        }
        *field = updated;
        dirty.affected_tiles.insert([0, 0]);
    }
    Ok(dirty)
}

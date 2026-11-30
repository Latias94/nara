use std::ops::Range;

use bytemuck::{Pod, Zeroable};
use nara_core::{Vec3, Vec4};
use nara_render_core::{ViewportRect, gpu::WgpuRenderError};

use super::scene::Camera;

// Match the fragment lookup in pbr/clusters.wesl.
const COLUMNS: usize = 16;
const ROWS: usize = 9;
const SLICES: usize = 24;
const CELLS: usize = COLUMNS * ROWS * SLICES;
const HEADER_WORDS: usize = CELLS + 1;

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct ClusterView {
    pixels: [f32; 4],
    near: [f32; 4],
    depth: [f32; 4],
}

pub(super) struct ClusterGrid {
    pub(super) view: ClusterView,
    camera: Camera,
    columns: [[f64; 4]; COLUMNS + 1],
    rows: [[f64; 4]; ROWS + 1],
}

impl ClusterGrid {
    pub(super) fn new(camera: Camera, viewport: ViewportRect) -> Self {
        let clip = camera.mapping.world_to_clip_matrix();
        let far = camera.mapping.clip_to_world_matrix().w_axis;
        let finite_span = camera.distance(far.truncate() / far.w);
        // The last slice is open-ended for infinite cameras. Lights beyond this nominal
        // extent share that slice and still participate in the exact per-fragment test.
        let span = if finite_span.is_finite() && finite_span >= f32::MIN_POSITIVE {
            finite_span
        } else {
            1_024.0
        };
        let eye_depth = camera.distance(camera.eye.truncate()).abs();
        let near = if camera.eye.w != 0.0 && eye_depth.is_finite() {
            eye_depth
        } else {
            span * 0.01
        };
        let unit = near.clamp(
            (span / 1_048_576.0).max(f32::MIN_POSITIVE),
            (span * 0.5).max(f32::MIN_POSITIVE),
        );
        let scale = SLICES as f32 / (1.0 + span / unit).log2();
        Self {
            view: ClusterView {
                pixels: [
                    viewport.physical_x as f32,
                    viewport.physical_y as f32,
                    COLUMNS as f32 / viewport.physical_width as f32,
                    ROWS as f32 / viewport.physical_height as f32,
                ],
                near: camera.near_center.extend(unit).to_array(),
                depth: camera.depth_axis.extend(scale).to_array(),
            },
            camera,
            columns: split_planes(clip.row(0), clip.row(3)),
            rows: split_planes(-clip.row(1), clip.row(3)),
        }
    }

    pub(super) fn sphere(&self, center: Vec3, radius: f32) -> Option<ClusterSpan> {
        let center = center.as_dvec3();
        let radius = f64::from(radius);
        let delta = center - self.camera.near_center.as_dvec3();
        let axis = self.camera.depth_axis.as_dvec3();
        let distance = delta.dot(axis);
        // Keep the exact boundary and account for rounding in the shader's f32 dot product.
        let slack = (delta.abs().dot(axis.abs()) + radius) * 2.0e-6;
        let depth_radius = radius * axis.length() + slack;
        if distance + depth_radius < 0.0 {
            return None;
        }
        Some(ClusterSpan {
            columns: overlap(&self.columns, center.to_array(), radius)?,
            rows: overlap(&self.rows, center.to_array(), radius)?,
            slices: self.slice(distance - depth_radius)..self.slice(distance + depth_radius) + 1,
        })
    }

    pub(super) fn assign(
        &self,
        offset: usize,
        spheres: impl Iterator<Item = (Vec3, f32)>,
    ) -> impl Iterator<Item = (u32, ClusterSpan)> {
        spheres
            .enumerate()
            .filter_map(move |(index, (center, radius))| {
                let span = self.sphere(center, radius)?;
                Some(((offset + index) as u32, span))
            })
    }

    fn slice(&self, depth: f64) -> usize {
        let unit = f64::from(self.view.near[3]);
        let scale = f64::from(self.view.depth[3]);
        (((1.0 + depth.max(0.0) / unit).log2() * scale) as usize).min(SLICES - 1)
    }
}

fn split_planes<const N: usize>(axis: Vec4, w: Vec4) -> [[f64; 4]; N] {
    let axis = axis.as_dvec4();
    let w = w.as_dvec4();
    std::array::from_fn(|index| {
        let ndc = 2.0 * index as f64 / (N - 1) as f64 - 1.0;
        let plane = axis - ndc * w;
        let length = plane.truncate().length();
        if length == 0.0 {
            plane.to_array()
        } else {
            (plane / length).to_array()
        }
    })
}

fn overlap(planes: &[[f64; 4]], center: [f64; 3], radius: f64) -> Option<Range<usize>> {
    let inside = |plane: &[f64; 4], sign: f64| {
        let [x, y, z] = std::array::from_fn(|i| plane[i] * center[i]);
        let slack = (x.abs() + y.abs() + z.abs() + plane[3].abs() + radius) * 2.0e-6;
        sign * (x + y + z + plane[3]) >= -radius - slack
    };
    // The outer side of each strip is the same homogeneous plane as its neighbor's inner side.
    let first = planes[1..].iter().position(|plane| inside(plane, -1.0))?;
    let last = planes[..planes.len() - 1]
        .iter()
        .rposition(|plane| inside(plane, 1.0))?;
    (first <= last).then_some(first..last + 1)
}

pub(super) struct ClusterSpan {
    columns: Range<usize>,
    rows: Range<usize>,
    slices: Range<usize>,
}

impl ClusterSpan {
    fn cells(&self) -> impl Iterator<Item = usize> + '_ {
        self.slices.clone().flat_map(move |slice| {
            self.rows.clone().flat_map(move |row| {
                let start = (slice * ROWS + row) * COLUMNS;
                self.columns.clone().map(move |column| start + column)
            })
        })
    }
}

#[derive(Default)]
pub(super) struct ClusterLists {
    words: Vec<u32>,
    spans: Vec<(u32, ClusterSpan)>,
}

impl ClusterLists {
    pub(super) fn pack(
        &mut self,
        entries: impl Iterator<Item = (u32, ClusterSpan)>,
        max_binding_bytes: u64,
    ) -> Result<&[u32], WgpuRenderError> {
        const CAPACITY: WgpuRenderError = WgpuRenderError::Capacity("3D cluster lists");
        self.words.clear();
        self.spans.clear();
        self.words.try_reserve(HEADER_WORDS).map_err(|_| CAPACITY)?;
        self.words.resize(HEADER_WORDS, 0);
        for (index, span) in entries {
            for cell in span.cells() {
                self.words[cell + 1] = self.words[cell + 1].checked_add(1).ok_or(CAPACITY)?;
            }
            self.spans.try_reserve(1).map_err(|_| CAPACITY)?;
            self.spans.push((index, span));
        }
        let mut end = HEADER_WORDS as u32;
        for offset in &mut self.words {
            end = end.checked_add(*offset).ok_or(CAPACITY)?;
            *offset = end;
        }
        if u64::from(end) * size_of::<u32>() as u64 > max_binding_bytes {
            return Err(CAPACITY);
        }
        self.words
            .try_reserve(end as usize - HEADER_WORDS)
            .map_err(|_| CAPACITY)?;
        self.words.resize(end as usize, 0);
        for (index, span) in &self.spans {
            for cell in span.cells() {
                let offset = self.words[cell];
                self.words[cell] = offset + 1;
                self.words[offset as usize] = *index;
            }
        }
        // The forward cursors ended at the start of the next cell. Restore the start table.
        self.words.copy_within(0..CELLS, 1);
        self.words[0] = HEADER_WORDS as u32;
        Ok(&self.words)
    }
}

#[cfg(test)]
mod tests;

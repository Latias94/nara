use std::ops::Range;

use bytemuck::{Pod, Zeroable};
use nara_core::{Vec3, Vec4};
use nara_render_core::{ViewportRect, gpu::WgpuRenderError};

use crate::ViewJitter3d;

use super::scene::Camera;

// Match the fragment lookup in pbr/clusters.wesl.
const COLUMNS: usize = 16;
const ROWS: usize = 9;
const SLICES: usize = 24;
pub(super) const CELLS: usize = COLUMNS * ROWS * SLICES;
const HEADER_WORDS: usize = CELLS + 1;
const ROUNDING_SLACK: f64 = 2.0e-6;

/// Uniform layout consumed by the stock `Cluster` shader helpers.
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub struct ClusterView {
    pixels: [f32; 4],
    near: [f32; 4],
    depth: [f32; 4],
}

/// Partitions a raster viewport into frustum strips and logarithmic depth slices.
pub struct ClusterGrid {
    pub view: ClusterView,
    camera: Camera,
    finite_span: Option<f64>,
    columns: [[f64; 4]; COLUMNS + 1],
    rows: [[f64; 4]; ROWS + 1],
}

impl ClusterGrid {
    pub fn new(
        camera: crate::CameraGeometry3d,
        viewport: ViewportRect,
        jitter: ViewJitter3d,
    ) -> Self {
        let clip = jitter.raster_clip(camera.mapping.world_to_clip_matrix());
        let axis = camera.depth_axis.as_dvec3();
        // Reverse-Z reaches its far plane at clip.z = 0. For an infinite projection,
        // that row has no spatial normal.
        let far = clip.row(2).as_dvec4();
        let normal = far.truncate();
        let far_scale = -normal.dot(axis) / axis.length_squared();
        let finite_span = (far_scale > 0.0)
            .then(|| (normal.dot(camera.near_center.as_dvec3()) + far.w) / far_scale)
            .filter(|span| span.is_finite() && *span > 0.0);
        // The last slice is open-ended for infinite cameras. Lights beyond this nominal
        // extent share that slice and still participate in the exact per-fragment test.
        let span = finite_span
            .map(|span| span as f32)
            .filter(|span| span.is_finite() && *span >= f32::MIN_POSITIVE)
            .unwrap_or(1_024.0);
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
            finite_span,
            columns: split_planes(clip.row(0), clip.row(3)),
            rows: split_planes(-clip.row(1), clip.row(3)),
        }
    }

    /// Finds the cells overlapped by a world-space bounding sphere.
    pub fn sphere(&self, center: Vec3, radius: f32) -> Option<ClusterSpan> {
        let center = center.as_dvec3();
        let radius = f64::from(radius);
        let near_center = self.camera.near_center.as_dvec3();
        let axis = self.camera.depth_axis.as_dvec3();
        let distance = (center - near_center).dot(axis);
        // Keep the exact boundary and account for rounding in the shader's f32 dot product.
        let slack = ((center.abs() + near_center.abs()).dot(axis.abs()) + radius) * ROUNDING_SLACK;
        let depth_radius = radius * axis.length() + slack;
        if distance + depth_radius < 0.0 {
            return None;
        }
        if let Some(span) = self.finite_span
            && distance - depth_radius > span
        {
            // An externally constructed mapping may have an oblique far plane.
            let far = self.camera.mapping.world_to_clip_matrix().row(2).as_dvec4();
            let normal = far.truncate();
            let far_radius = radius * normal.length();
            let slack =
                (normal.abs().dot(center.abs()) + far.w.abs() + far_radius) * ROUNDING_SLACK;
            if normal.dot(center) + far.w < -far_radius - slack {
                return None;
            }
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
        let slack = (x.abs() + y.abs() + z.abs() + plane[3].abs() + radius) * ROUNDING_SLACK;
        sign * (x + y + z + plane[3]) >= -radius - slack
    };
    // The outer side of each strip is the same homogeneous plane as its neighbor's inner side.
    let first = planes[1..].iter().position(|plane| inside(plane, -1.0))?;
    let last = planes[..planes.len() - 1]
        .iter()
        .rposition(|plane| inside(plane, 1.0))?;
    (first <= last).then_some(first..last + 1)
}

/// Rectangular interval of cells covered by an admitted primitive.
pub struct ClusterSpan {
    columns: Range<usize>,
    rows: Range<usize>,
    slices: Range<usize>,
}

impl ClusterSpan {
    pub(super) fn cells(&self) -> impl Iterator<Item = usize> + '_ {
        self.slices.clone().flat_map(move |slice| {
            self.rows.clone().flat_map(move |row| {
                let start = (slice * ROWS + row) * COLUMNS;
                self.columns.clone().map(move |column| start + column)
            })
        })
    }
}

/// Packs each cell's primitive indices in insertion order.
#[derive(Default)]
pub struct ClusterLists {
    words: Vec<u32>,
    spans: Vec<(u32, ClusterSpan)>,
}

impl ClusterLists {
    const CAPACITY: WgpuRenderError = WgpuRenderError::Capacity("3D cluster lists");

    /// Returns the cell offset table followed by each cell's list of indices.
    pub fn pack(
        &mut self,
        entries: impl Iterator<Item = (u32, ClusterSpan)>,
        max_binding_bytes: u64,
    ) -> Result<&[u32], WgpuRenderError> {
        self.words.clear();
        self.append_table(entries, max_binding_bytes)?;
        Ok(&self.words)
    }

    pub(super) fn pack_view(
        &mut self,
        lights: Option<impl Iterator<Item = (u32, ClusterSpan)>>,
        probes: Option<impl Iterator<Item = (u32, ClusterSpan)>>,
        max_binding_bytes: u64,
    ) -> Result<(&[u32], u32), WgpuRenderError> {
        self.words.clear();
        if let Some(lights) = lights {
            self.append_table(lights, max_binding_bytes)?;
        }
        // The shader adds this base to the probe table's relative header offsets.
        let probe_offset = if let Some(probes) = probes {
            let offset = self.words.len() as u32;
            self.append_table(probes, max_binding_bytes)?;
            offset
        } else {
            0
        };
        Ok((&self.words, probe_offset))
    }

    fn append_table(
        &mut self,
        entries: impl Iterator<Item = (u32, ClusterSpan)>,
        max_binding_bytes: u64,
    ) -> Result<(), WgpuRenderError> {
        let start = self.words.len();
        let max_words = (max_binding_bytes / size_of::<u32>() as u64).min(u64::from(u32::MAX));
        let table_limit = (max_words as usize)
            .checked_sub(start)
            .ok_or(Self::CAPACITY)?;
        if table_limit < HEADER_WORDS {
            return Err(Self::CAPACITY);
        }
        self.spans.clear();
        self.words
            .try_reserve(HEADER_WORDS)
            .map_err(|_| Self::CAPACITY)?;
        self.words.resize(start + HEADER_WORDS, 0);
        let header = &mut self.words[start..];
        for (index, span) in entries {
            for cell in span.cells() {
                header[cell + 1] = header[cell + 1].checked_add(1).ok_or(Self::CAPACITY)?;
            }
            self.spans.try_reserve(1).map_err(|_| Self::CAPACITY)?;
            self.spans.push((index, span));
        }
        let mut end = HEADER_WORDS as u32;
        for offset in header {
            end = end.checked_add(*offset).ok_or(Self::CAPACITY)?;
            *offset = end;
        }
        if end as usize > table_limit {
            return Err(Self::CAPACITY);
        }
        self.words
            .try_reserve(end as usize - HEADER_WORDS)
            .map_err(|_| Self::CAPACITY)?;
        self.words.resize(start + end as usize, 0);
        let table = &mut self.words[start..];
        for (index, span) in &self.spans {
            for cell in span.cells() {
                let offset = table[cell];
                table[cell] = offset + 1;
                table[offset as usize] = *index;
            }
        }
        // The forward cursors ended at the start of the next cell. Restore the start table.
        table.copy_within(0..CELLS, 1);
        table[0] = HEADER_WORDS as u32;
        Ok(())
    }
}

#[cfg(test)]
#[path = "../../tests/unit/gpu/clusters/tests.rs"]
mod tests;

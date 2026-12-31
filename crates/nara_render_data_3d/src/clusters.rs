//! Cluster projection and ordered cell list packing.
use std::ops::Range;

use crate::view_geometry::{CameraGeometry3d as Camera, ViewJitter3d};
use bytemuck::{Pod, Zeroable};
use nara_core::ViewportRect;
use nara_core::{Vec3, Vec4};

#[derive(Clone, Copy, Debug, thiserror::Error)]
#[error("Cluster table exceeds capacity")]
pub struct ClusterCapacity;

// Match the fragment lookup in pbr/clusters.wesl.
const COLUMNS: usize = 16;
const ROWS: usize = 9;
pub const SLICES: usize = 24;
const CELLS_PER_SLICE: usize = COLUMNS * ROWS;
pub const CELLS: usize = COLUMNS * ROWS * SLICES;
const HEADER_WORDS: usize = CELLS + 1;
const ROUNDING_SLACK: f64 = 2.0e-6;

const _: () = assert!(size_of::<ClusterView>() == 48);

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
    pub fn new(camera: Camera, viewport: ViewportRect, jitter: ViewJitter3d) -> Self {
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
                    COLUMNS as f32 / viewport.physical_width.max(1) as f32,
                    ROWS as f32 / viewport.physical_height.max(1) as f32,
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
        if !center.is_finite() || !radius.is_finite() || radius < 0.0 {
            return None;
        }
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

    pub fn assign(
        &self,
        offset: usize,
        spheres: impl Iterator<Item = (Vec3, f32)>,
    ) -> impl Iterator<Item = (u32, ClusterSpan)> {
        spheres
            .enumerate()
            .filter_map(move |(index, (center, radius))| {
                let span = self.sphere(center, radius)?;
                Some((u32::try_from(offset.checked_add(index)?).ok()?, span))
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
    pub fn cells(&self) -> impl Iterator<Item = usize> + '_ {
        self.slices.clone().flat_map(move |slice| {
            self.rows.clone().flat_map(move |row| {
                let start = (slice * ROWS + row) * COLUMNS;
                self.columns.clone().map(move |column| start + column)
            })
        })
    }
}

/// Disjoint per-Z-slice output buffers for Pass 2 of deterministic cluster table packing.
pub struct PreparedClusterSlice<'a> {
    slice: usize,
    base_offset: u32,
    header: &'a mut [u32],
    payload: &'a mut [u32],
}

/// Read-only spans and optional dense masks shared across all Z-slices during Pass 2.
pub struct ClusterPackPlan<'a> {
    spans: &'a [(u32, ClusterSpan)],
    masks: Option<&'a [AxisMasks]>,
    entry_count: usize,
}

impl ClusterPackPlan<'_> {
    /// Packs one Z-slice deterministically into its disjoint header and payload slices.
    pub fn pack_slice(&self, slice: PreparedClusterSlice<'_>) {
        if let Some(masks) = self.masks {
            pack_dense_slice(
                slice.slice,
                slice.base_offset,
                slice.header,
                slice.payload,
                masks,
            );
        } else {
            pack_sparse_slice(
                slice.slice,
                slice.base_offset,
                slice.header,
                slice.payload,
                self.spans,
            );
        }
    }

    /// Number of admitted primitives in this table.
    #[must_use]
    pub const fn span_count(&self) -> usize {
        self.spans.len()
    }

    /// Total cell-primitive entries written across all Z-slices in this table.
    #[must_use]
    pub const fn entry_count(&self) -> usize {
        self.entry_count
    }
}

/// Runs Pass 2 sequentially across all Z-slices in ascending slice order.
pub fn pack_slices_sequential(
    plan: &ClusterPackPlan<'_>,
    slices: [PreparedClusterSlice<'_>; SLICES],
) {
    for slice in slices {
        plan.pack_slice(slice);
    }
}

/// Packs each cell's primitive indices in insertion order.
#[derive(Default)]
pub struct ClusterLists {
    words: Vec<u32>,
    spans: Vec<(u32, ClusterSpan)>,
    masks: Vec<AxisMasks>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PackedClusterView {
    pub has_lights: bool,
    pub probe_offset: Option<u32>,
    pub decal_offset: Option<u32>,
    pub decal_metadata_offset: Option<u32>,
}

impl ClusterLists {
    /// Returns the cell offset table followed by each cell's list of indices.
    pub fn pack(
        &mut self,
        entries: impl Iterator<Item = (u32, ClusterSpan)>,
        max_binding_bytes: u64,
    ) -> Result<&[u32], ClusterCapacity> {
        self.pack_with(entries, max_binding_bytes, pack_slices_sequential)
    }

    /// Packs a single table using a caller-supplied Z-slice executor (sequential or parallel).
    pub fn pack_with(
        &mut self,
        entries: impl Iterator<Item = (u32, ClusterSpan)>,
        max_binding_bytes: u64,
        mut run_slices: impl FnMut(&ClusterPackPlan<'_>, [PreparedClusterSlice<'_>; SLICES]),
    ) -> Result<&[u32], ClusterCapacity> {
        self.words.clear();
        self.append_table_with(entries, max_binding_bytes, &mut run_slices)?;
        Ok(&self.words)
    }

    pub fn pack_view(
        &mut self,
        lights: Option<impl Iterator<Item = (u32, ClusterSpan)>>,
        probes: Option<impl Iterator<Item = (u32, ClusterSpan)>>,
        max_binding_bytes: u64,
    ) -> Result<(&[u32], u32), ClusterCapacity> {
        self.pack_view_with(lights, probes, max_binding_bytes, pack_slices_sequential)
    }

    /// Packs optional light and probe tables sequentially in header/offset order while
    /// executing each table's Pass 2 Z-slice writes via `run_slices`.
    pub fn pack_view_with(
        &mut self,
        lights: Option<impl Iterator<Item = (u32, ClusterSpan)>>,
        probes: Option<impl Iterator<Item = (u32, ClusterSpan)>>,
        max_binding_bytes: u64,
        run_slices: impl FnMut(&ClusterPackPlan<'_>, [PreparedClusterSlice<'_>; SLICES]),
    ) -> Result<(&[u32], u32), ClusterCapacity> {
        let (words, view) = self.pack_view_full_with(
            lights,
            probes,
            None::<std::iter::Empty<_>>,
            &[],
            max_binding_bytes,
            run_slices,
        )?;
        Ok((words, view.probe_offset.unwrap_or(0)))
    }

    /// All offsets are absolute word offsets. Each cell header remains table-relative.
    pub fn pack_view_full_with(
        &mut self,
        lights: Option<impl Iterator<Item = (u32, ClusterSpan)>>,
        probes: Option<impl Iterator<Item = (u32, ClusterSpan)>>,
        decals: Option<impl Iterator<Item = (u32, ClusterSpan)>>,
        decal_record_words: &[u32],
        max_binding_bytes: u64,
        mut run_slices: impl FnMut(&ClusterPackPlan<'_>, [PreparedClusterSlice<'_>; SLICES]),
    ) -> Result<(&[u32], PackedClusterView), ClusterCapacity> {
        self.words.clear();
        if decals.is_none() && !decal_record_words.is_empty() {
            return Err(ClusterCapacity);
        }
        let max_words = (max_binding_bytes / 4).min(u64::from(u32::MAX));
        let table_bytes = max_words
            .checked_sub(decal_record_words.len() as u64)
            .ok_or(ClusterCapacity)?
            * 4;
        let mut packed = PackedClusterView {
            has_lights: lights.is_some(),
            ..Default::default()
        };
        if let Some(entries) = lights {
            self.append_table_with(entries, table_bytes, &mut run_slices)?;
        }
        if let Some(entries) = probes {
            packed.probe_offset = Some(self.words.len() as u32);
            self.append_table_with(entries, table_bytes, &mut run_slices)?;
        }
        if let Some(entries) = decals {
            packed.decal_offset = Some(self.words.len() as u32);
            self.append_table_with(entries, table_bytes, &mut run_slices)?;
            packed.decal_metadata_offset = Some(self.words.len() as u32);
            self.words
                .try_reserve(decal_record_words.len())
                .map_err(|_| ClusterCapacity)?;
            self.words.extend_from_slice(decal_record_words);
        }
        Ok((&self.words, packed))
    }

    fn append_table_with(
        &mut self,
        entries: impl Iterator<Item = (u32, ClusterSpan)>,
        max_binding_bytes: u64,
        run_slices: &mut impl FnMut(&ClusterPackPlan<'_>, [PreparedClusterSlice<'_>; SLICES]),
    ) -> Result<(), ClusterCapacity> {
        let start = self.words.len();
        let max_words = (max_binding_bytes / size_of::<u32>() as u64).min(u64::from(u32::MAX));
        let table_limit = (max_words as usize)
            .checked_sub(start)
            .ok_or(ClusterCapacity)?;
        if table_limit < HEADER_WORDS {
            return Err(ClusterCapacity);
        }
        self.spans.clear();
        self.words
            .try_reserve(HEADER_WORDS)
            .map_err(|_| ClusterCapacity)?;
        self.words.resize(start + HEADER_WORDS, 0);
        let mut words = HEADER_WORDS;
        let mut slice_counts = [0usize; SLICES];
        for (index, span) in entries {
            let xy = span.columns.len() * span.rows.len();
            let count = xy * span.slices.len();
            words = words.checked_add(count).ok_or(ClusterCapacity)?;
            if words > table_limit {
                return Err(ClusterCapacity);
            }
            for z in span.slices.clone() {
                slice_counts[z] += xy;
            }
            self.spans.try_reserve(1).map_err(|_| ClusterCapacity)?;
            self.spans.push((index, span));
        }
        let entry_count = words - HEADER_WORDS;
        self.words
            .try_reserve(entry_count)
            .map_err(|_| ClusterCapacity)?;
        self.words.resize(start + words, 0);

        let mut slice_offsets = [0usize; SLICES + 1];
        slice_offsets[0] = HEADER_WORDS;
        for z in 0..SLICES {
            slice_offsets[z + 1] = slice_offsets[z] + slice_counts[z];
        }
        debug_assert_eq!(slice_offsets[SLICES], words);

        // Amortize the fixed per-cell mask scan only for dense assignments.
        let use_dense = self.spans.len() >= 16 && entry_count / self.spans.len() >= 128;
        if use_dense {
            self.masks.clear();
            self.masks
                .try_reserve(self.spans.len().div_ceil(64))
                .map_err(|_| ClusterCapacity)?;
            self.masks.extend(self.spans.chunks(64).map(AxisMasks::new));
        }

        let table = &mut self.words[start..];
        let (header_all, payload_all) = table.split_at_mut(HEADER_WORDS);
        header_all[CELLS] = words as u32;
        let mut header_rest = &mut header_all[..CELLS];
        let mut payload_rest = payload_all;
        let slices: [PreparedClusterSlice<'_>; SLICES] = std::array::from_fn(|z| {
            let (header, next_header) =
                std::mem::take(&mut header_rest).split_at_mut(CELLS_PER_SLICE);
            header_rest = next_header;
            let (payload, next_payload) =
                std::mem::take(&mut payload_rest).split_at_mut(slice_counts[z]);
            payload_rest = next_payload;
            PreparedClusterSlice {
                slice: z,
                base_offset: slice_offsets[z] as u32,
                header,
                payload,
            }
        });
        let plan = ClusterPackPlan {
            spans: &self.spans,
            masks: use_dense.then_some(self.masks.as_slice()),
            entry_count,
        };
        run_slices(&plan, slices);
        Ok(())
    }
}

// One bit per input position. IDs can repeat or be out of order.
struct AxisMasks {
    x: [u64; COLUMNS],
    y: [u64; ROWS],
    z: [u64; SLICES],
    ids: [u32; 64],
}

impl AxisMasks {
    fn new(group: &[(u32, ClusterSpan)]) -> Self {
        let mut masks = Self {
            x: [0; COLUMNS],
            y: [0; ROWS],
            z: [0; SLICES],
            ids: [0; 64],
        };
        for (bit, (id, span)) in group.iter().enumerate() {
            masks.ids[bit] = *id;
            for x in &mut masks.x[span.columns.clone()] {
                *x |= 1 << bit;
            }
            for y in &mut masks.y[span.rows.clone()] {
                *y |= 1 << bit;
            }
            for z in &mut masks.z[span.slices.clone()] {
                *z |= 1 << bit;
            }
        }
        masks
    }
}

// Intersect the three intervals for one Z-slice and emit in insertion order, writing each
// cell's entire list contiguously into this slice's disjoint payload region.
fn pack_dense_slice(
    z: usize,
    base_offset: u32,
    header_slice: &mut [u32],
    payload_slice: &mut [u32],
    groups: &[AxisMasks],
) {
    let mut cursor = 0usize;
    for y in 0..ROWS {
        for x in 0..COLUMNS {
            let local_cell = y * COLUMNS + x;
            header_slice[local_cell] = base_offset + cursor as u32;
            for group in groups {
                let mut bits = group.x[x] & group.y[y] & group.z[z];
                if bits == u64::MAX {
                    payload_slice[cursor..cursor + 64].copy_from_slice(&group.ids);
                    cursor += 64;
                    continue;
                }
                while bits != 0 {
                    payload_slice[cursor] = group.ids[bits.trailing_zeros() as usize];
                    cursor += 1;
                    bits &= bits - 1;
                }
            }
        }
    }
    debug_assert_eq!(cursor, payload_slice.len());
}

// Count and scatter one Z-slice's overlapping spans in insertion order within L1-sized stack arrays.
fn pack_sparse_slice(
    z: usize,
    base_offset: u32,
    header_slice: &mut [u32],
    payload_slice: &mut [u32],
    spans: &[(u32, ClusterSpan)],
) {
    if payload_slice.is_empty() {
        header_slice.fill(base_offset);
        return;
    }
    let mut counts = [0u32; CELLS_PER_SLICE];
    for (_, span) in spans {
        if !span.slices.contains(&z) {
            continue;
        }
        for y in span.rows.clone() {
            let row_start = y * COLUMNS;
            for x in span.columns.clone() {
                counts[row_start + x] += 1;
            }
        }
    }
    let mut local_cursors = [0usize; CELLS_PER_SLICE];
    let mut cursor = 0usize;
    for ((header, local_cursor), &count) in
        header_slice.iter_mut().zip(&mut local_cursors).zip(&counts)
    {
        *header = base_offset + cursor as u32;
        *local_cursor = cursor;
        cursor += count as usize;
    }
    debug_assert_eq!(cursor, payload_slice.len());
    for (index, span) in spans {
        if !span.slices.contains(&z) {
            continue;
        }
        for y in span.rows.clone() {
            let row_start = y * COLUMNS;
            for x in span.columns.clone() {
                let local_cell = row_start + x;
                let dst = local_cursors[local_cell];
                local_cursors[local_cell] = dst + 1;
                payload_slice[dst] = *index;
            }
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/clusters.rs"]
mod tests;

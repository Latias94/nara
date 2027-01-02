use super::{Aabb3d, Affine3A, Fingerprint, InstanceTable, SpatialWork, union_bounds};
use crate::gpu::instances::pad_vertex_bounds;

pub(super) const CASTER_CHUNK_SIZE: usize = 256;
const GRID: usize = 8;
type Cells = [Option<Aabb3d>; GRID * GRID];

impl SpatialWork {
    fn bounds<'a>(
        &mut self,
        table: &'a InstanceTable,
        slots: &'a [usize],
    ) -> impl Iterator<Item = (usize, Aabb3d)> + 'a {
        self.visited_bounds += slots.len();
        slots
            .iter()
            .filter_map(|&slot| Some((slot, table.draws[slot].bounds?)))
    }
}

#[derive(Default)]
pub(super) struct CasterSummary {
    pub(super) has_unknown_bounds: bool,
    pub(super) caster_buckets: Vec<Aabb3d>,
    pub(super) proxy_padding: f32,
    grid_domain: Option<GridDomain>,
    chunks: Vec<CasterChunk>,
}

#[derive(Default)]
struct CasterChunk {
    has_unknown_bounds: bool,
    overall: Option<Aabb3d>,
    proxy_expansion: f32,
    cells: Vec<(u8, Aabb3d)>,
}

#[derive(Clone, Copy)]
struct GridDomain {
    min: [f32; 2],
    span: [f32; 2],
}

impl GridDomain {
    fn new(bounds: Aabb3d) -> Self {
        let size = bounds.size();
        Self {
            min: [bounds.min().x, bounds.min().z],
            span: [size.x.max(1e-3), size.z.max(1e-3)],
        }
    }

    // Compare against the last actual grid, never the previous frame. Clamping changes
    // cell membership only. The stored world bounds are never clipped to a cell edge.
    fn fits(self, next: Self) -> bool {
        (0..2).all(|axis| {
            let span = self.span[axis];
            let offset = next.min[axis] - self.min[axis];
            (0.5 * span..=2.0 * span).contains(&next.span[axis])
                && offset >= -0.5 * span
                && offset + next.span[axis] <= 1.5 * span
        })
    }

    fn insert(self, cells: &mut Cells, bounds: Aabb3d) {
        let center = bounds.center();
        let cell = |value: f32, axis: usize| {
            (((value - self.min[axis]) / self.span[axis]) * GRID as f32)
                .clamp(0.0, (GRID - 1) as f32) as usize
        };
        include(
            &mut cells[cell(center.z, 1) * GRID + cell(center.x, 0)],
            bounds,
        );
    }
}

fn include(target: &mut Option<Aabb3d>, bounds: Aabb3d) {
    *target = Some(target.map_or(bounds, |old| union_bounds(old, bounds)));
}

impl CasterChunk {
    // Populate cells against the pinned domain during the same visit as the maxima.
    // A cold build needs a separate cell pass once all chunks establish the domain.
    fn rebuild(
        &mut self,
        table: &InstanceTable,
        slots: &[usize],
        proxy: Option<Aabb3d>,
        domain: Option<GridDomain>,
        work: &mut SpatialWork,
    ) {
        work.rebuilt_chunks += 1;
        self.overall = None;
        self.proxy_expansion = 0.0;
        let mut cells = [None; GRID * GRID];
        let mut known = 0;
        for (slot, b) in work.bounds(table, slots) {
            known += 1;
            include(&mut self.overall, b);
            if let Some(local) = proxy {
                self.proxy_expansion = self
                    .proxy_expansion
                    .max(proxy_expansion(table, slot, b, local));
            }
            if let Some(grid) = domain {
                grid.insert(&mut cells, b);
            }
        }
        self.has_unknown_bounds = known != slots.len();
        if domain.is_some() {
            self.store_cells(cells);
        }
    }

    fn store_cells(&mut self, cells: Cells) {
        self.cells.clear();
        self.cells.extend(
            cells
                .into_iter()
                .enumerate()
                .filter_map(|(i, b)| Some((i as u8, b?))),
        );
    }
}

// Keep chunk maxima unrounded so removing the former maximum can shrink the margin.
fn proxy_expansion(table: &InstanceTable, slot: usize, base: Aabb3d, local: Aabb3d) -> f32 {
    let draw = &table.draws[slot];
    let low = table.data[slot].translation_low();
    let Some(world) = local
        .transformed(draw.transform)
        .and_then(|b| b.transformed(Affine3A::from_translation(low)))
        .and_then(|b| pad_vertex_bounds(b, draw.route.padding))
    else {
        return f32::INFINITY;
    };
    (base.min() - world.min())
        .max_element()
        .max((world.max() - base.max()).max_element())
}

impl CasterSummary {
    pub(super) fn update(
        &mut self,
        table: &InstanceTable,
        slots: &[usize],
        fingerprint: &Fingerprint,
        dirty: &[usize],
        work: &mut SpatialWork,
    ) {
        let proxy = fingerprint
            .proxy
            .as_ref()
            .and_then(|key| pad_vertex_bounds(key.0.bounds(), fingerprint.padding));
        let mut raw = if fingerprint.proxy.is_some() && proxy.is_none() {
            f32::INFINITY
        } else {
            0.0
        };
        self.caster_buckets.clear();
        self.has_unknown_bounds = false;
        if slots.len() <= GRID * GRID {
            for (slot, b) in work.bounds(table, slots) {
                self.caster_buckets.push(b);
                if let Some(local) = proxy {
                    raw = raw.max(proxy_expansion(table, slot, b, local));
                }
            }
            self.has_unknown_bounds = self.caster_buckets.len() != slots.len();
        } else {
            raw = raw.max(self.update_chunks(table, slots, proxy, dirty, work));
        }
        self.proxy_padding = if raw > 0.0 { raw.next_up() } else { 0.0 };
    }

    fn update_chunks(
        &mut self,
        table: &InstanceTable,
        slots: &[usize],
        proxy: Option<Aabb3d>,
        dirty: &[usize],
        work: &mut SpatialWork,
    ) -> f32 {
        let full = self.chunks.is_empty();
        self.chunks.resize_with(
            slots.len().div_ceil(CASTER_CHUNK_SIZE),
            CasterChunk::default,
        );
        let mut dirty = dirty.iter().copied().peekable();
        let mut overall = None;
        let mut raw = 0.0f32;
        for (i, (chunk, slice)) in self
            .chunks
            .iter_mut()
            .zip(slots.chunks(CASTER_CHUNK_SIZE))
            .enumerate()
        {
            if full || dirty.next_if_eq(&i).is_some() {
                chunk.rebuild(table, slice, proxy, self.grid_domain, work);
            }
            if let Some(bounds) = chunk.overall {
                include(&mut overall, bounds);
            }
            self.has_unknown_bounds |= chunk.has_unknown_bounds;
            raw = raw.max(chunk.proxy_expansion);
        }
        let Some(target) = overall.map(GridDomain::new) else {
            self.grid_domain = None;
            return raw;
        };
        if !self.grid_domain.is_some_and(|domain| domain.fits(target)) {
            self.grid_domain = Some(target);
            for (chunk, slice) in self.chunks.iter_mut().zip(slots.chunks(CASTER_CHUNK_SIZE)) {
                let mut cells = [None; GRID * GRID];
                for (_, b) in work.bounds(table, slice) {
                    target.insert(&mut cells, b);
                }
                chunk.store_cells(cells);
            }
        }
        let mut merged = [None; GRID * GRID];
        for chunk in &self.chunks {
            for &(index, bounds) in &chunk.cells {
                include(&mut merged[index as usize], bounds);
            }
        }
        self.caster_buckets.extend(merged.into_iter().flatten());
        raw
    }
}

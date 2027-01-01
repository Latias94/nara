use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::water) struct GridKey {
    pub(in crate::water) resolution: u32,
    pub(in crate::water) clipmap: bool,
}

impl GridKey {
    pub(in crate::water) fn new(water: Water3d) -> Self {
        Self {
            resolution: nara_render_data_3d::resolve_water_subdivisions(
                water.subdivisions,
                water.infinite_ocean,
            ),
            clipmap: water.infinite_ocean,
        }
    }

    fn index_count(self) -> u32 {
        6 * self.resolution * self.resolution
    }

    fn bytes(self) -> u64 {
        u64::from(self.index_count()) * size_of::<u32>() as u64
    }
}

pub(super) struct WaterGridCache<T> {
    entries: VecDeque<(GridKey, T)>,
    idle: usize,
    bytes: u64,
    budget: u64,
}

impl<T> WaterGridCache<T> {
    pub(super) fn new(budget: u64) -> Self {
        Self {
            entries: VecDeque::new(),
            idle: 0,
            bytes: 0,
            budget,
        }
    }

    pub(super) fn get_or_create<E>(
        &mut self,
        key: GridKey,
        create: impl FnOnce() -> Result<T, E>,
    ) -> Result<&T, E> {
        let cached = self
            .entries
            .iter()
            .position(|(existing, _)| *existing == key)
            .and_then(|index| {
                self.entries.remove(index).map(|(_, grid)| {
                    self.idle -= usize::from(index < self.idle);
                    grid
                })
            });
        let grid = match cached {
            Some(grid) => grid,
            None => {
                let bytes = key.bytes();
                self.trim(self.budget.saturating_sub(bytes));
                let grid = create()?;
                self.bytes += bytes;
                grid
            }
        };
        Ok(&self.entries.push_back_mut((key, grid)).1)
    }

    /// Only the prefix before the current frame's grids can be evicted while recording.
    fn trim(&mut self, limit: u64) {
        while self.bytes > limit
            && self.idle > 0
            && let Some((key, _)) = self.entries.pop_front()
        {
            self.idle -= 1;
            self.bytes -= key.bytes();
        }
    }

    pub(super) fn finish_frame(&mut self) {
        self.idle = self.entries.len();
        self.trim(self.budget);
    }
}

pub(in crate::water) struct WaterGrid {
    pub(in crate::water) indices: wgpu::Buffer,
    pub(in crate::water) count: u32,
    pub(in crate::water) ring_start: u32,
}

impl WaterGrid {
    pub(super) fn new(
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        key: GridKey,
    ) -> Result<Self, WgpuRenderError> {
        let n = key.resolution;
        let hole = n / 4..n * 3 / 4;
        let mut indices = Vec::with_capacity(key.index_count() as usize);
        if key.clipmap {
            for z in hole.clone() {
                for x in hole.clone() {
                    indices.extend(grid_cell(x, z, n + 1));
                }
            }
        }
        let ring_start = indices.len() as u32;
        for z in 0..n {
            for x in 0..n {
                if !key.clipmap || !(hole.contains(&x) && hole.contains(&z)) {
                    indices.extend(grid_cell(x, z, n + 1));
                }
            }
        }
        Ok(Self {
            indices: immutable_buffer(
                gpu,
                "nara_water3d_indices",
                wgpu::BufferUsages::INDEX,
                bytemuck::cast_slice(&indices),
            )?,
            count: indices.len() as u32,
            ring_start,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::convert::Infallible;
    #[test]
    fn authored_water_and_gpu_grids_resolve_identically() {
        for (input, finite, ocean) in [
            (0, 2, 16),
            (17, 17, 20),
            (32, 32, 32),
            (127, 127, 128),
            (u32::MAX, 256, 128),
        ] {
            for (infinite, expected) in [(false, finite), (true, ocean)] {
                let water = Water3d::default()
                    .with_infinite_ocean(infinite)
                    .with_subdivisions(input);
                assert_eq!(GridKey::new(water).resolution, expected);
                for tier in nara_render_data::RenderQualityTier::ALL {
                    let scaled = water.with_quality_tier(tier);
                    assert_eq!(GridKey::new(scaled).resolution, scaled.subdivisions);
                }
            }
        }
    }

    fn finite_grid(subdivisions: u32) -> GridKey {
        GridKey::new(Water3d {
            subdivisions,
            ..Water3d::default()
        })
    }

    #[test]
    fn water_grid_cache_evicts_least_recently_used_and_pins_current_frame() {
        let older = finite_grid(128);
        let recent = finite_grid(129);
        let incoming = finite_grid(130);
        let large = finite_grid(256);
        let budget = recent.bytes() + incoming.bytes();
        let mut grids = WaterGridCache::new(budget);

        for key in [older, recent] {
            grids
                .get_or_create(key, || Ok::<_, Infallible>(10))
                .unwrap();
        }
        grids.finish_frame();
        assert_eq!(
            *grids
                .get_or_create(older, || Ok::<_, Infallible>(20))
                .unwrap(),
            10
        );
        grids.finish_frame();

        grids
            .get_or_create(incoming, || Ok::<_, Infallible>(30))
            .unwrap();
        assert!(!grids.entries.iter().any(|(key, _)| *key == recent));
        grids
            .get_or_create(large, || Ok::<_, Infallible>(40))
            .unwrap();
        assert_eq!(grids.bytes, incoming.bytes() + large.bytes());
        assert_eq!(
            *grids
                .get_or_create(incoming, || Ok::<_, Infallible>(50))
                .unwrap(),
            30
        );
        grids.finish_frame();
        assert_eq!(grids.bytes, incoming.bytes());
        assert_eq!(grids.entries.len(), 1);
    }

    #[test]
    fn water_grid_cache_bounds_residency_across_all_finite_subdivisions() {
        let mut grids = WaterGridCache::new(WATER_GRID_CACHE_BYTES);
        for subdivisions in 2..=256 {
            let key = finite_grid(subdivisions);
            grids
                .get_or_create(key, || Ok::<_, Infallible>(()))
                .unwrap();
            grids.finish_frame();
            assert!(grids.bytes <= WATER_GRID_CACHE_BYTES);
        }
        assert!(!grids.entries.iter().any(|(key, _)| *key == finite_grid(2)));
        assert!(
            grids
                .entries
                .iter()
                .any(|(key, _)| *key == finite_grid(256))
        );
    }
}

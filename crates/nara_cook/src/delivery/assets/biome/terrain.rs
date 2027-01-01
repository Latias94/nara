//! World coordinates stay in f64 until the terrain or chunk origin has been subtracted.
use nara_asset::Heightfield3dAsset;
use nara_core::{Affine3A, Vec2, Vec3, Vec4};
use nara_render_data_3d::{
    BiomeTerrainSample3d, BiomeTerrainSampler3d, TerrainMaterialSplat3d, WorldRectXz3d,
};

pub(super) struct Tile {
    field: Heightfield3dAsset,
    splat: Option<TerrainMaterialSplat3d>,
    holes: Vec<u8>,
    world: Affine3A,
    inverse: Affine3A,
    pub rect: WorldRectXz3d,
}

impl Tile {
    pub fn new(
        field: Heightfield3dAsset,
        splat: Option<TerrainMaterialSplat3d>,
        holes: Vec<u8>,
        world: Affine3A,
    ) -> Option<Self> {
        // Height sampling at a fixed world XZ is single-valued for upright terrain.
        let up = world.matrix3.y_axis;
        if up.x != 0. || up.z != 0. || up.y <= 0. || !world.inverse().is_finite() {
            return None;
        }
        let half = field.size() * 0.5;
        let extent = world.matrix3.x_axis.abs() * half.x + world.matrix3.z_axis.abs() * half.y;
        let [x, _, z] = world.translation.to_array().map(f64::from);
        let rect = WorldRectXz3d {
            min_x: x - f64::from(extent.x),
            max_x: x + f64::from(extent.x),
            min_z: z - f64::from(extent.z),
            max_z: z + f64::from(extent.z),
        };
        let inverse = world.inverse();
        rect.is_valid().then_some(Self {
            field,
            splat,
            holes,
            world,
            inverse,
            rect,
        })
    }

    fn sample(&self, [x, z]: [f64; 2]) -> Option<BiomeTerrainSample3d> {
        if !self.rect.contains([x, z]) {
            return None;
        }
        let [tx, ty, tz] = self.world.translation.to_array().map(f64::from);
        let local = self
            .inverse
            .transform_vector3(Vec3::new((x - tx) as f32, 0., (z - tz) as f32));
        let height = self.field.sample_height(local.x, local.z)?;
        if !self.holes.is_empty() {
            // Match Heightfield3dAsset::cell, including the closed positive endpoint.
            let cell = |p: f32, extent: f32, count: usize| {
                (((f64::from(p) / f64::from(extent) + 0.5) * count as f64) as usize).min(count - 1)
            };
            let columns = self.field.columns() - 1;
            let column = cell(local.x, self.field.size().x, columns);
            let row = cell(local.z, self.field.size().y, self.field.rows() - 1);
            let bit = row * columns + column;
            if self.holes[bit / 8] & (1 << (bit % 8)) != 0 {
                return None;
            }
        }
        let normal = self.field.sample_normal(local.x, local.z)?;
        let splat = match &self.splat {
            None => Vec4::from_array(self.field.sample_splat(local.x, local.z)),
            Some(grid) => palette_weights(
                grid,
                Vec2::new(local.x, local.z) / self.field.size() + Vec2::splat(0.5),
            ),
        };
        Some(BiomeTerrainSample3d {
            ground_y: ty
                + f64::from(
                    self.world
                        .transform_vector3(Vec3::new(local.x, height, local.z))
                        .y,
                ),
            normal: (self.inverse.matrix3.transpose() * normal).try_normalize()?,
            splat,
        })
    }
}

// The species schema addresses the first four palette layers. Normalize against all layers.
fn palette_weights(grid: &TerrainMaterialSplat3d, uv: Vec2) -> Vec4 {
    let last = [grid.columns - 1, grid.rows - 1];
    let p = uv.clamp(Vec2::ZERO, Vec2::ONE) * Vec2::from_array(last.map(|n| n as f32));
    let [x, z] = p.to_array().map(|n| n as u32);
    let sample = |x: u32, z: u32| {
        let offset = ((z.min(last[1]) * grid.columns + x.min(last[0])) * 2) as usize;
        let indices = grid.texels.0[offset].to_le_bytes();
        let weights = grid.texels.0[offset + 1].to_le_bytes().map(f32::from);
        let sum: f32 = weights.iter().sum();
        if sum == 0. {
            return Vec4::X;
        }
        let mut result = Vec4::ZERO;
        for (index, weight) in indices.into_iter().zip(weights) {
            if index < 4 {
                result[index as usize] += weight / sum;
            }
        }
        result
    };
    let row = |z| sample(x, z).lerp(sample(x + 1, z), p.x.fract());
    row(z).lerp(row(z + 1), p.y.fract())
}

/// All tiles, including neighbours outside the output chunk, in stable entity order.
pub(super) struct Terrain<'a> {
    pub tiles: &'a [Tile],
    pub vertical: Option<&'a std::ops::Range<f64>>,
}

impl Terrain<'_> {
    /// Clip the output grid, never the sampler. Small islands in large partitions should
    /// not spend the candidate budget on empty cells.
    pub fn coverage(&self, chunk: WorldRectXz3d) -> Option<WorldRectXz3d> {
        self.tiles
            .iter()
            .filter_map(|tile| {
                let r = WorldRectXz3d {
                    min_x: chunk.min_x.max(tile.rect.min_x),
                    min_z: chunk.min_z.max(tile.rect.min_z),
                    max_x: chunk.max_x.min(tile.rect.max_x),
                    max_z: chunk.max_z.min(tile.rect.max_z),
                };
                r.is_valid().then_some(r)
            })
            .reduce(|a, b| WorldRectXz3d {
                min_x: a.min_x.min(b.min_x),
                min_z: a.min_z.min(b.min_z),
                max_x: a.max_x.max(b.max_x),
                max_z: a.max_z.max(b.max_z),
            })
    }
}

impl BiomeTerrainSampler3d for Terrain<'_> {
    fn sample_terrain(&self, point: [f64; 2]) -> Option<BiomeTerrainSample3d> {
        // Prefer the cell's own storey. A continuous slope crossing the vertical cutoff
        // must still supply blockers on the far side of that cutoff.
        let mut halo = None;
        for sample in self.tiles.iter().filter_map(|tile| tile.sample(point)) {
            if self.vertical.is_none_or(|y| y.contains(&sample.ground_y)) {
                return Some(sample);
            }
            halo.get_or_insert(sample);
        }
        halo
    }
}

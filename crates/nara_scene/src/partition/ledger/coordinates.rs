use super::*;

/// Signed 2D chunk coordinate on the XY plane, using Euclidean division for negative coordinates.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ChunkCoord2d {
    pub x: i32,
    pub y: i32,
}

impl ChunkCoord2d {
    #[must_use]
    pub const fn new(x: i32, y: i32) -> Self {
        Self { x, y }
    }

    #[must_use]
    pub const fn to_grid_coord(self) -> [i32; 3] {
        [self.x, self.y, 0]
    }

    #[must_use]
    pub const fn to_region_id(self, scene: AssetId) -> RegionId {
        RegionId::new(scene, self.to_grid_coord())
    }

    #[must_use]
    pub const fn from_grid_coord(coord: [i32; 3]) -> Self {
        Self {
            x: coord[0],
            y: coord[1],
        }
    }

    /// Maps a signed global cell to `(chunk, [local_x, local_y])` via Euclidean division.
    ///
    /// Negative cells map to negative chunks with non-negative local indices in `0..chunk_size`
    /// (for example, cell `-1` with width `16` maps to chunk `-1`, local `15`).
    #[must_use]
    pub fn from_cell(
        cell_x: i32,
        cell_y: i32,
        chunk_width: u32,
        chunk_height: u32,
    ) -> Option<(Self, [u32; 2])> {
        if chunk_width == 0 || chunk_height == 0 {
            return None;
        }
        let width = i64::from(chunk_width);
        let height = i64::from(chunk_height);
        let cx = i32::try_from(i64::from(cell_x).div_euclid(width)).ok()?;
        let cy = i32::try_from(i64::from(cell_y).div_euclid(height)).ok()?;
        let lx = i64::from(cell_x).rem_euclid(width) as u32;
        let ly = i64::from(cell_y).rem_euclid(height) as u32;
        Some((Self { x: cx, y: cy }, [lx, ly]))
    }

    /// Maps an absolute 2D world coordinate to its owning chunk using floored Euclidean division.
    #[must_use]
    pub fn from_world_pos(world_x: f64, world_y: f64, chunk_world_size: f64) -> Option<Self> {
        if !world_x.is_finite()
            || !world_y.is_finite()
            || !chunk_world_size.is_finite()
            || chunk_world_size <= 0.0
        {
            return None;
        }
        let fx = (world_x / chunk_world_size).floor();
        let fy = (world_y / chunk_world_size).floor();
        let bounds = f64::from(i32::MIN)..=f64::from(i32::MAX);
        if !bounds.contains(&fx) || !bounds.contains(&fy) {
            return None;
        }
        Some(Self {
            x: fx as i32,
            y: fy as i32,
        })
    }

    /// Returns the signed global cell origin `(min_cell_x, min_cell_y)` for this chunk.
    #[must_use]
    pub fn cell_origin(self, chunk_width: u32, chunk_height: u32) -> Option<[i32; 2]> {
        if chunk_width == 0 || chunk_height == 0 {
            return None;
        }
        let origin_x = i32::try_from(i64::from(self.x) * i64::from(chunk_width)).ok()?;
        let origin_y = i32::try_from(i64::from(self.y) * i64::from(chunk_height)).ok()?;
        Some([origin_x, origin_y])
    }

    /// Returns absolute `(min, max)` world bounds for this chunk.
    #[must_use]
    pub fn world_bounds(self, chunk_world_size: f64) -> Option<([f64; 2], [f64; 2])> {
        if !chunk_world_size.is_finite() || chunk_world_size <= 0.0 {
            return None;
        }
        let min_x = f64::from(self.x) * chunk_world_size;
        let min_y = f64::from(self.y) * chunk_world_size;
        let max_x = min_x + chunk_world_size;
        let max_y = min_y + chunk_world_size;
        if ![min_x, min_y, max_x, max_y].into_iter().all(f64::is_finite) {
            return None;
        }
        Some(([min_x, min_y], [max_x, max_y]))
    }

    /// Returns the ordered sequence of distinct chunks intersected by the 2D segment `start..=end`.
    #[must_use]
    pub fn crossed_chunks_along(
        start: [f64; 2],
        end: [f64; 2],
        chunk_world_size: f64,
    ) -> Option<Vec<Self>> {
        let first = Self::from_world_pos(start[0], start[1], chunk_world_size)?;
        let last = Self::from_world_pos(end[0], end[1], chunk_world_size)?;
        if first == last {
            return Some(vec![first]);
        }
        let span_x = (i64::from(last.x) - i64::from(first.x)).abs();
        let span_y = (i64::from(last.y) - i64::from(first.y)).abs();
        if span_x + span_y > MAX_CROSSED_CHUNKS {
            return None;
        }
        let mut breaks = vec![0.0_f64, 1.0_f64];
        let dx = end[0] - start[0];
        let dy = end[1] - start[1];
        if !dx.is_finite() || !dy.is_finite() {
            return None;
        }
        if dx != 0.0 {
            let lo = i64::from(first.x.min(last.x)) + 1;
            let hi = i64::from(first.x.max(last.x));
            for line in lo..=hi {
                let t = (line as f64 * chunk_world_size - start[0]) / dx;
                if t > 0.0 && t < 1.0 {
                    breaks.push(t);
                }
            }
        }
        if dy != 0.0 {
            let lo = i64::from(first.y.min(last.y)) + 1;
            let hi = i64::from(first.y.max(last.y));
            for line in lo..=hi {
                let t = (line as f64 * chunk_world_size - start[1]) / dy;
                if t > 0.0 && t < 1.0 {
                    breaks.push(t);
                }
            }
        }
        breaks.sort_by(f64::total_cmp);
        let mut visited = vec![first];
        for pair in breaks.windows(2) {
            let mid = pair[0].midpoint(pair[1]);
            let x = start[0] + dx * mid;
            let y = start[1] + dy * mid;
            let chunk = Self::from_world_pos(x, y, chunk_world_size)?;
            if visited.last() != Some(&chunk) {
                visited.push(chunk);
            }
        }
        if visited.last() != Some(&last) {
            visited.push(last);
        }
        Some(visited)
    }
}

/// Double-precision absolute 3D world point that derives both `SchemaValue` and `serde`.
#[derive(Clone, Copy, Debug, Default, PartialEq, nara_reflect::SchemaValue)]
#[schema(crate = "nara_reflect")]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct WorldPoint3d {
    pub x: f64,
    pub y: f64,
    pub z: f64,
}

impl WorldPoint3d {
    #[must_use]
    pub const fn new(x: f64, y: f64, z: f64) -> Self {
        Self { x, y, z }
    }

    #[must_use]
    pub const fn from_array(coords: [f64; 3]) -> Self {
        Self {
            x: coords[0],
            y: coords[1],
            z: coords[2],
        }
    }

    #[must_use]
    pub const fn to_array(self) -> [f64; 3] {
        [self.x, self.y, self.z]
    }

    #[must_use]
    pub fn is_finite(self) -> bool {
        self.x.is_finite() && self.y.is_finite() && self.z.is_finite()
    }
}

impl From<[f64; 3]> for WorldPoint3d {
    fn from(coords: [f64; 3]) -> Self {
        Self::from_array(coords)
    }
}

impl From<WorldPoint3d> for [f64; 3] {
    fn from(point: WorldPoint3d) -> Self {
        point.to_array()
    }
}

/// Extracts `(local_origin_transform, is_origin_exempt)` for `entity`, walking the live parent
/// chain when [`ChildOf`] is present so parent-local transforms are never persisted as world poses.
pub(crate) fn extract_local_origin_pose(
    world: &World,
    entity: Entity,
) -> Option<(Transform, bool)> {
    let mut path = Vec::new();
    if !hierarchy_into(world, entity, &mut path) {
        return None;
    }
    let exempt = path
        .iter()
        .any(|&node| world.get::<OriginExempt>(node).is_some());
    if path.len() == 1 {
        if let Some(transform) = world.get::<Transform>(entity).copied() {
            return Some((transform, exempt));
        }
        let affine = world.get::<GlobalTransform>(entity)?.affine();
        return Some((affine_to_transform(affine), exempt));
    }

    let has_any_local = path
        .iter()
        .any(|&node| world.get::<Transform>(node).is_some());
    let affine = if has_any_local {
        path.iter().rev().fold(Affine3A::IDENTITY, |parent, &node| {
            world.get::<Transform>(node).map_or(parent, |local| {
                world.get::<SpatialAffineOverride>(node).map_or_else(
                    || parent * local.affine(),
                    |exact| (parent.as_daffine3() * exact.0).as_affine3a(),
                )
            })
        })
    } else {
        world.get::<GlobalTransform>(entity)?.affine()
    };
    Some((affine_to_transform(affine), exempt))
}

fn affine_to_transform(affine: Affine3A) -> Transform {
    if let Some(transform) = Transform::try_from_affine(affine) {
        return transform;
    }
    let (scale, rotation, translation) = affine.to_scale_rotation_translation();
    Transform {
        translation,
        rotation,
        scale,
    }
}

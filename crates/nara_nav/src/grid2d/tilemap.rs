use glam::Vec2;
use nara_asset::tilemap::{TileRect, TilemapConsumer, TilemapMutationLog};

use super::{GridCell, GridNav2d, GridNavError};

impl GridNav2d {
    /// Apply one map's pending edits to its dedicated local navigation grid.
    /// The grid origin must lie on a tile boundary. Keep the same radius for
    /// incremental updates. Use [Self::rebuild_tilemap] for a new grid or radius.
    pub fn update_tilemap_region(
        &mut self,
        log: &TilemapMutationLog,
        agent_radius: f32,
    ) -> Result<usize, GridNavError> {
        patch_tilemap(self, log, agent_radius, false)
    }

    /// Rebuilds the grid from the map's current tiles and consumes pending navigation edits.
    pub fn rebuild_tilemap(
        &mut self,
        log: &TilemapMutationLog,
        agent_radius: f32,
    ) -> Result<usize, GridNavError> {
        patch_tilemap(self, log, agent_radius, true)
    }
}

fn patch_tilemap(
    grid: &mut GridNav2d,
    log: &TilemapMutationLog,
    agent_radius: f32,
    rebuild: bool,
) -> Result<usize, GridNavError> {
    if !agent_radius.is_finite() || agent_radius < 0.0 {
        return Err(GridNavError::InvalidAgentRadius);
    }
    let mut state = log.snapshot();
    let size = grid.cell_size();
    let origin = grid.origin() / size;
    let rounded = origin.round();
    if state.tile_size() != Vec2::splat(size)
        || !origin.abs_diff_eq(rounded, 1e-4)
        || rounded.min_element() < i32::MIN as f32
        || rounded.max_element() >= i32::MAX as f32
    {
        return Err(GridNavError::InvalidTilemapGrid);
    }
    let (ox, oy) = (rounded.x as i32, rounded.y as i32);
    let bounds = TileRect {
        min: (ox, oy),
        max: (
            ox.checked_add(grid.width() as i32 - 1)
                .ok_or(GridNavError::InvalidTilemapGrid)?,
            oy.checked_add(grid.height() as i32 - 1)
                .ok_or(GridNavError::InvalidTilemapGrid)?,
        ),
    };
    let radius = f64::from(agent_radius) / f64::from(size);
    // Distance from a candidate cell center to the nearest edge of a solid square.
    let margin = (radius - 0.5).ceil().max(0.0) as i32;
    let region = if rebuild {
        bounds
    } else if let Some(dirty) = state.pending(TilemapConsumer::Nav) {
        dirty.expanded(margin)
    } else {
        return Ok(0);
    };
    let mut scanned = 0;
    for y in region.min.1.max(oy)..=region.max.1.min(bounds.max.1) {
        for x in region.min.0.max(ox)..=region.max.0.min(bounds.max.0) {
            let near = TileRect::cell(x, y).expanded(margin);
            let blocked = (near.min.1.max(oy)..=near.max.1.min(bounds.max.1)).any(|sy| {
                (near.min.0.max(ox)..=near.max.0.min(bounds.max.0)).any(|sx| {
                    let dx = (f64::from(x.abs_diff(sx)) - 0.5).max(0.0);
                    let dy = (f64::from(y.abs_diff(sy)) - 0.5).max(0.0);
                    ((sx, sy) == (x, y) || dx * dx + dy * dy < radius * radius)
                        && state.solid((sx, sy))
                })
            });
            grid.set_blocked(GridCell::new((x - ox) as u32, (y - oy) as u32), blocked);
            scanned += 1;
        }
    }
    state.commit(TilemapConsumer::Nav, scanned);
    Ok(scanned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara_asset::tilemap::TileDefinition;

    #[test]
    fn invalid_tilemap_updates_leave_the_edits_pending() {
        let log = TilemapMutationLog::new(Vec2::ONE);
        log.record(
            (0, 0),
            TileDefinition {
                solid: true,
                ..Default::default()
            },
        );
        let mut mismatched = GridNav2d::new(1, 1, 2.0, Vec2::ZERO).unwrap();
        assert!(matches!(
            mismatched.update_tilemap_region(&log, 0.0),
            Err(GridNavError::InvalidTilemapGrid)
        ));
        let mut grid = GridNav2d::new(1, 1, 1.0, Vec2::ZERO).unwrap();
        assert!(matches!(
            grid.update_tilemap_region(&log, f32::NAN),
            Err(GridNavError::InvalidAgentRadius)
        ));
        assert_eq!(grid.revision(), 0);
        assert_eq!(grid.update_tilemap_region(&log, 0.0).unwrap(), 1);
        assert!(!grid.is_walkable(GridCell::new(0, 0), 1));
    }

    #[test]
    fn opening_wall_patches_only_the_door_and_its_clearance_margin() {
        let log = TilemapMutationLog::new(Vec2::ONE);
        for y in 0..64 {
            log.record(
                (32, y),
                TileDefinition {
                    solid: true,
                    ..Default::default()
                },
            );
        }
        let mut grid = GridNav2d::new(64, 64, 1., Vec2::ZERO).unwrap();
        let path = |grid: &GridNav2d| {
            grid.find_path_astar(
                GridCell::new(29, 32),
                GridCell::new(35, 32),
                Default::default(),
            )
        };
        grid.update_tilemap_region(&log, 0.4).unwrap();
        assert!(path(&grid).is_none());
        log.record((32, 32), TileDefinition::default());
        assert_eq!(grid.update_tilemap_region(&log, 0.4).unwrap(), 1);
        assert!(path(&grid).unwrap().cells.contains(&GridCell::new(32, 32)));
        let r = log.revisions();
        assert_eq!(r.nav_rev, r.edit_revision);
        assert_eq!(r.nav.last_dirty_bounds, Some(TileRect::cell(32, 32)));
        assert_eq!(r.nav.last_scanned_cells, 1);
        assert_eq!(grid.update_tilemap_region(&log, 0.4).unwrap(), 0);
        grid.rebuild_tilemap(&log, 0.6).unwrap();
        assert!(path(&grid).is_none());
        log.record((32, 31), TileDefinition::default());
        log.record((32, 33), TileDefinition::default());
        assert_eq!(grid.update_tilemap_region(&log, 0.6).unwrap(), 15);
        assert!(path(&grid).is_some());
    }
}

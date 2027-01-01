use std::{collections::BTreeMap, ops::Range};

use nara_core::AssetId;

use super::{RegionId, distance_to_box2};
use crate::spatial::{WorldPartitionBounds3d, WorldPartitionCell, WorldPartitionGrid};

type Coordinates<T> = BTreeMap<i32, T>;
type RegularCells = Coordinates<Coordinates<Coordinates<Vec<usize>>>>;
type BoundedCell = (WorldPartitionBounds3d, usize);

#[derive(Default)]
pub(super) struct PartitionIndex {
    cell_size: f32,
    cells: Vec<WorldPartitionCell>,
    regular: RegularCells,
    explicit: Vec<BoundedCell>,
    explicit_root: Option<BoundsNode>,
    owners: BTreeMap<AssetId, [i32; 3]>,
    scene_coords: BTreeMap<AssetId, [i32; 3]>,
    pub(super) scene_rows: BTreeMap<AssetId, usize>,
    pub(super) proxy_children: BTreeMap<AssetId, Vec<AssetId>>,
}

impl PartitionIndex {
    pub(super) fn update(
        &mut self,
        grid: &WorldPartitionGrid,
        #[cfg(test)] cell_comparisons: &mut usize,
    ) -> bool {
        // The index depends on cell geometry and the demand metadata stored on each cell.
        if self.cell_size.to_bits() == grid.cell_size.to_bits()
            && self.cells.len() == grid.cells.len()
            && self.cells.iter().zip(&grid.cells).all(|(indexed, live)| {
                #[cfg(test)]
                {
                    *cell_comparisons += 1;
                }
                indexed == live
            })
        {
            return false;
        }
        let mut next = Self::new(grid);
        // The first deterministic coordinate is the persistent scene owner for this world.
        // Geometry edits, including temporarily removing every cell, only change demand.
        next.owners = std::mem::take(&mut self.owners);
        for (&scene, coord) in &mut next.scene_coords {
            *coord = *next.owners.entry(scene).or_insert(*coord);
        }
        *self = next;
        true
    }

    fn new(grid: &WorldPartitionGrid) -> Self {
        let mut index = Self {
            cell_size: grid.cell_size,
            cells: grid.cells.clone(),
            ..Self::default()
        };
        let mut proxies = BTreeMap::new();
        for (row, cell) in grid.cells.iter().enumerate() {
            if let Some(proxy) = cell.hlod_scene.filter(|id| *id != cell.scene) {
                proxies.insert(cell.scene, proxy);
            } else {
                proxies.remove(&cell.scene);
            }
            for scene in std::iter::once(cell.scene).chain(cell.hlod_scene) {
                let coord = index.scene_coords.entry(scene).or_insert(cell.coord);
                if cell.coord <= *coord {
                    *coord = cell.coord;
                    index.scene_rows.insert(scene, row);
                }
            }
            if let Some(bounds) = cell.bounds {
                index.explicit.push((bounds, row));
            } else {
                let [x, y, z] = cell.coord;
                index
                    .regular
                    .entry(x)
                    .or_default()
                    .entry(y)
                    .or_default()
                    .entry(z)
                    .or_default()
                    .push(row);
            }
        }
        for (child, proxy) in proxies {
            index.proxy_children.entry(proxy).or_default().push(child);
        }
        if !index.explicit.is_empty() {
            index.explicit_root = Some(BoundsNode::build(&mut index.explicit, 0));
        }
        index
    }

    pub(super) fn geometry(&self) -> (f32, &[WorldPartitionCell]) {
        (self.cell_size, &self.cells)
    }

    pub(super) fn coord_of(&self, scene: AssetId) -> Option<[i32; 3]> {
        self.scene_coords.get(&scene).copied()
    }

    // Multiple spatial cells can point at the same scene. Use a stable owner even if
    // the grid is reordered or the camera moves between those cells.
    pub(super) fn owner(&self, scene: AssetId) -> RegionId {
        RegionId::new(scene, self.owners.get(&scene).copied().unwrap_or_default())
    }

    pub(super) fn region_at(&self, pos: [f64; 3]) -> Option<RegionId> {
        if !pos.into_iter().all(f64::is_finite) {
            return None;
        }
        let size = f64::from(self.cell_size);
        let mut best = None;
        let mut consider = |row: usize, _: f64| {
            let cell = &self.cells[row];
            let rank = (
                cell.priority,
                cell.bounds.is_some(),
                std::cmp::Reverse(self.owner(cell.scene)),
            );
            best = best.max(Some(rank));
        };
        if size.is_finite() && size > 0.0 {
            let coords = pos.map(|v| (v / size).floor());
            let [x, y, z] = coords.map(|v| v as i32);
            if coords == [x, y, z].map(f64::from)
                && let Some(rows) = self
                    .regular
                    .get(&x)
                    .and_then(|ys| ys.get(&y))
                    .and_then(|zs| zs.get(&z))
            {
                for &row in rows {
                    consider(row, 0.0);
                }
            }
        }
        if let Some(root) = &self.explicit_root {
            root.visit(
                &self.explicit,
                pos,
                0.0,
                #[cfg(test)]
                &mut 0,
                &mut consider,
            );
        }
        best.map(|(_, _, std::cmp::Reverse(region))| region)
    }

    pub(super) fn visit_in_radius(
        &self,
        position: [f64; 3],
        radius: f64,
        #[cfg(test)] visited_cells: &mut usize,
        mut visit: impl FnMut(usize, f64),
    ) {
        let size = f64::from(self.cell_size);
        // The distance test uses rounded differences and closed bounds. Pad the coordinate window
        // for rounding at large absolute positions and include the cube touching the lower face.
        let range = position.map(|point| {
            let padding = point.abs().max(radius) * (4.0 * f64::EPSILON);
            let min = (((point - radius - padding) / size).floor() - 1.0) as i32;
            let max = (((point + radius + padding) / size).floor() + 1.0) as i32;
            min..=max
        });
        let radius2 = radius * radius;
        for (&x, ys) in self.regular.range(range[0].clone()) {
            for (&y, zs) in ys.range(range[1].clone()) {
                for (&z, rows) in zs.range(range[2].clone()) {
                    #[cfg(test)]
                    {
                        *visited_cells += rows.len();
                    }
                    let (min, max) = regular_bounds([x, y, z], size);
                    let distance2 = distance_to_box2(position, min, max);
                    if distance2 <= radius2 {
                        for &row in rows {
                            visit(row, distance2);
                        }
                    }
                }
            }
        }
        if let Some(root) = &self.explicit_root {
            root.visit(
                &self.explicit,
                position,
                radius2,
                #[cfg(test)]
                visited_cells,
                &mut visit,
            );
        }
    }
}

pub(super) fn regular_bounds(coord: [i32; 3], size: f64) -> ([f64; 3], [f64; 3]) {
    let min = coord.map(|coord| f64::from(coord) * size);
    (min, min.map(|origin| origin + size))
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct BoundsNode {
    min: [f64; 3],
    max: [f64; 3],
    contents: BoundsContents,
}

#[derive(Clone, Debug, PartialEq)]
enum BoundsContents {
    Leaf(Range<usize>),
    Branch(Box<[BoundsNode; 2]>),
}

impl BoundsNode {
    pub(super) fn build(cells: &mut [BoundedCell], start: usize) -> Self {
        const LEAF_SIZE: usize = 8;
        let mut min = [f64::INFINITY; 3];
        let mut max = [f64::NEG_INFINITY; 3];
        for &(bounds, _) in cells.iter() {
            let lo = bounds.min();
            let hi = bounds.max();
            for axis in 0..3 {
                min[axis] = min[axis].min(lo[axis]);
                max[axis] = max[axis].max(hi[axis]);
            }
        }
        let contents = if cells.len() <= LEAF_SIZE {
            BoundsContents::Leaf(start..start + cells.len())
        } else {
            let axis = (0..3)
                .max_by(|&a, &b| (max[a] - min[a]).total_cmp(&(max[b] - min[b])))
                .unwrap_or_default();
            let middle = cells.len() / 2;
            let center =
                |bounds: WorldPartitionBounds3d| bounds.min()[axis].midpoint(bounds.max()[axis]);
            cells
                .select_nth_unstable_by(middle, |&(a, _), &(b, _)| center(a).total_cmp(&center(b)));
            let (left, right) = cells.split_at_mut(middle);
            BoundsContents::Branch(Box::new([
                Self::build(left, start),
                Self::build(right, start + middle),
            ]))
        };
        Self { min, max, contents }
    }

    /// Short-circuit at the first accepted leaf. Callers check individual cell bounds.
    pub(super) fn any_overlapping_leaf(
        &self,
        min: [f64; 3],
        max: [f64; 3],
        visit: &mut impl FnMut(Range<usize>) -> bool,
    ) -> bool {
        if (0..3).any(|i| min[i] >= self.max[i] || self.min[i] >= max[i]) {
            return false;
        }
        match &self.contents {
            BoundsContents::Leaf(rows) => visit(rows.clone()),
            BoundsContents::Branch(children) => children
                .iter()
                .any(|child| child.any_overlapping_leaf(min, max, visit)),
        }
    }

    fn visit(
        &self,
        cells: &[BoundedCell],
        position: [f64; 3],
        radius2: f64,
        #[cfg(test)] visited_cells: &mut usize,
        visit: &mut impl FnMut(usize, f64),
    ) {
        if distance_to_box2(position, self.min, self.max) > radius2 {
            return;
        }
        match &self.contents {
            BoundsContents::Leaf(rows) => {
                #[cfg(test)]
                {
                    *visited_cells += rows.len();
                }
                for &(bounds, row) in &cells[rows.clone()] {
                    let distance2 = distance_to_box2(position, bounds.min(), bounds.max());
                    if distance2 <= radius2 {
                        visit(row, distance2);
                    }
                }
            }
            BoundsContents::Branch(children) => {
                for child in children.iter() {
                    child.visit(
                        cells,
                        position,
                        radius2,
                        #[cfg(test)]
                        visited_cells,
                        visit,
                    );
                }
            }
        }
    }
}

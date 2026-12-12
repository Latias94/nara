use std::{
    collections::{BTreeMap, HashMap},
    ops::Range,
};

use nara_core::AssetId;

use super::distance_to_box2;
use crate::spatial::{WorldPartitionBounds3d, WorldPartitionCell, WorldPartitionGrid};

type Coordinates<T> = BTreeMap<i32, T>;
type RegularCells = Coordinates<Coordinates<Coordinates<Vec<usize>>>>;
type BoundedCell = (WorldPartitionBounds3d, usize);

#[derive(Default)]
pub(super) struct PartitionIndex {
    regular: RegularCells,
    explicit: Vec<BoundedCell>,
    explicit_root: Option<BoundsNode>,
    by_scene: HashMap<AssetId, Vec<usize>>,
}

impl PartitionIndex {
    pub(super) fn new(grid: &WorldPartitionGrid) -> Self {
        let mut index = Self::default();
        if !grid.has_valid_distances() {
            return index;
        }
        for (row, cell) in grid.cells.iter().enumerate() {
            index.by_scene.entry(cell.scene).or_default().push(row);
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
        if !index.explicit.is_empty() {
            index.explicit_root = Some(BoundsNode::build(&mut index.explicit, 0));
        }
        index
    }

    pub(super) fn scene_cells(&self, scene: AssetId) -> &[usize] {
        self.by_scene.get(&scene).map_or(&[], Vec::as_slice)
    }

    pub(super) fn visit_in_radius(
        &self,
        position: [f64; 3],
        radius: f64,
        size: f64,
        mut visit: impl FnMut(usize, f64),
    ) {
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
            root.visit(&self.explicit, position, radius2, &mut visit);
        }
    }
}

pub(super) fn cell_bounds(cell: &WorldPartitionCell, size: f64) -> ([f64; 3], [f64; 3]) {
    cell.bounds.map_or_else(
        || regular_bounds(cell.coord, size),
        |bounds| (bounds.min(), bounds.max()),
    )
}

fn regular_bounds(coord: [i32; 3], size: f64) -> ([f64; 3], [f64; 3]) {
    let min = coord.map(|coord| f64::from(coord) * size);
    (min, min.map(|origin| origin + size))
}

struct BoundsNode {
    min: [f64; 3],
    max: [f64; 3],
    contents: BoundsContents,
}

enum BoundsContents {
    Leaf(Range<usize>),
    Branch(Box<[BoundsNode; 2]>),
}

impl BoundsNode {
    fn build(cells: &mut [BoundedCell], start: usize) -> Self {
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
                .expect("three axes");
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

    fn visit(
        &self,
        cells: &[BoundedCell],
        position: [f64; 3],
        radius2: f64,
        visit: &mut impl FnMut(usize, f64),
    ) {
        if distance_to_box2(position, self.min, self.max) > radius2 {
            return;
        }
        match &self.contents {
            BoundsContents::Leaf(rows) => {
                for &(bounds, row) in &cells[rows.clone()] {
                    let distance2 = distance_to_box2(position, bounds.min(), bounds.max());
                    if distance2 <= radius2 {
                        visit(row, distance2);
                    }
                }
            }
            BoundsContents::Branch(children) => {
                for child in children.iter() {
                    child.visit(cells, position, radius2, visit);
                }
            }
        }
    }
}

use std::collections::{BTreeMap, VecDeque};

use nara_asset::model::MeshAsset;
use nara_core::Vec3;

pub(super) type Cell = [u8; 3];

pub(super) struct Grid {
    origin: Vec3,
    step: f64,
    dimensions: [usize; 3],
    occupancy: Vec<u8>,
}

impl Grid {
    pub(super) fn rasterize(mesh: &MeshAsset, resolution: u32) -> Option<Self> {
        let indices: Vec<_> = mesh.indices().iter().collect();
        let triangles: Vec<_> = indices
            .as_chunks::<3>()
            .0
            .iter()
            .copied()
            .filter(|face| {
                let [a, b, c] = face.map(|i| mesh.positions()[i as usize].as_dvec3());
                (b - a).cross(c - a).length_squared() > 0.0
            })
            .collect();
        let first = mesh.positions()[triangles.first()?[0] as usize];
        let (min, max) = triangles
            .iter()
            .flatten()
            .fold((first, first), |(min, max), &i| {
                let point = mesh.positions()[i as usize];
                (min.min(point), max.max(point))
            });
        let extent = max.as_dvec3() - min.as_dvec3();
        let step = extent.max_element() / f64::from(resolution);
        let dimensions = extent
            .to_array()
            .map(|width| ((width / step).ceil() as usize).clamp(1, resolution as usize) + 2);
        let mut grid = Self {
            origin: min,
            step,
            dimensions,
            occupancy: vec![0; dimensions.into_iter().product()],
        };
        for face in &triangles {
            let points = face.map(|index| {
                ((mesh.positions()[index as usize].as_dvec3() - min.as_dvec3()) / step).as_vec3()
                    + Vec3::ONE
            });
            grid.mark_triangle(points);
        }
        if is_closed(&triangles, mesh.positions()) {
            grid.fill_interior();
        }
        Some(grid)
    }

    fn mark_triangle(&mut self, points: [Vec3; 3]) {
        let [a, b, c] = points;
        let low = (a.min(b).min(c) - Vec3::splat(1e-4)).floor();
        let high = (a.max(b).max(c) + Vec3::splat(1e-4)).floor();
        let ranges: [_; 3] = std::array::from_fn(|axis| {
            let end = self.dimensions[axis] - 2;
            (low[axis] as usize).clamp(1, end)..=(high[axis] as usize).clamp(1, end)
        });
        let [x, y, z] = ranges;
        let edges = [b - a, c - b, a - c];
        // SAT against the triangle normal and the nine crossed edge axes. The three box
        // axes are represented by the triangle's voxel bounds above.
        let axes = [edges[0].cross(edges[1])]
            .into_iter()
            .chain(edges.into_iter().flat_map(|edge| {
                [
                    edge.cross(Vec3::X),
                    edge.cross(Vec3::Y),
                    edge.cross(Vec3::Z),
                ]
            }));
        let projections: Vec<_> = axes
            .filter_map(|axis| {
                let axis = axis.try_normalize()?;
                let values = points.map(|point| axis.dot(point));
                let radius = 0.5 * axis.abs().element_sum() + 1e-4;
                Some((
                    axis,
                    values.into_iter().reduce(f32::min)? - radius,
                    values.into_iter().reduce(f32::max)? + radius,
                ))
            })
            .collect();
        for z in z {
            for y in y.clone() {
                for x in x.clone() {
                    let index = self.index([x, y, z]);
                    if self.occupancy[index] != 0 {
                        continue;
                    }
                    let center = Vec3::new(x as f32, y as f32, z as f32) + Vec3::splat(0.5);
                    if projections.iter().all(|&(axis, min, max)| {
                        let value = axis.dot(center);
                        value >= min && value <= max
                    }) {
                        self.occupancy[index] = 1;
                    }
                }
            }
        }
    }

    fn fill_interior(&mut self) {
        self.occupancy[0] = 2;
        let mut queue = VecDeque::from([[0; 3]]);
        while let Some(point) = queue.pop_front() {
            for axis in 0..3 {
                for delta in [-1, 1] {
                    let next = point[axis] as isize + delta;
                    if next < 0 || next >= self.dimensions[axis] as isize {
                        continue;
                    }
                    let mut neighbor = point;
                    neighbor[axis] = next as usize;
                    let index = self.index(neighbor);
                    if self.occupancy[index] == 0 {
                        self.occupancy[index] = 2;
                        queue.push_back(neighbor);
                    }
                }
            }
        }
        for voxel in &mut self.occupancy {
            *voxel = u8::from(*voxel != 2);
        }
    }

    fn index(&self, [x, y, z]: [usize; 3]) -> usize {
        (z * self.dimensions[1] + y) * self.dimensions[0] + x
    }

    pub(super) fn cells(&self) -> Vec<Cell> {
        let [width, height, _] = self.dimensions;
        self.occupancy
            .iter()
            .enumerate()
            .filter(|&(_, &occupied)| occupied == 1)
            .map(|(i, _)| {
                [
                    (i % width) as u8,
                    ((i / width) % height) as u8,
                    (i / (width * height)) as u8,
                ]
            })
            .collect()
    }

    pub(super) fn world(&self, point: Vec3) -> Vec3 {
        (self.origin.as_dvec3() + (point - Vec3::ONE).as_dvec3() * self.step).as_vec3()
    }
}

fn is_closed(triangles: &[[u32; 3]], positions: &[Vec3]) -> bool {
    let key = |index: u32| {
        positions[index as usize].to_array().map(
            |value| {
                if value == 0.0 { 0 } else { value.to_bits() }
            },
        )
    };
    let mut edges = BTreeMap::new();
    for face in triangles {
        let [a, b, c] = face.map(key);
        for [start, end] in [[a, b], [b, c], [c, a]] {
            *edges
                .entry((start.min(end), start.max(end)))
                .or_insert(0usize) += 1;
        }
    }
    edges.values().all(|&count| count == 2)
}

pub(super) fn hull_points(cells: &[Cell]) -> Vec<Vec3> {
    // Filling gaps in the hull is implicit. Only the two ends of each voxel column
    // can contribute corners to the convex hull of the whole occupancy grid.
    let mut columns = BTreeMap::<(u8, u8), (u8, u8)>::new();
    for &[x, y, z] in cells {
        let (min, max) = columns.entry((x, y)).or_insert((z, z));
        *min = (*min).min(z);
        *max = (*max).max(z);
    }
    let mut corners = Vec::new();
    for ((x, y), (min, max)) in columns {
        for dx in 0..=1 {
            for dy in 0..=1 {
                corners.extend([[x + dx, y + dy, min], [x + dx, y + dy, max + 1]]);
            }
        }
    }
    corners.sort_unstable();
    corners.dedup();
    corners
        .into_iter()
        .map(|corner| Vec3::from_array(corner.map(f32::from)))
        .collect()
}

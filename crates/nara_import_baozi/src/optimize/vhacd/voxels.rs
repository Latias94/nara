use std::collections::{BTreeMap, HashMap};

use nara_core::Vec3;

pub(super) type Cell = [u8; 3];

pub(super) struct Grid {
    origin: Vec3,
    step: f64,
    dimensions: [usize; 3],
    occupancy: Vec<u8>,
}

impl Grid {
    pub(super) fn rasterize(triangles: &[[Vec3; 3]], resolution: u32) -> Option<Self> {
        let first = triangles.first()?[0];
        let (min, max) = triangles
            .iter()
            .flatten()
            .fold((first, first), |(min, max), &point| {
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
        let closed = closed_faces(triangles);
        let mut crossings = vec![false; grid.occupancy.len()];
        for (face, closed) in triangles.iter().zip(closed) {
            let [a, b, c] = face.map(Vec3::as_dvec3);
            let normal = (b - a).cross(c - a).normalize().as_vec3();
            let points =
                face.map(|point| (point.as_dvec3() - min.as_dvec3()) / step + Vec3::ONE.as_dvec3());
            grid.mark_triangle(points.map(|point| point.as_vec3()), normal);
            if closed {
                grid.mark_crossings(points.map(|point| point.to_array()), &mut crossings);
            }
        }
        grid.fill_interior(&crossings);
        Some(grid)
    }

    fn mark_triangle(&mut self, points: [Vec3; 3], normal: Vec3) {
        let [a, b, c] = points;
        let low = (a.min(b).min(c) - Vec3::splat(1e-4)).floor();
        let high = (a.max(b).max(c) + Vec3::splat(1e-4)).floor();
        let ranges: [_; 3] = std::array::from_fn(|axis| {
            let end = self.dimensions[axis] - 2;
            (low[axis] as usize).clamp(1, end)..=(high[axis] as usize).clamp(1, end)
        });
        let edges = [b - a, c - b, a - c];
        // SAT against the triangle normal and the nine crossed edge axes. The three box
        // axes are represented by the triangle's voxel bounds above.
        let axes = [normal]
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
        let Some(&(normal, plane_min, plane_max)) = projections.first() else {
            return;
        };
        // Scan columns in the dominant projection. The plane slab limits the depth to a
        // handful of voxels per column even for a triangle with a large diagonal AABB.
        let depth = (0..3)
            .max_by(|&a, &b| normal[a].abs().total_cmp(&normal[b].abs()))
            .expect("three projection axes");
        let u = (depth + 1) % 3;
        let v = (depth + 2) % 3;
        for j in ranges[v].clone() {
            for i in ranges[u].clone() {
                let base = normal[u] * (i as f32 + 0.5) + normal[v] * (j as f32 + 0.5);
                let near = (plane_min - base) / normal[depth] - 0.5;
                let far = (plane_max - base) / normal[depth] - 0.5;
                let first =
                    ((near.min(far) - 1e-4).ceil() as isize).max(*ranges[depth].start() as isize);
                let last =
                    ((near.max(far) + 1e-4).floor() as isize).min(*ranges[depth].end() as isize);
                for k in first..=last {
                    let mut cell = [0; 3];
                    cell[u] = i;
                    cell[v] = j;
                    cell[depth] = k as usize;
                    let index = self.index(cell);
                    if self.occupancy[index] != 0 {
                        continue;
                    }
                    let center =
                        Vec3::from_array(cell.map(|value| value as f32)) + Vec3::splat(0.5);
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

    fn mark_crossings(&self, mut points: [[f64; 3]; 3], crossings: &mut [bool]) {
        // +X parity rays through voxel centers. A half-open projected edge rule counts a
        // shared edge once, independent of the original triangle's winding or material.
        let [a, b, c] = points;
        let area = projected_edge(a, b, c[1], c[2]);
        if area == 0.0 {
            return;
        }
        if area < 0.0 {
            points.swap(1, 2);
        }
        let [a, b, c] = points;
        let edges = [(b, c), (c, a), (a, b)];
        let inclusive =
            edges.map(|(start, end)| end[2] > start[2] || end[2] == start[2] && end[1] < start[1]);
        let range = |axis: usize| {
            let min = a[axis].min(b[axis]).min(c[axis]);
            let max = a[axis].max(b[axis]).max(c[axis]);
            ((min - 0.5).ceil() as usize)
                ..=((max - 0.5).floor() as usize).min(self.dimensions[axis] - 1)
        };
        for z in range(2) {
            for y in range(1) {
                let weights = edges
                    .map(|(start, end)| projected_edge(start, end, y as f64 + 0.5, z as f64 + 0.5));
                if weights
                    .into_iter()
                    .zip(inclusive)
                    .all(|(weight, inclusive)| weight > 0.0 || weight == 0.0 && inclusive)
                {
                    let x = (weights[0] * a[0] + weights[1] * b[0] + weights[2] * c[0])
                        / weights.iter().sum::<f64>();
                    let x = (x - 0.5).ceil() as usize;
                    if x < self.dimensions[0] {
                        // Toggle every cell center at or beyond this crossing in the row.
                        crossings[self.index([x, y, z])] ^= true;
                    }
                }
            }
        }
    }

    fn fill_interior(&mut self, crossings: &[bool]) {
        let width = self.dimensions[0];
        for (row, crossings) in self
            .occupancy
            .chunks_exact_mut(width)
            .zip(crossings.chunks_exact(width))
        {
            let mut start = None;
            for (index, &crossing) in crossings.iter().enumerate() {
                if crossing {
                    if let Some(begin) = start.take() {
                        row[begin..index].fill(1);
                    } else {
                        start = Some(index);
                    }
                }
            }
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
        (self.origin.as_dvec3() + (point.as_dvec3() - Vec3::ONE.as_dvec3()) * self.step).as_vec3()
    }

    pub(super) fn world_bounds(&self, points: &[Vec3]) -> [Vec3; 2] {
        let (min, max) = points.iter().fold(
            (Vec3::splat(f32::INFINITY), Vec3::splat(f32::NEG_INFINITY)),
            |(min, max), &point| (min.min(point), max.max(point)),
        );
        let bounds: [(f32, f32); 3] = std::array::from_fn(|axis| {
            let origin = f64::from(self.origin[axis]);
            let lower = outward_round(origin, (f64::from(min[axis]) - 1.0) * self.step).0;
            let upper = outward_round(origin, (f64::from(max[axis]) - 1.0) * self.step).1;
            (lower, upper)
        });
        [
            Vec3::from_array(bounds.map(|(lower, _)| lower)),
            Vec3::from_array(bounds.map(|(_, upper)| upper)),
        ]
    }
}

fn projected_edge(a: [f64; 3], b: [f64; 3], y: f64, z: f64) -> f64 {
    (a[1] - y) * (b[2] - z) - (a[2] - z) * (b[1] - y)
}

fn outward_round(origin: f64, offset: f64) -> (f32, f32) {
    let sum = origin + offset;
    // Recover the low bits of the addition even if the offset is smaller than an f64 ULP.
    let term = sum - origin;
    let error = (origin - (sum - term)) + (offset - term);
    let rounded = sum as f32;
    let residual = (sum - f64::from(rounded)) + error;
    let lower = if residual < 0.0 {
        rounded.next_down()
    } else {
        rounded
    };
    let upper = if residual > 0.0 {
        rounded.next_up()
    } else {
        rounded
    };
    (lower, upper)
}

fn closed_faces(triangles: &[[Vec3; 3]]) -> Vec<bool> {
    // Weld solely by geometric position for collision, including material and UV seams.
    // Classify edge-connected components independently so an open card cannot turn a
    // neighboring watertight mesh into an empty shell.
    let mut vertices = HashMap::<_, usize>::new();
    let mut edges = HashMap::<_, (usize, usize)>::new();
    let mut parents: Vec<_> = (0..triangles.len()).collect();
    for (face_id, face) in triangles.iter().enumerate() {
        let [a, b, c] = face.map(|point| {
            let key = point.to_array().map(|value| (value + 0.0).to_bits());
            let next = vertices.len();
            *vertices.entry(key).or_insert(next)
        });
        for (start, end) in [(a, b), (b, c), (c, a)] {
            let (first, count) = edges
                .entry((start.min(end), start.max(end)))
                .or_insert((face_id, 0));
            if *count != 0 {
                let a = component_root(&mut parents, *first);
                let b = component_root(&mut parents, face_id);
                parents[a.max(b)] = a.min(b);
            }
            *count += 1;
        }
    }
    let mut open = vec![false; triangles.len()];
    for (first, count) in edges.into_values() {
        if count != 2 {
            open[component_root(&mut parents, first)] = true;
        }
    }
    (0..triangles.len())
        .map(|face| !open[component_root(&mut parents, face)])
        .collect()
}

fn component_root(parents: &mut [usize], mut index: usize) -> usize {
    while parents[index] != index {
        parents[index] = parents[parents[index]];
        index = parents[index];
    }
    index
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

#[cfg(test)]
#[path = "../../../tests/unit/vhacd_voxels.rs"]
mod tests;

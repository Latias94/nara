use std::collections::{BTreeMap, BTreeSet};

use nara_core::Vec2;
use rstar::{
    RTree, RTreeObject,
    primitives::{GeomWithData, Rectangle},
};

use super::{
    Contour, Edge, MAX_ROWS, NavBake2dError, NavBake2dInput, clearance::validate_boundaries,
};

const MAX_GRID_CELLS: usize = 4 * MAX_ROWS;
type Point = [usize; 2];
type Segment = (Point, Point);
type IndexedRect = GeomWithData<Rectangle<[f32; 2]>, usize>;

#[derive(Default)]
pub(super) struct Rings {
    pub(super) filled: Vec<Vec<Vec2>>,
    pub(super) cutouts: Vec<Vec<Vec2>>,
}

pub(super) fn check_size(width: usize, height: usize) -> Result<(), NavBake2dError> {
    if width == 0 || height == 0 {
        return Err(NavBake2dError::InvalidGrid);
    }
    if width.saturating_mul(height) > MAX_GRID_CELLS {
        return Err(NavBake2dError::TooLarge);
    }
    Ok(())
}

pub(super) fn extract(
    columns: &[f32],
    rows: &[f32],
    at: impl Fn(usize, usize) -> bool,
) -> Result<Rings, NavBake2dError> {
    let width = columns.len() - 1;
    let height = rows.len() - 1;
    let mut boundary = BTreeSet::<Segment>::new();
    for row in 0..height {
        for column in 0..width {
            if !at(column, row) {
                continue;
            }
            let lower_left = [column, row];
            let lower_right = [column + 1, row];
            let upper_left = [column, row + 1];
            let upper_right = [column + 1, row + 1];
            for (outside, edge) in [
                (row == 0 || !at(column, row - 1), (lower_left, lower_right)),
                (
                    column + 1 == width || !at(column + 1, row),
                    (lower_right, upper_right),
                ),
                (
                    row + 1 == height || !at(column, row + 1),
                    (upper_right, upper_left),
                ),
                (
                    column == 0 || !at(column - 1, row),
                    (upper_left, lower_left),
                ),
            ] {
                if outside {
                    boundary.insert(edge);
                }
            }
            if boundary.len() > MAX_GRID_CELLS {
                return Err(NavBake2dError::TooLarge);
            }
        }
    }
    let mut rings = Rings::default();
    let mut corners = 0;
    while let Some((start, mut end)) = boundary.pop_first() {
        let mut from = start;
        let mut path = vec![start];
        let mut seen = BTreeMap::from([(start, 0)]);
        loop {
            if let Some(&index) = seen.get(&end) {
                let loop_points = &path[index..];
                let (ring, counterclockwise) = make_ring(loop_points, columns, rows);
                corners += ring.len();
                if corners > MAX_ROWS {
                    return Err(NavBake2dError::TooLarge);
                }
                if counterclockwise {
                    rings.filled.push(ring);
                } else {
                    rings.cutouts.push(ring);
                }
                if end == start {
                    break;
                }
                for point in path.drain(index + 1..) {
                    seen.remove(&point);
                }
            } else {
                seen.insert(end, path.len());
                path.push(end);
            }
            let heading = direction(from, end);
            let next = boundary
                .range((end, [0, 0])..=(end, [usize::MAX; 2]))
                .max_by_key(|&&(_, to)| {
                    let turn = direction(end, to);
                    heading[0] * turn[1] - heading[1] * turn[0]
                })
                .copied()
                .expect("grid boundary has a continuation");
            boundary.remove(&next);
            (from, end) = next;
        }
    }
    Ok(rings)
}

fn direction(from: Point, to: Point) -> [isize; 2] {
    [
        to[0] as isize - from[0] as isize,
        to[1] as isize - from[1] as isize,
    ]
}

fn make_ring(points: &[Point], columns: &[f32], rows: &[f32]) -> (Vec<Vec2>, bool) {
    let mut vertices = Vec::new();
    let mut area = 0_i64;
    for (index, &point) in points.iter().enumerate() {
        let previous = points[(index + points.len() - 1) % points.len()];
        let next = points[(index + 1) % points.len()];
        area += point[0] as i64 * next[1] as i64 - point[1] as i64 * next[0] as i64;
        if direction(previous, point) != direction(point, next) {
            vertices.push(Vec2::new(columns[point[0]], rows[point[1]]));
        }
    }
    (vertices, area > 0)
}

pub(super) fn merge_rectangles(
    input: &mut NavBake2dInput,
    contours: &[Contour],
    edges: &RTree<Edge>,
) -> Result<Option<Vec<usize>>, NavBake2dError> {
    let rectangles: Vec<_> = input
        .holes
        .iter()
        .enumerate()
        .filter_map(|(index, ring)| {
            let [lower, upper] = rectangle_bounds(ring)?;
            Some(IndexedRect::new(
                Rectangle::from_corners(lower, upper),
                index,
            ))
        })
        .collect();
    if rectangles.len() < 2 {
        super::validate_contours(contours, edges)?;
        return Ok(None);
    }
    let mut candidates = vec![false; contours.len()];
    for rect in &rectangles {
        candidates[input.walkable.len() + rect.data] = true;
    }
    let mut domains = vec![0; input.holes.len()];
    validate_boundaries(contours, edges, &candidates, |hole, domain| {
        domains[hole] = domain
    })?;
    let mut islands = BTreeMap::<usize, Vec<IndexedRect>>::new();
    for rectangle in rectangles {
        islands
            .entry(domains[rectangle.data])
            .or_default()
            .push(rectangle);
    }

    let mut replaced = BTreeSet::new();
    let mut merged = Vec::new();
    for rectangles in islands.into_values() {
        merge_island_rectangles(rectangles, &mut replaced, &mut merged)?;
    }
    if replaced.is_empty() {
        // Resolve any deferred contacts even when no rectangles met.
        super::validate_contours(contours, edges)?;
        return Ok(None);
    }
    let mut originals = Vec::new();
    let mut index = 0;
    input.holes.retain(|_| {
        let keep = !replaced.contains(&index);
        if keep {
            originals.push(index);
        }
        index += 1;
        keep
    });
    for (origin, rings) in merged {
        originals.extend(std::iter::repeat_n(origin, rings.filled.len()));
        input.holes.extend(rings.filled);
        input.walkable.extend(rings.cutouts);
    }
    Ok(Some(originals))
}

fn merge_island_rectangles(
    rectangles: Vec<IndexedRect>,
    replaced: &mut BTreeSet<usize>,
    merged: &mut Vec<(usize, Rings)>,
) -> Result<(), NavBake2dError> {
    if rectangles.len() < 2 {
        return Ok(());
    }
    let mut pending = RTree::bulk_load(rectangles.clone());
    for rectangle in rectangles {
        if pending.remove(&rectangle).is_none() {
            continue;
        }
        let mut group = vec![rectangle];
        let mut index = 0;
        while let Some(rectangle) = group.get(index) {
            let adjacent: Vec<_> = pending
                .locate_in_envelope_intersecting(rectangle.envelope())
                .cloned()
                .collect();
            for neighbor in adjacent {
                pending.remove(&neighbor);
                group.push(neighbor);
            }
            index += 1;
        }
        if group.len() > 1 {
            // Groups are seeded in caller order. Identify each union by its first member.
            merged.push((group[0].data, groups_union(&group)?));
            replaced.extend(group.iter().map(|rect| rect.data));
        }
    }
    Ok(())
}

fn rectangle_bounds(ring: &[Vec2]) -> Option<[[f32; 2]; 2]> {
    let ring = if ring.len() == 5 && ring.first() == ring.last() {
        &ring[..4]
    } else {
        ring
    };
    let &[first, second, third, fourth] = ring else {
        return None;
    };
    let points = [first, second, third, fourth].map(|point| point + Vec2::ZERO);
    if points
        .iter()
        .any(|point| !super::valid_coordinate(point.as_dvec2()))
    {
        return None;
    }
    let alternating = points
        .iter()
        .zip(points.iter().cycle().skip(1))
        .all(|(from, to)| (from.x == to.x) != (from.y == to.y));
    if !alternating
        || points[0].x == points[2].x
        || points[0].y == points[2].y
        || points[1].x == points[3].x
        || points[1].y == points[3].y
    {
        return None;
    }
    Some([
        points[0].min(points[2]).to_array(),
        points[0].max(points[2]).to_array(),
    ])
}

fn groups_union(group: &[IndexedRect]) -> Result<Rings, NavBake2dError> {
    let axis = |axis| {
        let mut positions: Vec<f32> = group
            .iter()
            .flat_map(|rectangle| {
                let extent = rectangle.envelope();
                [extent.lower()[axis], extent.upper()[axis]]
            })
            .collect();
        positions.sort_by(f32::total_cmp);
        positions.dedup();
        positions
    };
    let columns = axis(0);
    let rows = axis(1);
    check_size(columns.len() - 1, rows.len() - 1)?;
    let stride = columns.len();
    let mut coverage = vec![0_i32; stride * rows.len()];
    let index = |axis: &[f32], value: f32| {
        axis.binary_search_by(|point| point.total_cmp(&value))
            .unwrap()
    };
    for rectangle in group {
        let [left, bottom] = rectangle.envelope().lower();
        let [right, top] = rectangle.envelope().upper();
        let left = index(&columns, left);
        let right = index(&columns, right);
        let bottom = index(&rows, bottom) * stride;
        let top = index(&rows, top) * stride;
        coverage[bottom + left] += 1;
        coverage[top + right] += 1;
        coverage[top + left] -= 1;
        coverage[bottom + right] -= 1;
    }
    for offset in (0..coverage.len()).step_by(stride) {
        let mut span = 0;
        for index in offset..offset + stride {
            span += coverage[index];
            coverage[index] = span
                + if offset > 0 {
                    coverage[index - stride]
                } else {
                    0
                };
        }
    }
    extract(&columns, &rows, |column, row| {
        coverage[row * stride + column] > 0
    })
}

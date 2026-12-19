use super::*;

impl Contour {
    fn sides(&self) -> impl Iterator<Item = [DVec2; 2]> + '_ {
        self.vertices
            .iter()
            .copied()
            .zip(self.vertices.iter().copied().cycle().skip(1))
            .map(|(start, end)| [start, end])
    }

    fn winding(&self) -> f64 {
        // For a simple ring, the lowest leftmost corner turns in the winding direction.
        let mut index = 0;
        for (candidate, &point) in self.vertices.iter().enumerate().skip(1) {
            let lowest = self.vertices[index];
            if point.y < lowest.y || (point.y == lowest.y && point.x < lowest.x) {
                index = candidate;
            }
        }
        let count = self.vertices.len();
        let corner = self.vertices[index];
        let previous = self.vertices[(index + count - 1) % count];
        let next = self.vertices[(index + 1) % count];
        orient(corner, next, previous)
    }
}

pub(super) fn input_contours(input: &NavBake2dInput) -> Result<Vec<Contour>, NavBake2dError> {
    let walkable = input.walkable.iter().enumerate().map(|(index, vertices)| {
        (
            NavBake2dContour::Walkable(index),
            vertices.as_slice(),
            NavAreaId::default(),
        )
    });
    let holes = input.holes.iter().enumerate().map(|(index, vertices)| {
        (
            NavBake2dContour::Hole(index),
            vertices.as_slice(),
            NavAreaId::default(),
        )
    });
    let regions = input.regions.iter().enumerate().map(|(index, region)| {
        (
            NavBake2dContour::Region(index),
            region.vertices.as_slice(),
            region.area,
        )
    });

    let mut rows = 0_usize;
    walkable
        .chain(holes)
        .chain(regions)
        .map(|(id, mut points, area)| {
            if points.len() > 1 && points.first() == points.last() {
                points = &points[..points.len() - 1];
            }
            rows = rows.saturating_add(points.len());
            if rows > MAX_ROWS {
                return Err(NavBake2dError::TooLarge);
            }
            if points.len() < 3 {
                return Err(NavBake2dError::DegenerateContour(id));
            }
            if let NavBake2dContour::Region(index) = id
                && !NavAreaMask::ALL.contains(area)
            {
                return Err(NavBake2dError::InvalidRegionArea { index, area });
            }
            let vertices = points
                .iter()
                .enumerate()
                .map(|(vertex, &point)| {
                    let point = point.as_dvec2();
                    valid_coordinate(point)
                        .then_some(point)
                        .ok_or(NavBake2dError::InvalidVertex {
                            contour: id,
                            vertex,
                        })
                })
                .collect::<Result<_, _>>()?;
            Ok(Contour { id, vertices, area })
        })
        .collect()
}

pub(super) fn valid_coordinate(point: DVec2) -> bool {
    point.is_finite()
        && point.abs().max_element() <= f64::from(MAX_COORDINATE)
        && spade::validate_vertex(&Point2::new(point.x, point.y)).is_ok()
}

impl Edge {
    fn direction(self) -> DVec2 {
        self.end - self.start
    }

    fn side_of(self, point: DVec2) -> f64 {
        orient(self.start, self.end, point)
    }

    fn contains(self, point: DVec2) -> bool {
        self.side_of(point) == 0.0
            && point.cmpge(self.start.min(self.end)).all()
            && point.cmple(self.start.max(self.end)).all()
    }

    fn crosses(self, other: Self) -> bool {
        fn opposite(a: f64, b: f64) -> bool {
            (a < 0.0 && b > 0.0) || (a > 0.0 && b < 0.0)
        }

        opposite(self.side_of(other.start), self.side_of(other.end))
            && opposite(other.side_of(self.start), other.side_of(self.end))
    }

    fn crossing_point(self, other: Self) -> DVec2 {
        let other_direction = other.direction();
        let fraction = (other.start - self.start).perp_dot(other_direction)
            / self.direction().perp_dot(other_direction);
        let lower = self.start.min(self.end).max(other.start.min(other.end));
        let upper = self.start.max(self.end).min(other.start.max(other.end));
        // A fixed axis coordinate comes directly from the intersecting bounds.
        (self.start + fraction * self.direction()).clamp(lower, upper)
    }

    fn intersects(self, other: Self) -> bool {
        self.contains(other.start)
            || self.contains(other.end)
            || other.contains(self.start)
            || other.contains(self.end)
            || self.crosses(other)
    }

    fn invalid_boundary_contact(self, other: Self, contours: &[Contour]) -> bool {
        if !self.intersects(other) {
            return false;
        }
        let Some(shared) = [self.start, self.end]
            .into_iter()
            .find(|&point| point == other.start || point == other.end)
        else {
            return true;
        };
        let rays = |edge: Self| {
            let points = &contours[edge.contour].vertices;
            let index = edge.side + usize::from(edge.end == shared);
            let count = points.len();
            [
                points[(index + count - 1) % count] - shared,
                points[(index + 1) % count] - shared,
            ]
        };
        let [first, last] = rays(self);
        let [incoming, outgoing] = rays(other);
        if [first, last].into_iter().any(|along| {
            [incoming, outgoing]
                .into_iter()
                .any(|across| orient(DVec2::ZERO, along, across) == 0.0 && along.dot(across) > 0.0)
        }) {
            return true;
        }
        let inside_wedge = |ray| {
            let after_first = orient(DVec2::ZERO, first, ray) > 0.0;
            let before_last = orient(DVec2::ZERO, ray, last) > 0.0;
            if orient(DVec2::ZERO, first, last) >= 0.0 {
                after_first && before_last
            } else {
                after_first || before_last
            }
        };
        inside_wedge(incoming) != inside_wedge(outgoing)
    }

    fn distance_squared_to(self, other: Self) -> f64 {
        if self.intersects(other) {
            return 0.0;
        }
        self.point_distance_squared(other.start)
            .min(self.point_distance_squared(other.end))
            .min(other.point_distance_squared(self.start))
            .min(other.point_distance_squared(self.end))
    }

    fn point_distance_squared(self, point: DVec2) -> f64 {
        let direction = self.direction();
        let from_start = point - self.start;
        let projection = from_start.dot(direction);
        let length_squared = direction.length_squared();
        if projection <= 0.0 {
            from_start.length_squared()
        } else if projection >= length_squared {
            point.distance_squared(self.end)
        } else {
            self.side_of(point).powi(2) / length_squared
        }
    }
}

impl RTreeObject for Edge {
    type Envelope = AABB<[f64; 2]>;

    fn envelope(&self) -> Self::Envelope {
        AABB::from_corners(self.start.to_array(), self.end.to_array())
    }
}

pub(super) fn index_edges(contours: &[Contour]) -> RTree<Edge> {
    RTree::bulk_load(
        contours
            .iter()
            .enumerate()
            .flat_map(|(contour, ring)| {
                ring.sides()
                    .enumerate()
                    .map(move |(side, [start, end])| Edge {
                        contour,
                        side,
                        start,
                        end,
                    })
            })
            .collect(),
    )
}

fn ray_crossings(edges: &RTree<Edge>, point: DVec2) -> impl Iterator<Item = &Edge> {
    let ray = AABB::from_corners(point.to_array(), [f64::from(MAX_COORDINATE), point.y]);
    // Half-open Y ranges count a vertex shared by two sides only once per crossing.
    edges
        .locate_in_envelope_intersecting(ray)
        .filter(move |edge| {
            let start_above = edge.start.y > point.y;
            let end_above = edge.end.y > point.y;
            start_above != end_above
                && if end_above {
                    edge.side_of(point) > 0.0
                } else {
                    edge.side_of(point) < 0.0
                }
        })
}

pub(super) fn containing_contours(edges: &RTree<Edge>, point: DVec2, inside: &mut BTreeSet<usize>) {
    inside.clear();
    for edge in ray_crossings(edges, point) {
        if !inside.insert(edge.contour) {
            inside.remove(&edge.contour);
        }
    }
}

pub(super) fn validate_contours(
    contours: &[Contour],
    edges: &RTree<Edge>,
) -> Result<(), NavBake2dError> {
    for contour in contours {
        let origin = contour.vertices[0];
        let baseline = contour.vertices[1];
        if contour.sides().any(|[start, end]| start == end)
            || contour.vertices[2..]
                .iter()
                .all(|&point| orient(origin, baseline, point) == 0.0)
        {
            return Err(NavBake2dError::DegenerateContour(contour.id));
        }
    }
    for edge in edges.iter() {
        let contour = &contours[edge.contour];
        let count = contour.vertices.len();
        let next_side = (edge.side + 1) % count;
        let next = contour.vertices[(next_side + 1) % count];
        if edge.side_of(next) == 0.0 && edge.direction().dot(next - edge.end) < 0.0 {
            return Err(NavBake2dError::SelfIntersectingContour(contour.id));
        }
        for other in edges.locate_in_envelope_intersecting(edge.envelope()) {
            if (edge.contour, edge.side) >= (other.contour, other.side) {
                continue;
            }
            let other_id = contours[other.contour].id;
            if edge.contour == other.contour {
                let adjacent = other.side == next_side || (other.side + 1) % count == edge.side;
                if !adjacent && edge.intersects(*other) {
                    return Err(NavBake2dError::SelfIntersectingContour(contour.id));
                }
            } else if contour.id.is_boundary()
                && other_id.is_boundary()
                && edge.invalid_boundary_contact(*other, contours)
            {
                return Err(NavBake2dError::OverlappingBoundaries {
                    first: contour.id,
                    second: other_id,
                });
            }
        }
    }

    let mut inside = BTreeSet::new();
    for (index, contour) in contours.iter().enumerate() {
        if contour.winding() == 0.0 {
            return Err(NavBake2dError::DegenerateContour(contour.id));
        }
        if !contour.id.is_boundary() {
            continue;
        }
        containing_contours(
            edges,
            contour.vertices[0].midpoint(contour.vertices[1]),
            &mut inside,
        );
        inside.remove(&index);
        let enclosing = |walkable| {
            inside.iter().copied().filter(move |&other| {
                let id = contours[other].id;
                id.is_boundary() && matches!(id, NavBake2dContour::Walkable(_)) == walkable
            })
        };
        let walkable = enclosing(true).count();
        let holes = enclosing(false).count();
        if let NavBake2dContour::Hole(hole) = contour.id
            && walkable == 0
        {
            return Err(NavBake2dError::InvalidHole(hole));
        }
        if walkable != holes + usize::from(matches!(contour.id, NavBake2dContour::Hole(_))) {
            let other = enclosing(walkable > holes).next().unwrap();
            return Err(NavBake2dError::OverlappingBoundaries {
                first: contour.id,
                second: contours[other].id,
            });
        }
    }
    Ok(())
}

pub(super) fn prepare_contours(
    source: &[Contour],
    source_edges: &RTree<Edge>,
    radius: f64,
    pad_rounding: bool,
) -> Result<(Vec<Contour>, RTree<Edge>), NavBake2dError> {
    let mut contours = source.to_vec();
    if radius > 0.0 {
        for contour in &mut contours {
            if contour.id.is_boundary() {
                contour.vertices = offset_contour(contour, radius, pad_rounding)?;
            }
        }
    }
    let mut edges = index_edges(&contours);
    if radius > 0.0 {
        validate_contours(&contours, &edges).map_err(|_| NavBake2dError::Clearance)?;
    }
    if contours.iter().any(|contour| !contour.id.is_boundary()) {
        split_constraints(&mut contours, &edges)?;
        edges = index_edges(&contours);
        validate_contours(&contours, &edges).map_err(|_| NavBake2dError::ConstraintPrecision)?;
    }
    if radius > 0.0 {
        verify_clearance(source, source_edges, &contours, &edges, radius)?;
    }
    Ok((contours, edges))
}

fn offset_contour(
    contour: &Contour,
    radius: f64,
    pad_rounding: bool,
) -> Result<Vec<DVec2>, NavBake2dError> {
    let mut distance = radius;
    if pad_rounding {
        // Allow for rounding both miter corners and any later region intersections to Vec2.
        let scale = contour
            .vertices
            .iter()
            .map(|point| point.abs().max_element())
            .fold(radius, f64::max);
        distance += 2.0 * scale * f64::from(f32::EPSILON);
    }
    let counterclockwise = contour.winding() > 0.0;
    if counterclockwise != matches!(contour.id, NavBake2dContour::Walkable(_)) {
        distance = -distance;
    }
    let count = contour.vertices.len();
    let offset = contour
        .vertices
        .iter()
        .enumerate()
        .map(|(index, &corner)| {
            let previous = contour.vertices[(index + count - 1) % count];
            let next = contour.vertices[(index + 1) % count];
            let before = (corner - previous).normalize().perp();
            let after = (next - corner).normalize().perp();
            let point = corner + (before + after) * (distance / (1.0 + before.dot(after)));
            let snapped = point.as_vec2().as_dvec2();
            valid_coordinate(snapped)
                .then_some(snapped)
                .ok_or(NavBake2dError::Clearance)
        })
        .collect::<Result<Vec<_>, _>>()?;

    for (index, [start, end]) in contour.sides().enumerate() {
        if (offset[(index + 1) % count] - offset[index]).dot(end - start) <= 0.0 {
            return Err(NavBake2dError::Clearance);
        }
    }
    Ok(offset)
}

fn verify_clearance(
    source: &[Contour],
    source_edges: &RTree<Edge>,
    contours: &[Contour],
    edges: &RTree<Edge>,
    radius: f64,
) -> Result<(), NavBake2dError> {
    let margin = DVec2::splat(radius);
    let radius_squared = radius * radius;
    for edge in edges
        .iter()
        .filter(|edge| contours[edge.contour].id.is_boundary())
    {
        let nearby = AABB::from_corners(
            (edge.start.min(edge.end) - margin).to_array(),
            (edge.start.max(edge.end) + margin).to_array(),
        );
        if source_edges
            .locate_in_envelope_intersecting(nearby)
            .any(|original| {
                source[original.contour].id.is_boundary()
                    && edge.distance_squared_to(*original) < radius_squared
            })
        {
            return Err(NavBake2dError::Clearance);
        }
    }

    // With no crossings, these containment checks keep each offset on the walkable side.
    for (index, (original, offset)) in source.iter().zip(contours).enumerate() {
        let (boundary, point) = match original.id {
            NavBake2dContour::Walkable(_) => (source_edges, offset.vertices[0]),
            NavBake2dContour::Hole(_) => (edges, original.vertices[0]),
            NavBake2dContour::Region(_) => continue,
        };
        let crossings = ray_crossings(boundary, point)
            .filter(|edge| edge.contour == index)
            .count();
        if crossings.is_multiple_of(2) {
            return Err(NavBake2dError::Clearance);
        }
    }
    Ok(())
}

fn split_constraints(contours: &mut [Contour], edges: &RTree<Edge>) -> Result<(), NavBake2dError> {
    let mut splits = contours
        .iter()
        .map(|contour| vec![BTreeSet::new(); contour.vertices.len()])
        .collect::<Vec<_>>();
    let mut rows = edges.size();
    let mut add_split = |edge: Edge, point: DVec2| {
        if point != edge.start && point != edge.end {
            let direction = edge.direction();
            let distance = (point - edge.start).dot(direction);
            if !(0.0 < distance && distance < direction.length_squared()) {
                return Err(NavBake2dError::ConstraintPrecision);
            }
            rows += usize::from(splits[edge.contour][edge.side].insert(vertex_key(point)));
            if rows > MAX_ROWS {
                return Err(NavBake2dError::TooLarge);
            }
        }
        Ok(())
    };

    for &edge in edges.iter() {
        for &other in edges.locate_in_envelope_intersecting(edge.envelope()) {
            if edge.contour >= other.contour
                || (contours[edge.contour].id.is_boundary()
                    && contours[other.contour].id.is_boundary())
            {
                continue;
            }
            if edge.crosses(other) {
                let intersection = edge.crossing_point(other);
                let point = intersection.as_vec2().as_dvec2();
                if !valid_coordinate(point) {
                    return Err(NavBake2dError::ConstraintPrecision);
                }
                add_split(edge, point)?;
                add_split(other, point)?;
            } else {
                // Endpoints split T-junctions and collinear shared segments into identical edges.
                for (segment, adjacent) in [(edge, other), (other, edge)] {
                    for point in [adjacent.start, adjacent.end] {
                        if segment.contains(point) {
                            add_split(segment, point)?;
                        }
                    }
                }
            }
        }
    }

    for (contour, splits) in contours.iter_mut().zip(splits) {
        let mut vertices = Vec::new();
        for ([start, end], splits) in contour.sides().zip(splits) {
            vertices.push(start);
            let first_split = vertices.len();
            vertices.extend(
                splits
                    .into_iter()
                    .map(|key| vertex_from_key(key).as_dvec2()),
            );
            vertices[first_split..].sort_by(|a, b| {
                let along = |point: DVec2| (point - start).dot(end - start);
                along(*a).total_cmp(&along(*b))
            });
        }
        contour.vertices = vertices;
    }
    Ok(())
}

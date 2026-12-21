use super::*;

type Cdt = ConstrainedDelaunayTriangulation<Point2<f64>>;
type EdgeContours = BTreeMap<FixedUndirectedEdgeHandle, Vec<usize>>;

fn classify_faces(
    cdt: &Cdt,
    contours: &[Contour],
    edge_contours: &EdgeContours,
) -> Vec<Option<NavAreaId>> {
    let mut visited = vec![false; cdt.num_all_faces()];
    let mut areas = vec![None; cdt.num_all_faces()];
    visited[cdt.outer_face().index()] = true;
    let mut pending = cdt
        .convex_hull()
        .map(|edge| (edge.rev(), false))
        .collect::<Vec<_>>();
    let mut walkable = false;
    let mut regions = BTreeSet::new();
    // Toggle the same constraints on descent and backtracking to keep one active contour set.
    while let Some((edge, backtrack)) = pending.pop() {
        let face = edge.face();
        if !backtrack && std::mem::replace(&mut visited[face.index()], true) {
            continue;
        }
        if let Some(indices) = edge_contours.get(&edge.as_undirected().fix()) {
            for &index in indices {
                if contours[index].id.is_boundary() {
                    walkable = !walkable;
                } else if !regions.insert(index) {
                    regions.remove(&index);
                }
            }
        }
        if backtrack {
            continue;
        }
        if walkable {
            areas[face.index()] = Some(
                regions
                    .last()
                    .map_or(NavAreaId::default(), |&index| contours[index].area),
            );
        }
        if let Some(face) = face.as_inner() {
            pending.push((edge, true));
            pending.extend(face.adjacent_edges().map(|edge| (edge.rev(), false)));
        }
    }
    areas
}

pub(super) fn triangulate(
    contours: &[Contour],
    edges: &RTree<Edge>,
) -> Result<BakedSurface, NavBake2dError> {
    let points = contours
        .iter()
        .flat_map(|contour| &contour.vertices)
        .map(|&point| vertex_key(point))
        .collect::<BTreeSet<_>>();
    // Give cocircular points and shared constraints a stable insertion order.
    let mut cdt = Cdt::new();
    let indices = points
        .into_iter()
        .map(|key| {
            let point = vertex_from_key(key).as_dvec2();
            cdt.insert(Point2::new(point.x, point.y))
                .map(|index| (key, index))
        })
        .collect::<Result<BTreeMap<_, _>, _>>()?;
    let mut constraints = BTreeMap::new();
    for edge in edges.iter() {
        let a = indices[&vertex_key(edge.start)];
        let b = indices[&vertex_key(edge.end)];
        constraints
            .entry([a.min(b), a.max(b)])
            .or_insert_with(Vec::new)
            .push(edge.contour);
    }
    let mut edge_contours = EdgeContours::new();
    for ([a, b], contours) in constraints {
        let segments = cdt.try_add_constraint(a, b);
        if segments.is_empty() {
            return Err(NavBake2dError::ConstraintPrecision);
        }
        for segment in segments {
            edge_contours
                .entry(segment.as_undirected())
                .or_default()
                .extend(&contours);
        }
    }

    let face_areas = classify_faces(&cdt, contours, &edge_contours);
    let mut faces = Vec::new();
    let mut used = vec![false; cdt.num_vertices()];
    for face in cdt.inner_faces() {
        if let Some(area) = face_areas[face.index()] {
            if faces.len() == MAX_ROWS {
                return Err(NavBake2dError::TooLarge);
            }
            let [a, b, c] = face.vertices().map(|vertex| vertex.index());
            used[a] = true;
            used[b] = true;
            used[c] = true;
            let triangle = if a < b && a < c {
                [a, b, c]
            } else if b < c {
                [b, c, a]
            } else {
                [c, a, b]
            };
            faces.push((triangle, area));
        }
    }
    if faces.is_empty() {
        return Err(NavBake2dError::Empty);
    }

    let mut vertices = Vec::new();
    let mut remap = vec![0; cdt.num_vertices()];
    for vertex in cdt.vertices().filter(|vertex| used[vertex.index()]) {
        let point = vertex.position();
        remap[vertex.index()] = vertices.len() as u32;
        vertices.push(Vec2::new(point.x as f32, point.y as f32));
    }
    faces.sort_unstable_by_key(|&(triangle, _)| triangle);
    let (triangles, areas) = faces
        .into_iter()
        .map(|(triangle, area)| (triangle.map(|index| remap[index]), area))
        .unzip();
    Ok(BakedSurface {
        vertices,
        triangles,
        areas,
    })
}

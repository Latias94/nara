//! Split cooked triangles along obstacle boundaries. Each cut is shared by both
//! sides of an indexed edge, including the neighbor outside the obstacle bounds.
//! Children inherit the original face's area. No authoring dependencies at runtime.
use super::surface::orient;
use crate::{NavAreaId, NavMesh2dAsset, asset::MAX_ROWS};
use glam::DVec2;
use std::{collections::HashMap, sync::Arc};

type Face = ([u32; 3], NavAreaId);

fn edges(points: &[DVec2]) -> impl Iterator<Item = (DVec2, DVec2)> + '_ {
    points
        .iter()
        .copied()
        .zip(points.iter().copied().cycle().skip(1))
}

fn inside(ring: &[DVec2], point: DVec2) -> bool {
    edges(ring).fold(false, |inside, (a, b)| {
        inside ^ ((a.y > point.y) != (b.y > point.y) && (orient(a, b, point) > 0.) == (b.y > a.y))
    })
}

fn edge(a: u32, b: u32) -> [u32; 2] {
    [a.min(b), a.max(b)]
}

fn split(faces: &mut Vec<Face>, points: &mut Vec<DVec2>, a: DVec2, b: DVec2) -> Option<()> {
    let mut cuts = HashMap::new();
    for &(ids, _) in faces.iter() {
        let p = ids.map(|i| points[i as usize]);
        if p.into_iter().reduce(DVec2::max)?.cmplt(a.min(b)).any()
            || p.into_iter().reduce(DVec2::min)?.cmpgt(a.max(b)).any()
        {
            continue;
        }
        let signed = p.map(|v| orient(a, b, v));
        for i in 0..3 {
            let j = (i + 1) % 3;
            let key = edge(ids[i], ids[j]);
            if signed[i] * signed[j] >= 0. || cuts.contains_key(&key) {
                continue;
            }
            let t = signed[i] / (signed[i] - signed[j]);
            let hit = p[i].lerp(p[j], t);
            // A line through an existing vertex can differ by a few arithmetic ULPs.
            let scale = p[i].abs().max(p[j].abs()).max(a.abs()).max(b.abs());
            let tolerance = scale * (64. * f64::EPSILON);
            if [p[i], p[j]]
                .into_iter()
                .any(|v| (hit - v).abs().cmple(tolerance).all())
            {
                continue;
            }
            if points.len() >= MAX_ROWS {
                return None;
            }
            cuts.insert(key, points.len() as u32);
            points.push(hit);
        }
    }
    if cuts.is_empty() {
        return Some(());
    }
    // A line crosses at most two edges. Splitting in winding order connects
    // the cuts and preserves the portal even when only one side requested it.
    let mut index = 0;
    while index < faces.len() {
        let (ids, area) = faces[index];
        if let Some((i, &cut)) = (0..3).find_map(|i| {
            cuts.get(&edge(ids[i], ids[(i + 1) % 3]))
                .map(|cut| (i, cut))
        }) {
            if faces.len() >= MAX_ROWS {
                return None;
            }
            let [x, y, z] = [ids[i], ids[(i + 1) % 3], ids[(i + 2) % 3]];
            faces[index].0 = [x, cut, z];
            faces.push(([cut, y, z], area));
        } else {
            index += 1;
        }
    }
    Some(())
}

pub(super) fn carve(
    base: &Arc<NavMesh2dAsset>,
    rings: &[Vec<DVec2>],
) -> Option<Arc<NavMesh2dAsset>> {
    if rings.is_empty() {
        return Some(base.clone());
    }
    let origin = base.vertex(0);
    let mut points: Vec<_> = base
        .vertices()
        .iter()
        .map(|p| p.as_dvec2() - origin)
        .collect();
    let mut faces: Vec<_> = base
        .triangles()
        .iter()
        .copied()
        .zip(base.triangle_areas().iter().copied())
        .collect();
    for ring in rings {
        let ring: Vec<_> = ring.iter().map(|&p| p - origin).collect();
        for (a, b) in edges(&ring) {
            split(&mut faces, &mut points, a, b)?;
        }
        faces.retain(|(ids, _)| {
            let [a, b, c] = ids.map(|i| points[i as usize]);
            !inside(&ring, (a + b + c) / 3.)
        });
    }
    // Fully covered or unrepresentable surfaces fail closed until the next edit.
    let (triangles, areas) = faces.into_iter().unzip();
    for point in &mut points {
        *point += origin;
    }
    base.carved(points, triangles, areas).map(Arc::new)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara_core::Vec2;

    #[test]
    fn distant_shared_cuts_have_positive_area_and_reciprocal_portals() {
        let origin = Vec2::new(16_777_216., 0.);
        let floor = Arc::new(
            NavMesh2dAsset::new(
                vec![
                    origin,
                    origin + Vec2::X * 16.,
                    origin + Vec2::new(16., 8.),
                    origin + Vec2::Y * 8.,
                ],
                vec![[0, 1, 2], [0, 2, 3]],
            )
            .unwrap(),
        );
        // A width smaller than one published X step must survive clipping.
        let center = origin.as_dvec2() + DVec2::new(8., 4.);
        let ring = [(-0.25, -1.), (0.25, -1.), (0.25, 1.), (-0.25, 1.)]
            .map(|(x, y)| center + DVec2::new(x, y));
        let mesh = carve(&floor, &[ring.to_vec()]).unwrap();
        let mut area = 0.;
        for (face, triangle) in mesh.triangles().iter().enumerate() {
            let [a, b, c] = triangle.map(|i| mesh.vertex(i));
            let twice_area = orient(a, b, c);
            assert!(twice_area > 0.);
            area += twice_area * 0.5;
            for (side, other) in mesh.portals(face as u32).iter().enumerate() {
                let edge = 3 * face + side;
                let [from, to] = mesh.edge(edge);
                if let Some(other) = *other {
                    assert_eq!(mesh.portals((other / 3) as u32)[other % 3], Some(edge));
                    assert_eq!(mesh.edge(other), [to, from]);
                } else {
                    let mid = ((from + to) * 0.5 - center).abs();
                    assert!(mid.x == 8. || mid.y == 4. || mid.x == 0.25 || mid.y == 1.);
                }
            }
        }
        assert!((area - 127.).abs() < 1e-8);
    }
}

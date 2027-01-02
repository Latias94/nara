//! Shared normalized boundary for the baker and finite-face ray refinement.
use super::*;
use GridBlockShape::*;
use HexFace::{NegY, PosY};

pub(crate) struct Facet {
    pub local: HexFace,
    pub world: HexFace,
    pub boundary: bool,
    pub points: Vec<Point>,
}

pub(super) fn check_thickness(
    shape: GridBlockShape,
    s: &ResolvedChunkSnapshot,
    orientation: GridOrientation,
    p: Cell,
) -> Result<(), Error> {
    let size = s.cell_size;
    let height = match shape {
        Solid => 1.,
        Slab { height } => height,
        BridgeDeck { thickness } => thickness,
        Stairs { steps } => {
            // Parallel cuts are normal to authored +Z. After rotation and
            // nonuniform scale their spacing uses the inverse-transpose normal.
            let depth = if s.topology == GridTopology::HexPointyPrism {
                2.
            } else {
                3f32.sqrt()
            };
            let inverse_scale = if (orientation.raw() & 31).is_multiple_of(3) {
                size.z.recip()
            } else {
                (0.5 / size.z).hypot(3f32.sqrt() * 0.5 / size.x)
            };
            if depth / f32::from(steps) / inverse_scale < MIN_SOLID_THICKNESS_3D {
                return Err(Error::InvalidGeometry(p));
            }
            1. / f32::from(steps)
        }
        Slope | CornerInner | CornerOuter => return Err(Error::UnsupportedTopology),
    };
    if size.min_element().min(height * size.y) < MIN_SOLID_THICKNESS_3D {
        return Err(Error::InvalidGeometry(p));
    }
    Ok(())
}

/// Horizontal cuts are performed in the authored frame. Permuting the six
/// lattice corners before interpolation avoids sin/cos drift at shared edges.
pub(crate) fn facets(
    t: GridTopology,
    r: GridOrientation,
    shape: GridBlockShape,
    p: Cell,
) -> Result<Vec<Facet>, Error> {
    build_facets(t, r, shape, p, false)
}

pub(crate) fn walkable_facets(
    t: GridTopology,
    r: GridOrientation,
    shape: GridBlockShape,
    p: Cell,
) -> Result<Vec<Facet>, Error> {
    build_facets(t, r, shape, p, true)
}

fn build_facets(
    t: GridTopology,
    r: GridOrientation,
    shape: GridBlockShape,
    p: Cell,
    walkable_only: bool,
) -> Result<Vec<Facet>, Error> {
    if !shape.representable(t) {
        return Err(Error::InvalidGeometry(p));
    }
    let corners = ring(t).ok_or(Error::UnsupportedTopology)?;
    let up = r
        .rotate_hex_face(t, PosY)
        .ok_or(Error::InvalidOrientation)?
        == PosY;
    let reverse = up == r.is_reflected();
    let side0 = r
        .rotate_hex_face(t, HexFace::Side0)
        .ok_or(Error::InvalidOrientation)? as usize;
    if walkable_only && !up {
        return Ok(Vec::new());
    }
    let side = |i: usize| (side0 + if reverse { 6 - i } else { i }) % 6;
    let vertex = |i: usize| corners[(side(i) + usize::from(reverse)) % 6];
    let mut out = Vec::new();
    let mut emit = |local: HexFace, boundary, mut points: Vec<Point>| {
        let world = match local {
            PosY | NegY => {
                if up {
                    local
                } else {
                    local.opposite()
                }
            }
            _ => HexFace::ALL[side(local as usize)],
        };
        if !up {
            for v in &mut points {
                v[1] = 1. - v[1];
            }
        }
        if r.is_reflected() {
            points.reverse();
        }
        out.push(Facet {
            local,
            world,
            boundary,
            points,
        });
    };
    let (bottom, top, steps) = match shape {
        Solid => (0., 1., 1),
        Slab { height } => (0., f64::from(height), 1),
        BridgeDeck { thickness } => (1. - f64::from(thickness), 1., 1),
        Stairs { steps } => (0., 1., steps),
        Slope | CornerInner | CornerOuter => return Err(Error::InvalidGeometry(p)),
    };
    let at = |[x, _, z]: Point, y| [x, y, z];
    if !walkable_only {
        emit(
            NegY,
            bottom == 0.,
            (0..6).rev().map(|i| at(vertex(i), bottom)).collect(),
        );
    }
    let wall = |a, b, lo, hi| vec![at(a, lo), at(b, lo), at(b, hi), at(a, hi)];
    if steps == 1 {
        emit(
            PosY,
            top == 1.,
            (0..6).map(|i| at(vertex(i), top)).collect(),
        );
        if !walkable_only {
            for (i, &face) in HexFace::ALL[..6].iter().enumerate() {
                emit(
                    face,
                    true,
                    wall(vertex(i), vertex((i + 1) % 6), bottom, top),
                );
            }
        }
        return Ok(out);
    }

    // A tread is the ring clipped to a +Z strip. Interpolate each cut from
    // the same edge endpoints for both adjoining treads. Only its low edge
    // owns a riser, and the base spans all strips.
    let extent = corners[5][2];
    let depth = corners.map(|v| 0.5 + v[2] / (2. * extent));
    let segment = |i: usize, cut: f64| {
        let j = (i + 1) % 6;
        if cut == depth[i] {
            return vertex(i);
        }
        if cut == depth[j] {
            return vertex(j);
        }
        let u = (cut - depth[i]) / (depth[j] - depth[i]);
        std::array::from_fn(|k| vertex(i)[k] + u * (vertex(j)[k] - vertex(i)[k]))
    };
    for k in 0..steps {
        let lo = f64::from(k) / f64::from(steps);
        let hi = f64::from(k + 1) / f64::from(steps);
        let mut tread = Vec::new();
        let mut cut = [None; 2];
        for (i, &face) in HexFace::ALL[..6].iter().enumerate() {
            let j = (i + 1) % 6;
            let (a, b) = (depth[i], depth[j]);
            if a == b {
                if !walkable_only && (a == lo || a == hi) {
                    emit(face, true, wall(vertex(i), vertex(j), 0., hi));
                }
                continue;
            }
            let (start, end) = (a.clamp(lo, hi), b.clamp(lo, hi));
            if start == end {
                continue;
            }
            let (from, to) = (segment(i, start), segment(i, end));
            if !walkable_only {
                emit(face, true, wall(from, to, 0., hi));
                if start == lo {
                    cut[1] = Some(from);
                }
                if end == lo {
                    cut[0] = Some(to);
                }
            }
            for v in [from, to] {
                if tread.last() != Some(&v) {
                    tread.push(v);
                }
            }
        }
        if tread.first() == tread.last() {
            tread.pop();
        }
        emit(
            PosY,
            k + 1 == steps,
            tread.into_iter().map(|v| at(v, hi)).collect(),
        );
        if !walkable_only
            && k > 0
            && let [Some(a), Some(b)] = cut
        {
            emit(HexFace::Side2, false, wall(a, b, lo, hi));
        }
    }
    Ok(out)
}

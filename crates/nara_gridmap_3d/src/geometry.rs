use crate::*;
use nara_core::Vec3;
/// Unit-cell polygons in outward CCW order. The face label selects local material.
#[derive(Clone, Debug)]
pub struct GridPolygon {
    pub vertices: Vec<Vec3>,
    pub face: CubeFace,
    pub boundary: bool,
    pub walkable: bool,
}
struct Envelope {
    shape: GridBlockShape,
    polygons: Vec<GridPolygon>,
}
pub fn unit_geometry(shape: GridBlockShape) -> Result<Vec<GridPolygon>, GridMap3dError> {
    if matches!(shape, GridBlockShape::Stairs { steps: 0 })
        || matches!(shape, GridBlockShape::Slab { height: h } | GridBlockShape::BridgeDeck { thickness: h } if !(h > 0. && h <= 1.))
    {
        return Err(GridMap3dError::InvalidGeometry(GridCellCoord::default()));
    }
    let mut env = Envelope {
        shape,
        polygons: vec![],
    };
    env.emit()?;
    Ok(env.polygons)
}
impl Envelope {
    fn face<const N: usize>(
        &mut self,
        vertices: [Vec3; N],
        face: CubeFace,
        walkable: bool,
    ) -> Result<(), GridMap3dError> {
        let axis = face as usize / 2;
        let plane = if (face as usize).is_multiple_of(2) {
            1.
        } else {
            0.
        };
        let boundary = vertices.iter().all(|p| p[axis] == plane);
        self.polygons.push(GridPolygon {
            vertices: vertices.to_vec(),
            face,
            boundary,
            walkable,
        });
        Ok(())
    }
    /// Corners run counterclockwise as seen from above. The diagonal 0-2
    /// separates the two planar facets of each corner tile.
    fn emit(&mut self) -> Result<(), GridMap3dError> {
        use GridBlockShape::*;

        let (bottom, heights) = match self.shape {
            Solid => (0.0, [1.0; 4]),
            Slab { height } => (0.0, [height; 4]),
            BridgeDeck { thickness } => (1.0 - thickness, [1.0; 4]),
            Slope => (0.0, [0.0, 1.0, 1.0, 0.0]),
            CornerInner => (0.0, [0.0, 1.0, 1.0, 1.0]),
            CornerOuter => (0.0, [0.0, 0.0, 1.0, 0.0]),
            Stairs { steps } => return self.stairs(steps),
        };
        if bottom >= 1.0 {
            return Err(GridMap3dError::InvalidGeometry(GridCellCoord::default()));
        }
        let base = ring(bottom, 0.0, 1.0);
        let top = std::array::from_fn::<_, 4, _>(|i| Vec3 {
            y: heights[i],
            ..base[i]
        });
        self.face([base[3], base[2], base[1], base[0]], GridFace::NegY, false)?;
        if matches!(self.shape, CornerInner | CornerOuter) {
            self.face([top[0], top[1], top[2]], GridFace::PosY, true)?;
            self.face([top[0], top[2], top[3]], GridFace::PosY, true)?;
        } else {
            self.face(top, GridFace::PosY, true)?;
        }
        for (i, dir) in [
            GridFace::NegX,
            GridFace::PosZ,
            GridFace::PosX,
            GridFace::NegZ,
        ]
        .into_iter()
        .enumerate()
        {
            let j = (i + 1) % 4;
            match (top[i] == base[i], top[j] == base[j]) {
                (true, true) => {}
                (true, false) => self.face([base[i], base[j], top[j]], dir, false)?,
                (false, true) => self.face([base[i], base[j], top[i]], dir, false)?,
                (false, false) => self.face([base[i], base[j], top[j], top[i]], dir, false)?,
            }
        }
        Ok(())
    }

    // Emit the staircase envelope once. Only exposed risers connect consecutive treads.
    fn stairs(&mut self, steps: u8) -> Result<(), GridMap3dError> {
        use GridFace::*;
        let [a, b, c, d] = ring(0.0, 0.0, 1.0);
        self.face([d, c, b, a], NegY, false)?;
        self.face([b, c, c + Vec3::Y, b + Vec3::Y], PosZ, false)?;
        for i in 0..steps {
            let lo = f32::from(i) / f32::from(steps);
            let hi = f32::from(i + 1) / f32::from(steps);
            let [a, b, c, d] = ring(hi, lo, hi);
            let [e, f, g, h] = ring(0.0, lo, hi);
            self.face([a, b, c, d], PosY, true)?;
            self.face([h + Vec3::Y * lo, e + Vec3::Y * lo, a, d], NegZ, false)?;
            self.face([e, f, b, a], NegX, false)?;
            self.face([g, h, d, c], PosX, false)?;
        }
        Ok(())
    }
}
fn ring(y: f32, z0: f32, z1: f32) -> [Vec3; 4] {
    [
        Vec3::new(0.0, y, z0),
        Vec3::new(0.0, y, z1),
        Vec3::new(1.0, y, z1),
        Vec3::new(1.0, y, z0),
    ]
}

/// Signed phase is reduced in double precision before adding chunk-local UVs.
pub fn uv_phase(origin: [f64; 3], axis: Vec3, scale: f32) -> f32 {
    (origin
        .into_iter()
        .zip(axis.to_array())
        .map(|(x, v)| x * f64::from(v))
        .sum::<f64>()
        * f64::from(scale))
    .fract() as f32
}
/// Emit a triangle fan, sharing equal positions across faces and signed zeros.
pub(crate) fn push_welded(
    polygon: &[Vec3],
    weld: &mut std::collections::BTreeMap<[u32; 3], u32>,
    vertices: &mut Vec<Vec3>,
    indices: &mut Vec<[u32; 3]>,
) {
    let mut first = 0;
    let mut previous = 0;
    for (i, &point) in polygon.iter().enumerate() {
        let key = point
            .to_array()
            .map(|x| if x == 0. { 0 } else { x.to_bits() });
        let current = *weld.entry(key).or_insert_with(|| {
            let id = vertices.len() as u32;
            vertices.push(point);
            id
        });
        if i == 0 {
            first = current;
        }
        if i >= 2 {
            indices.push([first, previous, current]);
        }
        previous = current;
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct NavBakeSourceGeometry {
    pub vertices: Vec<Vec3>,
    pub indices: Vec<[u32; 3]>,
}
#[derive(Clone, Debug, Default, PartialEq)]
pub struct WalkableSurfaceProduct {
    pub vertices: Vec<Vec3>,
    pub indices: Vec<[u32; 3]>,
}

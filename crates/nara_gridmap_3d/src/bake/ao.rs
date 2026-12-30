use super::*;

pub(super) const FACTORS: [f32; 4] = [0.35, 0.60, 0.80, 1.0];

/// Sample the outside layer of a face. The two triangles incident on a
/// corner in the opposing mask share that corner's bit pair. Offsetting
/// along a tangent swaps the corresponding high/low bit in the sample.
pub(super) fn level(
    s: &ResolvedChunkSnapshot,
    outside: [i32; 3],
    face: CubeFace,
    unit: Vec3,
) -> u8 {
    let [u, v] = match face {
        CubeFace::PosX | CubeFace::NegX => [2, 1],
        CubeFace::PosY | CubeFace::NegY => [0, 2],
        CubeFace::PosZ | CubeFace::NegZ => [0, 1],
    };
    let high_u = unit[u] >= 0.5;
    let high_v = unit[v] >= 0.5;
    let sample = |du: bool, dv: bool| {
        let mut q = outside;
        if du {
            q[u] += if high_u { 1 } else { -1 };
        }
        if dv {
            q[v] += if high_v { 1 } else { -1 };
        }
        let (mask, solid) = facing_mask(s, q, face);
        let bits = match (high_u ^ du, high_v ^ dv) {
            (false, false) => 0x81,
            (true, false) => 0x06,
            (true, true) => 0x18,
            (false, true) => 0x60,
        };
        solid && mask.occlusion_in & bits != 0
    };
    let a = sample(true, false);
    let b = sample(false, true);
    if a && b {
        0
    } else {
        3 - u8::from(a) - u8::from(b) - u8::from(sample(true, true))
    }
}

/// Average the four corners at the foot of the anchor, sampling the
/// surrounding cells at anchor height rather than the support below it.
pub(super) fn ambient(s: &ResolvedChunkSnapshot, p: GridCellCoord) -> f32 {
    [Vec3::ZERO, Vec3::X, Vec3::Z, Vec3::X + Vec3::Z]
        .into_iter()
        .map(|v| FACTORS[level(s, p.local(), CubeFace::PosY, v) as usize])
        .sum::<f32>()
        * 0.25
}

#[cfg(test)]
mod tests {
    use super::*;
    use GridCellCoord as P;

    fn center_mesh(
        shape: GridBlockShape,
        orientation: GridOrientation,
        bits: u8,
        blocker: GridPaletteEntry,
    ) -> MeshAsset {
        let id = PaletteId::new(1).unwrap();
        let mut palette = GridCellPalette::new();
        palette
            .insert(GridPaletteEntry::new(id, "center", shape))
            .unwrap();
        let other = GridCellValue::new(blocker.id);
        palette.insert(blocker).unwrap();
        let mut map = GridMap3d::new(Vec3::ONE, GridTopology::Cube, palette).unwrap();
        let mut patch = GridMap3dPatch::new();
        patch
            .set_cell(
                &map,
                P::default(),
                GridCellValue {
                    orientation,
                    ..GridCellValue::new(id)
                },
            )
            .unwrap();
        // All three blockers are across signed chunk boundaries. Only the
        // center cell is rendered in the selected snapshot.
        for (bit, x, z) in [(1, -1, 0), (2, 0, -1), (4, -1, -1)] {
            if bits & bit != 0 {
                patch.set_cell(&map, P::new(x, 1, z), other).unwrap();
            }
        }
        patch.apply(&mut map).unwrap();
        bake_chunk(&map.snapshot(GridChunkCoord::default()).unwrap())
            .unwrap()
            .mesh
            .unwrap()
            .mesh
    }
    fn solid() -> GridPaletteEntry {
        GridPaletteEntry::new(PaletteId::new(2).unwrap(), "blocker", GridBlockShape::Solid)
    }

    #[test]
    fn halo_truth_table_and_rotated_diagonal() {
        for (bits, expected) in [1., 0.8, 0.8, 0.35, 0.8, 0.6, 0.6, 0.35]
            .into_iter()
            .enumerate()
        {
            let mesh = center_mesh(
                GridBlockShape::Solid,
                GridOrientation::IDENTITY,
                bits as u8,
                solid(),
            );
            assert_eq!(
                mesh.attributes().colors.as_ref().unwrap()[4],
                Vec3::ONE.extend(expected)
            );
        }
        for yaw in Yaw4::ALL {
            for mirror in [false, true] {
                let r = GridOrientation::from_yaw4(yaw).with_mirror_x(mirror);
                let mesh = center_mesh(GridBlockShape::Solid, r, 3, solid());
                let mut count = 0;
                for tri in mesh.draw_triangles() {
                    let points = tri.map(|i| mesh.positions()[i as usize]);
                    if points.iter().all(|v| v.y == 1.) {
                        count += 1;
                        assert!(
                            points.contains(&(Vec3::Y + Vec3::X))
                                && points.contains(&(Vec3::Y + Vec3::Z))
                        );
                        assert!((points[1] - points[0]).cross(points[2] - points[0]).y > 0.);
                    }
                }
                assert_eq!(count, 2);
            }
        }
    }

    #[test]
    fn partial_masks_solidity_and_nonplanar_corner_tops() {
        for (solid_collider, mask, expected) in
            [(false, 255, 1.), (true, 0x81, 1.), (true, 0x06, 0.8)]
        {
            let mut entry = solid();
            entry.solid_collider = solid_collider;
            entry
                .occlusion
                .set_cube([0; 3], [FaceOcclusionMask::exact(mask); 6]);
            let mesh = center_mesh(GridBlockShape::Solid, GridOrientation::IDENTITY, 1, entry);
            assert_eq!(mesh.attributes().colors.as_ref().unwrap()[4].w, expected);
        }
        for (shape, expected) in [
            (GridBlockShape::CornerInner, 2. / 3.),
            (GridBlockShape::CornerOuter, 1. / 3.),
        ] {
            let mesh = center_mesh(shape, GridOrientation::IDENTITY, 3, solid());
            let volume: f32 = mesh
                .draw_triangles()
                .map(|tri| {
                    let [a, b, c] = tri.map(|i| mesh.positions()[i as usize]);
                    a.dot(b.cross(c)) / 6.
                })
                .sum();
            assert!((volume - expected).abs() < 1e-6);
        }
    }
}

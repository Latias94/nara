use super::*;
use FaceOcclusionMask as Mask;
use std::collections::BTreeSet;
#[test]
fn packed_bits_and_invalid_words() {
    assert_eq!(size_of::<PackedCell>(), 4);
    assert_eq!(size_of::<Option<PaletteId>>(), 2);
    assert_eq!(size_of::<[PackedCell; CHUNK_VOLUME]>(), 16384);
    assert!(PaletteId::new(0).is_none() && PaletteId::new(65535).is_none());
    let v = V {
        palette_id: pid(65534),
        orientation: GridOrientation::from_raw_cube(55).unwrap(),
        flags: CellFlags::from_bits(3).unwrap(),
        layer: 255,
    };
    let cell = PackedCell::anchor(v);
    assert_eq!(cell.raw(), 0xfff7fffe);
    assert_eq!(cell.value(), Some(v));
    assert!(PackedCell::from_raw(cell.raw(), GridTopology::HexFlatPrism).is_none());
    for raw in [65536, 65535, 0x8000ffff, 0x00180001] {
        assert!(PackedCell::from_raw(raw, GridTopology::Cube).is_none())
    }
    for x in -17..=16 {
        for y in -17..=16 {
            for z in -17..=16 {
                let p = [x, y, z];
                let c = PackedCell::follower(p, true);
                assert_eq!(
                    c.is_some(),
                    p != [0; 3] && p.iter().all(|n| (-16..=15).contains(n))
                );
                if let Some(c) = c {
                    assert_eq!(
                        c.kind(),
                        CellKind::Follower {
                            offset: p,
                            blocks_los_hint: true
                        }
                    );
                    assert_eq!(PackedCell::from_raw(c.raw(), GridTopology::Cube), Some(c));
                }
            }
        }
    }
}
#[test]
fn group_tables_faces_and_vox_bytes() {
    use GridTopology::*;
    for t in [Cube, HexPointyPrism, HexFlatPrism] {
        let all: Vec<_> = GridOrientation::all(t).collect();
        let n = all.len();
        assert_eq!(n, if t == Cube { 48 } else { 24 });
        let mut seen = BTreeSet::new();
        let mut table = vec![vec![0; n]; n];
        for raw in 0..=255 {
            assert_eq!(
                GridOrientation::decode(t, raw).is_some(),
                raw & !32 < (n / 2) as u8
            )
        }
        for (i, &a) in all.iter().enumerate() {
            let inv = a.inverse(t).unwrap();
            assert!(seen.insert(a.transform_offset(t, [2, 3, 7]).unwrap()));
            assert_eq!(a.compose(inv, t), Some(GridOrientation::IDENTITY));
            assert_eq!(inv.compose(a, t), Some(GridOrientation::IDENTITY));
            if t == Cube {
                assert_eq!(
                    GridOrientation::from_vox_rotation(a.to_vox_rotation()),
                    Some(a)
                );
                for face in CubeFace::ALL {
                    let f = a.rotate_cube_face(face);
                    assert_eq!(inv.rotate_cube_face(f), face);
                    for bit in 0..8 {
                        let m = Mask::exact(1 << bit);
                        assert_eq!(m.rotate_cube(face, a).rotate_cube(f, inv), m);
                    }
                }
            } else {
                for face in HexFace::ALL {
                    let f = a.rotate_hex_face(t, face).unwrap();
                    for bit in 0..if face as usize >= 6 { 6 } else { 8 } {
                        let m = Mask::exact(1 << bit);
                        let b = m.rotate_hex(face, a, t).unwrap();
                        assert_eq!(b.rotate_hex(f, inv, t), Some(m));
                        assert_eq!(b.align_opposite_hex(f).align_opposite_hex(f.opposite()), b);
                    }
                }
            }
            for (j, &b) in all.iter().enumerate() {
                let product = a.compose(b, t).unwrap();
                assert_eq!(
                    product.determinant_sign(),
                    a.determinant_sign() * b.determinant_sign()
                );
                assert_eq!(
                    product.transform_offset(t, [1, 3, 5]),
                    a.transform_offset(t, b.transform_offset(t, [1, 3, 5]).unwrap())
                );
                table[i][j] = all.iter().position(|&p| p == product).unwrap();
            }
        }
        for i in 0..n {
            for j in 0..n {
                for k in 0..n {
                    assert_eq!(table[table[i][j]][k], table[i][table[j][k]]);
                }
            }
        }
    }
    assert_eq!(
        (0..=255)
            .filter_map(GridOrientation::from_vox_rotation)
            .count(),
        48
    );
    assert_eq!(GridOrientation::IDENTITY.to_vox_rotation(), 4);
    assert_eq!(
        GridOrientation::from_yaw4(Yaw4::Rot90).rotate_cube_face(PosZ),
        PosX
    );
}
#[test]
fn palette_admission_checks_all_orientations() {
    for f in [0., -1., f32::NAN, f32::INFINITY] {
        assert!(GridMap3d::new(Vec3::splat(f), GridTopology::Cube, palette()).is_err());
        for s in [
            Slab { height: f },
            BridgeDeck { thickness: f },
            Stairs { steps: 0 },
        ] {
            assert!(
                GridPaletteEntry::new(pid(1), "bad", s)
                    .validate(GridTopology::Cube)
                    .is_err()
            );
        }
    }
    let mut gate = GridPaletteEntry::new(pid(1), "gate", Solid);
    gate.footprint = [16, 1, 16];
    assert!(gate.validate(GridTopology::Cube).is_ok());
    for t in [GridTopology::HexPointyPrism, GridTopology::HexFlatPrism] {
        assert!(
            GridCellPalette::for_topology(t)
                .insert(gate.clone())
                .is_err()
        );
        assert_eq!(
            GridOrientation::from_raw_hex(1)
                .unwrap()
                .transform_offset(t, [15, 0, 15]),
            Some([30, 0, -15])
        );
    }
}
#[test]
fn geometric_octant_oracle() {
    let thin = Mask::for_shape(Slab { height: 0.4 }, PosX);
    let half = Mask::for_shape(Slab { height: 0.5 }, PosX);
    assert!(!thin.culled_by(thin) && !thin.culled_by(Mask::EMPTY) && half.culled_by(half));
    assert_eq!(thin.occlusion_in, 0);
    // Sample open triangles independently of the mask derivation.
    for shape in [
        Solid,
        Slab { height: 0.3 },
        Slab { height: 0.4 },
        Slab { height: 0.5 },
        Slab { height: 0.8 },
        Slope,
        BridgeDeck { thickness: 0.3 },
        CornerInner,
        CornerOuter,
        Stairs { steps: 2 },
        Stairs { steps: 3 },
        Stairs { steps: 4 },
        Stairs { steps: 5 },
    ] {
        for f in CubeFace::ALL {
            let mut hit = 0u8;
            let mut miss = 0u8;
            let polygons = unit_geometry(shape).unwrap();
            for i in 0..40 {
                for j in 0..40 {
                    let u = (i as f32 + 0.27) / 40.;
                    let v = (j as f32 + 0.43) / 40.;
                    let bit = match (u > 0.5, v > 0.5) {
                        (false, false) => {
                            if u > v {
                                0
                            } else {
                                7
                            }
                        }
                        (true, false) => {
                            if u + v < 1. {
                                1
                            } else {
                                2
                            }
                        }
                        (true, true) => {
                            if u > v {
                                3
                            } else {
                                4
                            }
                        }
                        (false, true) => {
                            if u + v > 1. {
                                5
                            } else {
                                6
                            }
                        }
                    };
                    let k = if (f as usize).is_multiple_of(2) {
                        1.
                    } else {
                        0.
                    };
                    let p = match f {
                        PosX | NegX => Vec3::new(k, v, u),
                        PosY | NegY => Vec3::new(u, k, v),
                        _ => Vec3::new(u, v, k),
                    };
                    let n = Vec3::from_array(f.offset().map(|x| x as f32));
                    let inside = polygons
                        .iter()
                        .filter(|q| q.boundary && q.face == f)
                        .any(|q| {
                            let vs = &q.vertices;
                            (0..vs.len()).all(|a| {
                                (vs[(a + 1) % vs.len()] - vs[a]).cross(p - vs[a]).dot(n) >= 0.
                            })
                        });
                    if inside {
                        hit |= 1 << bit
                    } else {
                        miss |= 1 << bit
                    }
                }
            }
            assert_eq!(
                Mask::for_shape(shape, f),
                Mask {
                    coverage_out: hit,
                    occlusion_in: !miss
                },
                "{shape:?} {f:?}"
            );
        }
    }
}
#[test]
fn lattice_embedding_and_hex_followers() {
    let size = Vec3::new(2., 3., 4.);
    for t in [
        GridTopology::Cube,
        GridTopology::HexPointyPrism,
        GridTopology::HexFlatPrism,
    ] {
        for x in [i32::MIN, -17, -1, 0, 15, 16, i32::MAX] {
            let p = P::new(x, -7, 31);
            assert_eq!(
                t.cell_at_local(t.local_origin(p, size).unwrap(), size),
                Some(p)
            );
        }
        assert!(t.cell_at_local([f64::INFINITY, 0., 0.], size).is_none());
        if t == GridTopology::Cube {
            continue;
        }
        let mut m = GridMap3d::new(size, t, hex_palette(t)).unwrap();
        let p = P::new(-1, -1, 0);
        for orientation in GridOrientation::all(t) {
            let mut v = value(8);
            v.orientation = orientation;
            let receipt = GridMap3dPatch::new()
                .place_piece(&m, p, v, Reject)
                .unwrap()
                .apply(&mut m)
                .unwrap();
            for (q, _) in m.cells() {
                assert_eq!(m.anchor_at(q), Some((p, v)));
                let ResolvedCell::Occupied { local, .. } = m.resolve_cell(q) else {
                    panic!()
                };
                assert_eq!(
                    p.checked_add(
                        orientation
                            .transform_offset(t, local.map(i32::from))
                            .unwrap()
                    ),
                    Some(q)
                );
            }
            receipt.inverse.apply(&mut m).unwrap();
        }
    }
}

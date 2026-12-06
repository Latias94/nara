use super::*;

#[test]
fn wire_boxes_emit_only_unique_nonzero_edges() {
    for (extents, expected) in [
        (Vec3::ONE, 12),
        (Vec3::new(1.0, 1.0, 0.0), 4),
        (Vec3::X, 1),
        (Vec3::ZERO, 0),
    ] {
        let mut lines = Vec::new();
        SpatialDiffPrimitive::Bounds {
            before: None,
            after: Some(SpatialDiffBounds::AxisAligned(
                Aabb3d::new(Vec3::ZERO, extents).unwrap(),
            )),
            status: SpatialDiffStatus::Added,
        }
        .append_lines(&mut lines);
        assert_eq!(lines.len(), expected);
        for (index, &(from, to, _)) in lines.iter().enumerate() {
            assert_ne!(from, to);
            assert!(!lines[..index].iter().any(
                |&(start, end, _)| (start == from && end == to) || (start == to && end == from)
            ));
        }
    }
}

#[test]
fn geometry_preserves_view_key_bounds_displacement_and_anchor() {
    let before = SpatialDiffBounds::AxisAligned(Aabb3d::new(-Vec3::ONE, Vec3::ONE).unwrap());
    let offset = Vec3::new(3.0, 4.0, 5.0);
    let after = SpatialDiffBounds::Oriented {
        center: offset,
        half_extents: Vec3::new(2.0, 1.0, 0.5),
        rotation: Quat::from_rotation_z(std::f32::consts::FRAC_PI_2),
    };
    let packet = SpatialDiffOverlayPacket {
        view: RenderViewId(97),
        primitives: vec![
            SpatialDiffPrimitive::Bounds {
                before: Some(before),
                after: Some(after),
                status: SpatialDiffStatus::Moved,
            },
            SpatialDiffPrimitive::Displacement {
                from: Vec3::ZERO,
                to: offset,
                status: SpatialDiffStatus::Moved,
            },
            SpatialDiffPrimitive::Anchor {
                point: offset,
                radius: 0.25,
                status: SpatialDiffStatus::Conflict,
            },
            SpatialDiffPrimitive::Anchor {
                point: offset,
                radius: f32::NAN,
                status: SpatialDiffStatus::Conflict,
            },
        ],
    };
    let (view, lines) = packet.into_lines();
    assert_eq!(view, RenderViewId(97));
    assert_eq!(lines.len(), 24 + 5 + 3);
    assert_eq!(
        lines[0],
        (
            -Vec3::ONE,
            Vec3::new(1.0, -1.0, -1.0),
            SpatialDiffStatus::Moved.color(0.5)
        )
    );
    assert!((lines[12].0 - (offset + Vec3::new(1.0, -2.0, -0.5))).length() < 1e-5);
    assert_eq!((lines[24].0, lines[24].1), (Vec3::ZERO, offset));
    assert_eq!(
        (lines[29].0, lines[29].1),
        (offset - Vec3::X * 0.25, offset + Vec3::X * 0.25)
    );
}

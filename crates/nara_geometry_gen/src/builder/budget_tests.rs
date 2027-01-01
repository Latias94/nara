use super::*;
fn grid(n: u32) -> MeshBuilder3d {
    let mut b = MeshBuilder3d::new();
    b.push_grid(n, n, |x, y| {
        (
            Vec3::new(x as f32 / n as f32, y as f32 / n as f32, 0.),
            Vec3::Z,
            Vec2::ZERO,
        )
    })
    .unwrap();
    b
}
#[test]
fn large_planar_ao_needs_no_candidates() {
    let mut b = grid(256);
    let count = b.vertices.len();
    assert!(b.bake_vertex_ao_with_budget(2., count - 1).is_err());
    b.bake_vertex_ao_with_budget(2., count).unwrap();
    assert!(b.vertices.iter().all(|v| v.color == Some(Vec4::ONE)));
}
#[test]
fn rejected_ao_keeps_all_vertex_colors() {
    let mut b = grid(2);
    b.vertices[4].position.z = 0.5;
    b.vertices[0].color = Some(Vec4::splat(0.25));
    let before = b.vertices.clone();
    assert!(matches!(
        b.bake_vertex_ao_with_budget(2., 1),
        Err(GeometryGenError::Capacity("AO candidates"))
    ));
    assert_eq!(b.vertices, before);
}
#[test]
fn flat_expansion_rejected_before_mutation() {
    let mut b = grid(1023);
    assert!(matches!(
        b.recompute_flat_normals(),
        Err(GeometryGenError::Capacity(_))
    ));
    assert_eq!(b.vertices.len(), MAX_VERTICES);
    assert_eq!(b.indices.len(), 1023 * 1023 * 6);
}
#[test]
fn coincident_distinct_uvs_skip_comparisons() {
    let mut b = MeshBuilder3d::new();
    for i in 0..4096 {
        b.push_vertex(Vec3::ZERO, Vec3::Z, Vec2::X * i as f32, None)
            .unwrap();
    }
    assert_eq!(b.weld_with_budget(0.1, 0).unwrap(), 0);
    b.push_vertex(Vec3::ZERO, Vec3::Z, Vec2::ZERO, None)
        .unwrap();
    assert!(matches!(
        b.weld_with_budget(0.1, 0),
        Err(GeometryGenError::Capacity(_))
    ));
    assert_eq!(b.vertices.len(), 4097);
}
#[test]
fn identity_deform_preserves_periodic_seams() {
    let mut b = crate::cylinder_between(Vec3::ZERO, Vec3::Y, 1., 1., 6, false).unwrap();
    crate::deform_positions(&mut b, |p, _, _| p, true).unwrap();
    assert_eq!(b.seams.len(), 2);
    for &(i, j) in &b.seams {
        assert_eq!(b.vertices[i as usize].normal, b.vertices[j as usize].normal);
    }
}

#[test]
fn splitting_a_torus_along_u_preserves_both_v_seams() {
    let steps = 8;
    let mut mesh = crate::parametric_grid(steps, steps, true, true, |u, v| {
        let (su, cu) = (u * std::f32::consts::TAU).sin_cos();
        let (sv, cv) = (v * std::f32::consts::TAU).sin_cos();
        Vec3::new((3. + cv) * cu, (3. + cv) * su, sv)
    })
    .unwrap();
    crate::deform_positions(
        &mut mesh,
        |position, _, uv| position + if uv.x == 1. { Vec3::Z } else { Vec3::ZERO },
        true,
    )
    .unwrap();
    mesh.recompute_tangents().unwrap();
    let row = (steps + 1) as usize;
    let last = steps as usize * row;
    for column in [0, steps as usize] {
        let first = mesh.vertices[column];
        let second = mesh.vertices[last + column];
        assert_eq!(first.position, second.position);
        assert_eq!(first.normal, second.normal);
        let tangents = mesh.tangents.as_ref().unwrap();
        assert_eq!(tangents[column], tangents[last + column]);
    }
    assert_ne!(mesh.vertices[0].position, mesh.vertices[row - 1].position);
}

#[test]
fn mirrored_uv_splits_preserve_full_mesh_on_capacity_error() {
    let mut mesh = grid(1);
    mesh.set_uv1(|_, _| Vec2::ONE);
    mesh.set_vertex_colors(|_, _| Vec4::splat(0.25));
    mesh.vertices.resize(MAX_VERTICES, mesh.vertices[0]);
    mesh.uv1
        .as_mut()
        .unwrap()
        .resize(MAX_VERTICES, Some(Vec2::ONE));
    mesh.seams.push((0, 4));
    let uv = |index, position: Vec3| {
        if index == 2 {
            Vec2::X
        } else {
            position.truncate()
        }
    };
    let before = mesh.clone();
    assert!(matches!(
        mesh.try_set_uv0(uv),
        Err(GeometryGenError::Capacity(_))
    ));
    assert_eq!(mesh.vertices, before.vertices);
    assert_eq!(mesh.indices, before.indices);
    assert_eq!(mesh.face_groups, before.face_groups);
    assert_eq!(mesh.uv1, before.uv1);
    assert_eq!(mesh.aux, before.aux);
    assert_eq!(mesh.tangents, before.tangents);
    assert_eq!(mesh.seams, before.seams);
}

#[test]
fn build_rechecks_faces_even_with_cached_tangents() {
    let mut m = grid(1);
    m.recompute_tangents().unwrap();
    m.indices[1] = m.indices[0];
    assert!(matches!(
        m.build(),
        Err(GeometryGenError::DegenerateTriangle(0))
    ));
}

#[test]
fn invalid_late_attributes_leave_both_streams_intact() {
    let mut m = grid(1);
    m.set_vertex_colors(|_, _| Vec4::ONE)
        .set_uv1(|_, _| Vec2::splat(-2.));
    for invalid in [f32::NAN, -0.1, 1.01, f32::INFINITY] {
        assert!(
            m.try_set_vertex_colors(|i, _| if i == 3 {
                Vec4::splat(invalid)
            } else {
                Vec4::ZERO
            })
            .is_err()
        );
    }
    assert!(
        m.try_set_uv1(|i, _| if i == 3 { Vec2::NAN } else { Vec2::ZERO })
            .is_err()
    );
    m.set_uv1(|_, _| Vec2::INFINITY)
        .set_vertex_colors(|_, _| Vec4::NEG_ONE);
    let mesh = m.build().unwrap();
    assert_eq!(
        mesh.attributes().colors.as_deref().unwrap(),
        &[Vec4::ONE; 4]
    );
    assert_eq!(
        mesh.attributes().tex_coords_1.as_deref().unwrap(),
        &[Vec2::splat(-2.); 4]
    );
}

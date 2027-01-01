use super::*;

pub(super) fn thin_box_trimesh(he: Vec3) -> Result<Shape3d, PhysicsError3d> {
    let (x, y, z) = (he.x, he.y, he.z);
    let vertices = vec![
        BxVec3::new(-x, -y, -z),
        BxVec3::new(x, -y, -z),
        BxVec3::new(x, y, -z),
        BxVec3::new(-x, y, -z),
        BxVec3::new(-x, -y, z),
        BxVec3::new(x, -y, z),
        BxVec3::new(x, y, z),
        BxVec3::new(-x, y, z),
    ];
    let indices = vec![
        [0, 3, 2],
        [0, 2, 1],
        [4, 5, 6],
        [4, 6, 7],
        [0, 1, 5],
        [0, 5, 4],
        [3, 7, 6],
        [3, 6, 2],
        [0, 4, 7],
        [0, 7, 3],
        [1, 2, 6],
        [1, 6, 5],
    ];
    let mesh =
        TriMesh3d::try_new(vertices, indices).map_err(|_| PhysicsError3d::InvalidCollider)?;
    Ok(Shape3d::TriMesh(Arc::new(mesh)))
}

#[inline]
pub(crate) fn to_bx_vec3(v: Vec3) -> BxVec3 {
    BxVec3::new(v.x, v.y, v.z)
}

#[inline]
pub(crate) fn from_bx_vec3(v: BxVec3) -> Vec3 {
    Vec3::new(v.x, v.y, v.z)
}

#[inline]
pub(crate) fn to_bx_quat(q: Quat) -> BxQuat {
    let n = normalize_rotation(q);
    BxQuat::from_xyzw(n.x, n.y, n.z, n.w)
}

#[inline]
pub(crate) fn from_bx_quat(q: BxQuat) -> Quat {
    Quat::from_xyzw(q.x, q.y, q.z, q.w)
}

#[inline]
pub(crate) fn to_bx_tf3(pose: PhysicsPose3d) -> Result<Transform3, PhysicsError3d> {
    if !pose.translation.is_finite() || !pose.rotation.is_finite() {
        return Err(PhysicsError3d::InvalidPose);
    }
    Ok(Transform3 {
        p: to_bx_vec3(pose.translation),
        q: to_bx_quat(pose.rotation),
    })
}

#[inline]
pub(crate) fn to_bx_pose3(pose: PhysicsPose3d) -> Result<BodyPose3d, PhysicsError3d> {
    let tf = to_bx_tf3(pose)?;
    Ok(BodyPose3d::new(tf.p, tf.q))
}

#[inline]
pub(crate) fn from_bx_pose3(pose: BodyPose3d) -> PhysicsPose3d {
    PhysicsPose3d::new(from_bx_vec3(pose.p), from_bx_quat(pose.q))
}

#[inline]
pub(crate) fn from_bx_tf3(tf: Transform3) -> PhysicsPose3d {
    PhysicsPose3d::new(from_bx_vec3(tf.p), from_bx_quat(tf.q))
}

#[inline]
pub(crate) fn compose_tf3(parent: Transform3, local: Transform3) -> Transform3 {
    Transform3 {
        p: parent.p + parent.q.rotate(local.p),
        q: (parent.q * local.q).normalize(),
    }
}

#[inline]
pub(super) fn inverse_tf3(tf: Transform3) -> Transform3 {
    let q_inv = tf.q.conjugate();
    Transform3 {
        p: q_inv.rotate(-tf.p),
        q: q_inv,
    }
}

#[inline]
pub(super) fn sym_mat3_finite(i: SymMat3) -> bool {
    i.xx.is_finite()
        && i.yy.is_finite()
        && i.zz.is_finite()
        && i.xy.is_finite()
        && i.xz.is_finite()
        && i.yz.is_finite()
}

/// Scale-aware positive-definite & invertible inertia check matching Baryx's solver requirements
/// without introducing a dimensionful floor that distorts small bodies.
pub(super) fn valid_inertia(inertia: SymMat3) -> bool {
    if !sym_mat3_finite(inertia) || !inertia.is_positive_definite_f64() {
        return false;
    }
    let inv = inertia.inverse_or_zero();
    sym_mat3_finite(inv) && inv.xx > 0.0 && inv.yy > 0.0 && inv.zz > 0.0
}

pub(super) fn invert_spd_sym_mat3_scale_aware(i: SymMat3) -> Option<Mat3> {
    if !sym_mat3_finite(i) || !i.is_positive_definite_f64() {
        return None;
    }
    let scale = f64::from(i.xx.abs().max(i.yy.abs()).max(i.zz.abs()));
    if !(scale.is_finite() && scale > 0.0) {
        return None;
    }
    let inv_s = 1.0 / scale;
    let a = f64::from(i.xx) * inv_s;
    let b = f64::from(i.xy) * inv_s;
    let c = f64::from(i.xz) * inv_s;
    let d = f64::from(i.yy) * inv_s;
    let e = f64::from(i.yz) * inv_s;
    let f = f64::from(i.zz) * inv_s;
    let c00 = d * f - e * e;
    let c01 = -(b * f - c * e);
    let c02 = b * e - c * d;
    let c11 = a * f - c * c;
    let c12 = -(a * e - b * c);
    let c22 = a * d - b * b;
    let det = a * c00 + b * c01 + c * c02;
    if !(det.is_finite() && det > 1.0e-12) {
        return None;
    }
    let k = inv_s / det;
    let out = Mat3::from_cols(
        Vec3::new((c00 * k) as f32, (c01 * k) as f32, (c02 * k) as f32),
        Vec3::new((c01 * k) as f32, (c11 * k) as f32, (c12 * k) as f32),
        Vec3::new((c02 * k) as f32, (c12 * k) as f32, (c22 * k) as f32),
    );
    out.is_finite().then_some(out)
}

#[inline]
pub(super) fn to_bx_filter(groups: CollisionGroups3d) -> CollisionFilter {
    CollisionFilter::new(groups.memberships.0, groups.filters.0)
}

#[inline]
pub(super) fn to_bx_locked_axes(locks: LockedAxes3d) -> BxLockedAxes3d {
    let mut bits = 0u8;
    if locks.lock_translation_x {
        bits |= BxLockedAxes3d::LOCK_LIN_X.0;
    }
    if locks.lock_translation_y {
        bits |= BxLockedAxes3d::LOCK_LIN_Y.0;
    }
    if locks.lock_translation_z {
        bits |= BxLockedAxes3d::LOCK_LIN_Z.0;
    }
    if locks.lock_rotation_x {
        bits |= BxLockedAxes3d::LOCK_ANG_X.0;
    }
    if locks.lock_rotation_y {
        bits |= BxLockedAxes3d::LOCK_ANG_Y.0;
    }
    if locks.lock_rotation_z {
        bits |= BxLockedAxes3d::LOCK_ANG_Z.0;
    }
    BxLockedAxes3d(bits)
}

pub(super) fn positive_vector(value: Vec3) -> bool {
    value.is_finite() && value.min_element() > 0.0
}

/// Validated `baryx-3d` representation of a single [`Collider3d`].
#[derive(Clone, Debug)]
pub(crate) struct BaryxShape3d {
    pub(crate) shape: Shape3d,
    /// Local offset relative to the authored collider frame (nonzero for centered `HeightField3d`).
    pub(crate) local_offset: Transform3,
}

pub(super) fn validate_shape_3d_pose(
    shape: &Shape3d,
    tf: Transform3,
) -> Result<(), PhysicsError3d> {
    let bounds = shape.world_aabb(tf);
    let extents = bounds.max - bounds.min;
    let center = (bounds.min + bounds.max) * 0.5;
    let required_axes = if matches!(shape, Shape3d::TriMesh(_) | Shape3d::HeightField(_)) {
        2
    } else {
        3
    };
    let positive_axes =
        u32::from(extents.x > 0.0) + u32::from(extents.y > 0.0) + u32::from(extents.z > 0.0);
    if bounds.min.is_finite()
        && bounds.max.is_finite()
        && center.is_finite()
        && nara_physics::has_finite_squared_length([extents.x, extents.y, extents.z])
        && extents.x >= 0.0
        && extents.y >= 0.0
        && extents.z >= 0.0
        && positive_axes >= required_axes
    {
        Ok(())
    } else {
        Err(PhysicsError3d::InvalidCollider)
    }
}

impl BaryxShape3d {
    pub(crate) fn from_collider(collider: &Collider3d) -> Result<Self, PhysicsError3d> {
        Self::from_collider_inner(collider, false)
    }

    pub(crate) fn from_collider_for_static(collider: &Collider3d) -> Result<Self, PhysicsError3d> {
        Self::from_collider_inner(collider, true)
    }

    pub(crate) fn from_mesh_bounds_collider(collider: &Collider3d) -> Result<Self, PhysicsError3d> {
        Self::from_collider_inner(collider, true)
    }

    fn from_collider_inner(
        collider: &Collider3d,
        allow_thin_box_trimesh: bool,
    ) -> Result<Self, PhysicsError3d> {
        let (shape, local_offset) = match collider {
            Collider3d::Cuboid { half_extents } => {
                if !positive_vector(*half_extents) {
                    return Err(PhysicsError3d::InvalidCollider);
                }
                if allow_thin_box_trimesh && half_extents.min_element() < MIN_BARYX_HALF_EXTENT {
                    (thin_box_trimesh(*half_extents)?, Transform3::IDENTITY)
                } else {
                    let b = Box3d::try_new(to_bx_vec3(*half_extents))
                        .map_err(|_| PhysicsError3d::InvalidCollider)?;
                    (Shape3d::Box(b), Transform3::IDENTITY)
                }
            }
            Collider3d::Sphere { radius } => {
                if !positive_finite(*radius) {
                    return Err(PhysicsError3d::InvalidCollider);
                }
                let s = Sphere3d::try_new(*radius).map_err(|_| PhysicsError3d::InvalidCollider)?;
                (Shape3d::Sphere(s), Transform3::IDENTITY)
            }
            Collider3d::CapsuleY {
                half_height,
                radius,
            } => {
                if !positive_finite(*half_height) || !positive_finite(*radius) {
                    return Err(PhysicsError3d::InvalidCollider);
                }
                let c = Capsule3d::try_vertical(*half_height, *radius)
                    .map_err(|_| PhysicsError3d::InvalidCollider)?;
                (Shape3d::Capsule(c), Transform3::IDENTITY)
            }
            Collider3d::CylinderY {
                half_height,
                radius,
            } => {
                if !positive_finite(*half_height) || !positive_finite(*radius) {
                    return Err(PhysicsError3d::InvalidCollider);
                }
                let c = Cylinder3d::try_new(*half_height, *radius)
                    .map_err(|_| PhysicsError3d::InvalidCollider)?;
                (Shape3d::Cylinder(c), Transform3::IDENTITY)
            }
            Collider3d::ConvexHull { points } => {
                if points.len() < 4 || !points.iter().all(|p| p.is_finite()) {
                    return Err(PhysicsError3d::InvalidCollider);
                }
                let bx_pts: Vec<BxVec3> = points.iter().copied().map(to_bx_vec3).collect();
                let hull = ConvexHull3d::try_from_points(&bx_pts, 0.0)
                    .map_err(|_| PhysicsError3d::InvalidCollider)?;
                (Shape3d::ConvexHull(Arc::new(hull)), Transform3::IDENTITY)
            }
            Collider3d::TriMesh { vertices, indices } => {
                if indices.is_empty()
                    || u32::try_from(indices.len()).is_err()
                    || vertices.iter().any(|v| !v.is_finite())
                {
                    return Err(PhysicsError3d::InvalidCollider);
                }
                for &[a, b, c] in indices.iter() {
                    let [Some(va), Some(vb), Some(vc)] =
                        [a, b, c].map(|i| vertices.get(i as usize).copied())
                    else {
                        return Err(PhysicsError3d::InvalidCollider);
                    };
                    if !positive_finite((vb - va).cross(vc - va).length_squared()) {
                        return Err(PhysicsError3d::InvalidCollider);
                    }
                }
                let bx_verts: Vec<BxVec3> = vertices.iter().copied().map(to_bx_vec3).collect();
                let mesh = TriMesh3d::try_new(bx_verts, indices.to_vec())
                    .map_err(|_| PhysicsError3d::InvalidCollider)?;
                (Shape3d::TriMesh(Arc::new(mesh)), Transform3::IDENTITY)
            }
            Collider3d::Heightfield {
                holes,
                rows,
                columns,
                heights,
                scale,
            } => {
                if *rows < 2
                    || *columns < 2
                    || rows.checked_mul(*columns) != Some(heights.len())
                    || u32::try_from(heights.len()).is_err()
                    || !positive_vector(*scale)
                    || heights.iter().any(|h| !(h * scale.y).is_finite())
                {
                    return Err(PhysicsError3d::InvalidCollider);
                }
                let cells = (rows - 1) * (columns - 1);
                if holes
                    .as_ref()
                    .is_some_and(|mask| mask.len() != cells.div_ceil(8))
                {
                    return Err(PhysicsError3d::InvalidCollider);
                }
                let triangles = cells.checked_mul(2);
                if triangles.is_none_or(|count| u32::try_from(count).is_err()) {
                    return Err(PhysicsError3d::InvalidCollider);
                }
                // Baryx HeightField3d uses per-cell spacing and (0, 0) corner origin.
                // Nara Heightfield uses full X/Z spans centered at local (0, 0).
                let cell_scale = BxVec3::new(
                    scale.x / (*columns - 1) as f32,
                    scale.y,
                    scale.z / (*rows - 1) as f32,
                );
                let field = HeightField3d::try_new(
                    *rows as u32,
                    *columns as u32,
                    cell_scale,
                    heights.to_vec(),
                    holes
                        .as_deref()
                        .and_then(|mask| {
                            Collider3d::canonical_heightfield_holes(*rows, *columns, mask)
                        })
                        .map(std::borrow::Cow::into_owned),
                    None,
                )
                .map_err(|_| PhysicsError3d::InvalidCollider)?
                .with_back_face_mode(BackFaceMode::CollideWithBackFaces);
                let local_offset = Transform3 {
                    p: BxVec3::new(-0.5 * scale.x, 0.0, -0.5 * scale.z),
                    q: BxQuat::IDENTITY,
                };
                (Shape3d::HeightField(Arc::new(field)), local_offset)
            }
        };
        let built = Self {
            shape,
            local_offset,
        };
        built.validate_pose(Transform3::IDENTITY)?;
        if !matches!(built.shape, Shape3d::TriMesh(_) | Shape3d::HeightField(_)) {
            let mp = built.shape.mass_properties(1.0);
            if !positive_finite(mp.mass)
                || !(1.0 / mp.mass).is_finite()
                || !mp.center.is_finite()
                || !valid_inertia(mp.inertia)
            {
                return Err(PhysicsError3d::InvalidCollider);
            }
        }
        Ok(built)
    }

    pub(crate) fn validate_pose(&self, tf: Transform3) -> Result<(), PhysicsError3d> {
        validate_shape_3d_pose(&self.shape, compose_tf3(tf, self.local_offset))
    }

    pub(super) fn shape_mass(shape: &Shape3d, tf: Transform3) -> (f32, Vec3, SymMat3) {
        let mp = shape.mass_properties(1.0);
        if mp.mass <= 0.0 || !mp.mass.is_finite() {
            return (0.0, Vec3::ZERO, SymMat3::default());
        }

        let com = from_bx_vec3(tf.p + tf.q.rotate(mp.center));
        let inertia = rotate_sym_mat3(mp.inertia, tf.q);
        (mp.mass, com, inertia)
    }
}

/// Validated `baryx-3d` representation of a [`crate::CompoundCollider3d`].
#[derive(Clone, Debug)]
pub(crate) struct BaryxCompound3d {
    pub(super) bounds: ColliderBounds,
    pub(crate) parts: Vec<(Transform3, Shape3d)>,
}

impl BaryxCompound3d {
    pub(crate) fn from_parts(
        parts: &[(PhysicsPose3d, Collider3d)],
    ) -> Result<Self, PhysicsError3d> {
        if parts.is_empty() || u32::try_from(parts.len()).is_err() {
            return Err(PhysicsError3d::InvalidCollider);
        }
        let mut expanded = Vec::with_capacity(parts.len());
        for (pose, part) in parts {
            if part.is_concave() {
                return Err(PhysicsError3d::InvalidCollider);
            }
            let tf = to_bx_tf3(*pose)?;
            let shape = BaryxShape3d::from_collider(part)?;
            shape.validate_pose(tf)?;
            expanded.push((compose_tf3(tf, shape.local_offset), shape.shape));
        }
        let mut bounds = expanded.iter().map(|(pose, shape)| shape.world_aabb(*pose));
        let mut local = bounds.next().ok_or(PhysicsError3d::InvalidCollider)?;
        for b in bounds {
            local.min = local.min.min(b.min);
            local.max = local.max.max(b.max);
        }
        let built = Self {
            bounds: ColliderBounds(local),
            parts: expanded,
        };
        let (mass, com, inertia) = built.unit_mass_properties(Transform3::IDENTITY);
        if !positive_finite(mass)
            || !(1.0 / mass).is_finite()
            || !com.is_finite()
            || !valid_inertia(inertia)
        {
            return Err(PhysicsError3d::InvalidCollider);
        }
        Ok(built)
    }

    pub(crate) fn unit_mass_properties(&self, local_offset: Transform3) -> (f32, Vec3, SymMat3) {
        let mut total_mass = 0.0f64;
        let mut weighted_com = Vec3::ZERO.as_dvec3();
        let mut part_props = Vec::with_capacity(self.parts.len());
        for (local, shape) in &self.parts {
            let mp = shape.mass_properties(1.0);
            let m = f64::from(mp.mass);
            if m > 0.0 && m.is_finite() {
                let tf = compose_tf3(local_offset, *local);
                let c = from_bx_vec3(tf.p + tf.q.rotate(mp.center)).as_dvec3();
                let rot_i = rotate_sym_mat3(mp.inertia, tf.q);
                total_mass += m;
                weighted_com += c * m;
                part_props.push((m, c, rot_i));
            }
        }
        if total_mass <= 0.0 {
            return (0.0, Vec3::ZERO, SymMat3::default());
        }
        let com = weighted_com / total_mass;
        let mut xx = 0.0f64;
        let mut yy = 0.0f64;
        let mut zz = 0.0f64;
        let mut xy = 0.0f64;
        let mut xz = 0.0f64;
        let mut yz = 0.0f64;
        for (m, c, rot_i) in part_props {
            let d = c - com;
            let d2 = d.length_squared();
            xx += f64::from(rot_i.xx) + m * (d2 - d.x * d.x);
            yy += f64::from(rot_i.yy) + m * (d2 - d.y * d.y);
            zz += f64::from(rot_i.zz) + m * (d2 - d.z * d.z);
            xy += f64::from(rot_i.xy) - m * d.x * d.y;
            xz += f64::from(rot_i.xz) - m * d.x * d.z;
            yz += f64::from(rot_i.yz) - m * d.y * d.z;
        }
        let inertia = SymMat3 {
            xx: xx as f32,
            yy: yy as f32,
            zz: zz as f32,
            xy: xy as f32,
            xz: xz as f32,
            yz: yz as f32,
        };
        (total_mass as f32, com.as_vec3(), inertia)
    }
}

pub(super) fn rotate_sym_mat3(inertia: SymMat3, q: BxQuat) -> SymMat3 {
    let dq = from_bx_quat(q).as_dquat();
    let r0 = dq * Vec3::X.as_dvec3();
    let r1 = dq * Vec3::Y.as_dvec3();
    let r2 = dq * Vec3::Z.as_dvec3();
    let r = [[r0.x, r1.x, r2.x], [r0.y, r1.y, r2.y], [r0.z, r1.z, r2.z]];
    let m = [
        [
            f64::from(inertia.xx),
            f64::from(inertia.xy),
            f64::from(inertia.xz),
        ],
        [
            f64::from(inertia.xy),
            f64::from(inertia.yy),
            f64::from(inertia.yz),
        ],
        [
            f64::from(inertia.xz),
            f64::from(inertia.yz),
            f64::from(inertia.zz),
        ],
    ];
    let mut rm = [[0.0f64; 3]; 3];
    for i in 0..3 {
        for j in 0..3 {
            rm[i][j] = r[i][0] * m[0][j] + r[i][1] * m[1][j] + r[i][2] * m[2][j];
        }
    }
    let mut out = [[0.0f64; 3]; 3];
    for i in 0..3 {
        for j in 0..3 {
            out[i][j] = rm[i][0] * r[j][0] + rm[i][1] * r[j][1] + rm[i][2] * r[j][2];
        }
    }
    SymMat3 {
        xx: out[0][0] as f32,
        yy: out[1][1] as f32,
        zz: out[2][2] as f32,
        xy: (0.5 * (out[0][1] + out[1][0])) as f32,
        xz: (0.5 * (out[0][2] + out[2][0])) as f32,
        yz: (0.5 * (out[1][2] + out[2][1])) as f32,
    }
}

pub(super) fn scale_sym_mat3(inertia: SymMat3, scale: f32) -> SymMat3 {
    let s = f64::from(scale);
    SymMat3 {
        xx: (f64::from(inertia.xx) * s) as f32,
        yy: (f64::from(inertia.yy) * s) as f32,
        zz: (f64::from(inertia.zz) * s) as f32,
        xy: (f64::from(inertia.xy) * s) as f32,
        xz: (f64::from(inertia.xz) * s) as f32,
        yz: (f64::from(inertia.yz) * s) as f32,
    }
}

/// Validated `baryx-character` 3D controller descriptor.
#[derive(Clone, Debug)]
pub(crate) struct BaryxCharacter3d {
    pub(crate) shape: BaryxShape3d,
    pub(crate) config: CharacterConfig3d,
    pub(crate) up: Vec3,
    pub(crate) push_mass: Option<f32>,
}

impl BaryxCharacter3d {
    pub(crate) fn new(
        collider: &Collider3d,
        config: CharacterConfig3d,
        up: Vec3,
    ) -> Result<Self, PhysicsError3d> {
        let shape = BaryxShape3d::from_collider(collider)?;
        let push_mass = config.push_dynamic_bodies.then(|| {
            config
                .character_mass
                .unwrap_or_else(|| shape.shape.mass_properties(1.0).mass.max(1.0e-3))
        });
        Ok(Self {
            shape,
            config,
            up,
            push_mass,
        })
    }
}

impl BaryxWorld3d {
    pub(super) fn collider_world_pose(
        &self,
        entry: &BaryxBodyEntry,
        col: &BaryxBodyCollider,
    ) -> PhysicsPose3d {
        let body_tf = self
            .storage
            .world()
            .body_transform(entry.body_id)
            .map(|p| Transform3 { p: p.p, q: p.q })
            .unwrap_or(Transform3::IDENTITY);
        let local = compose_tf3(col.offset, col.base_offset);
        from_bx_tf3(compose_tf3(body_tf, local))
    }

    pub(crate) fn colliders(&self) -> Vec<ColliderGeometry3d<'_>> {
        let mut result: Vec<_> = self
            .state
            .bodies
            .iter()
            .filter_map(|(&entity, entry)| {
                let col = entry.collider.as_ref()?;
                let ColliderSpec::Primitive(spec) = &col.spec else {
                    return None;
                };
                let body = match entry.motion {
                    RigidBodyMode::Static => RigidBody3d::Static,
                    RigidBodyMode::Dynamic => RigidBody3d::Dynamic,
                    RigidBodyMode::KinematicPosition => RigidBody3d::KinematicPosition,
                    RigidBodyMode::KinematicVelocity => RigidBody3d::KinematicVelocity,
                };
                Some(ColliderGeometry3d {
                    entity,
                    part_index: 0,
                    body,
                    shape: spec,
                    pose: self.collider_world_pose(entry, col),
                    sensor: col.sensor,
                })
            })
            .collect();
        result.sort_unstable_by_key(|c| (self.entity_order(c.entity), c.entity));
        result
    }

    pub(crate) fn static_geometry(&self) -> Vec<ColliderGeometry3d<'_>> {
        let colliders: Vec<_> = self
            .state
            .bodies
            .iter()
            .filter_map(|(&entity, entry)| {
                let col = entry.collider.as_ref()?;
                (entry.motion == RigidBodyMode::Static && !col.sensor)
                    .then(|| (entity, &col.spec, self.collider_world_pose(entry, col)))
            })
            .collect();
        crate::simulation::static_geometry(colliders, |e| self.entity_order(e))
    }

    pub(crate) fn compound_colliders(&self) -> Vec<CompoundColliderGeometry3d<'_>> {
        let mut result: Vec<_> = self
            .state
            .bodies
            .iter()
            .filter_map(|(&entity, entry)| {
                let col = entry.collider.as_ref()?;
                let ColliderSpec::Compound(spec) = &col.spec else {
                    return None;
                };
                Some(CompoundColliderGeometry3d {
                    entity,
                    pose: self.collider_world_pose(entry, col),
                    sensor: col.sensor,
                    parts: spec.parts(),
                })
            })
            .collect();
        result.sort_unstable_by_key(|c| (self.entity_order(c.entity), c.entity));
        result
    }
}

/// A compound's local enclosing box includes gaps between its parts.
#[derive(Clone, Copy, Debug)]
pub(super) struct ColliderBounds(Aabb3);
impl ColliderBounds {
    pub(super) fn overlaps(self, pose: PhysicsPose3d, min: Vec3, max: Vec3) -> bool {
        let rotation = pose.rotation.as_dquat();
        let basis = [Vec3::X, Vec3::Y, Vec3::Z].map(|axis| (rotation * axis.as_dvec3()).to_array());
        let (lo, hi) = nara_physics::transformed_aabb(
            from_bx_vec3(self.0.min).to_array(),
            from_bx_vec3(self.0.max).to_array(),
            pose.translation.to_array(),
            basis,
        );
        Vec3::from_array(lo).cmple(max).all() && Vec3::from_array(hi).cmpge(min).all()
    }
}

impl ColliderSpec {
    pub(super) fn encode_geometry(&self, out: &mut FixedBytes<'_>) {
        match self {
            ColliderSpec::Primitive(shape) => {
                out.tag(0);
                shape.encode_geometry(out);
            }
            ColliderSpec::Compound(parts) => {
                out.tag(1);
                out.len_prefix(parts.parts().len());
                for (pose, shape) in parts.parts() {
                    joints::encode_pose(out, *pose);
                    shape.encode_geometry(out);
                }
            }
        }
    }
}

impl Collider3d {
    fn encode_geometry(&self, out: &mut FixedBytes<'_>) {
        match self {
            Self::Cuboid { half_extents } => {
                out.tag(0);
                out.floats(half_extents.to_array());
            }
            Self::Sphere { radius } => {
                out.tag(1);
                out.f32(*radius);
            }
            Self::CapsuleY {
                half_height,
                radius,
            }
            | Self::CylinderY {
                half_height,
                radius,
            } => {
                out.tag(if matches!(self, Self::CapsuleY { .. }) {
                    2
                } else {
                    3
                });
                out.floats([*half_height, *radius]);
            }
            Self::ConvexHull { points } => {
                out.tag(4);
                out.len_prefix(points.len());
                for v in points.iter() {
                    out.floats(v.to_array());
                }
            }
            Self::TriMesh { vertices, indices } => {
                out.tag(5);
                out.len_prefix(vertices.len());
                for v in vertices.iter() {
                    out.floats(v.to_array());
                }
                out.len_prefix(indices.len());
                for &i in indices.iter().flatten() {
                    out.u64(i.into());
                }
            }
            Self::Heightfield {
                holes,
                rows,
                columns,
                heights,
                scale,
            } => {
                out.tag(6);
                out.u64(*rows as u64);
                out.u64(*columns as u64);
                out.floats(scale.to_array());
                out.option(
                    holes
                        .as_deref()
                        .and_then(|mask| {
                            Collider3d::canonical_heightfield_holes(*rows, *columns, mask)
                        })
                        .as_deref(),
                    |o, bytes| o.bytes(bytes),
                );
                out.len_prefix(heights.len());
                for &v in heights.iter() {
                    out.f32(v);
                }
            }
        }
    }
}

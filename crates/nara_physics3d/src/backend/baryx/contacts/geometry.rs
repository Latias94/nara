use super::*;

// Baryx can use its first argument as the numerical origin. Keep the lookup
// key independent from this order, even for bodies without authored IDs.
pub(super) fn reverse_query(
    a: &BaryxBodyEntry,
    ta: Transform3,
    b: &BaryxBodyEntry,
    tb: Transform3,
) -> bool {
    let pose_key = |tf: Transform3| {
        (
            from_bx_vec3(tf.p)
                .to_array()
                .map(nara_physics::canon_f32_bits),
            from_bx_quat(tf.q)
                .to_array()
                .map(nara_physics::canon_f32_bits),
        )
    };
    let authored = |entry: &BaryxBodyEntry| match entry.order {
        EntityOrderKey::Authored(id) => Some(id),
        EntityOrderKey::Runtime(_) => None,
    };
    // Only coincident, otherwise indistinguishable bodies need the geometry bytes.
    let geometry = |entry: &BaryxBodyEntry| {
        let mut out = FixedBytes::new(&|_| None);
        if let Some(col) = &entry.collider {
            joints::encode_pose(&mut out, from_bx_tf3(col.offset));
            col.spec.encode_geometry(&mut out);
        }
        out.finish()
    };
    authored(a)
        .cmp(&authored(b))
        .then_with(|| pose_key(ta).cmp(&pose_key(tb)))
        .then_with(|| (a.motion as u8).cmp(&(b.motion as u8)))
        .then_with(|| geometry(a).cmp(&geometry(b)))
        .is_gt()
}

impl BaryxWorldState3d {
    pub(in crate::backend::baryx) fn collide_entity_pair(
        &self,
        world: &World3d,
        a: Entity,
        b: Entity,
    ) -> Option<PairGeometry> {
        let pose_a = world.body_transform(self.bodies.get(&a)?.body_id)?;
        let pose_b = world.body_transform(self.bodies.get(&b)?.body_id)?;
        self.collide_at(world, a, b, (pose_a, pose_b))
    }

    pub(super) fn collide_at(
        &self,
        world: &World3d,
        a: Entity,
        b: Entity,
        (pose_a, pose_b): (BodyPose3d, BodyPose3d),
    ) -> Option<PairGeometry> {
        let (ea, eb) = (self.bodies.get(&a)?, self.bodies.get(&b)?);
        let (col_a, col_b) = (ea.collider.as_ref()?, eb.collider.as_ref()?);
        let tf_body_a = Transform3 {
            p: pose_a.p,
            q: pose_a.q,
        };
        let tf_body_b = Transform3 {
            p: pose_b.p,
            q: pose_b.q,
        };
        let reverse = reverse_query(ea, tf_body_a, eb, tf_body_b);
        let (col_a, tf_body_a, col_b, tf_body_b) = if reverse {
            (col_b, tf_body_b, col_a, tf_body_a)
        } else {
            (col_a, tf_body_a, col_b, tf_body_b)
        };
        let mut best: Option<(Vec3, Vec3, f32)> = None;
        let mut overlapping_shapes = Vec::new();
        for &sa in &col_a.shapes {
            let Some(desc_a) = world.shape(sa) else {
                continue;
            };
            let tf_a = compose_tf3(tf_body_a, desc_a.local_transform);
            for &sb in &col_b.shapes {
                let Some(desc_b) = world.shape(sb) else {
                    continue;
                };
                let tf_b = compose_tf3(tf_body_b, desc_b.local_transform);
                let m = collide_shapes_3d(
                    &desc_a.shape,
                    tf_a,
                    &desc_b.shape,
                    tf_b,
                    0.0,
                    SimdMode::Auto,
                );
                let normal = from_bx_vec3(m.normal);
                let mut pair_hit = false;
                for p in m.points() {
                    if p.separation <= 0.0 {
                        pair_hit = true;
                        let pen = (-p.separation).max(0.0);
                        let pt = from_bx_vec3(p.point);
                        if best.is_none_or(|(prev, _, prev_pen)| {
                            prefer_contact((pen, pt.to_array()), (prev_pen, prev.to_array()))
                        }) {
                            best = Some((pt, normal, pen));
                        }
                    }
                }
                if pair_hit {
                    overlapping_shapes.push(canonical_shape_pair(sa, sb));
                }
            }
        }
        best.map(|(pt, n, pen)| (pt, if reverse { -n } else { n }, pen, overlapping_shapes))
    }

    // A bounce can finish within a substep, leaving no final manifold. Query
    // the actual struck parts in canonical endpoint order before using body centres.
    pub(super) fn separated_hit_geometry(
        &self,
        world: &World3d,
        (a, b): Pair,
        (sa, sb): (ShapeId, ShapeId),
    ) -> (Vec3, Vec3, f32) {
        let pose = |e| world.body_transform(self.bodies[&e].body_id);
        let (pa, pb) = (pose(a), pose(b));
        let shape_pose = |p: BodyPose3d, s: &ShapeDesc3d| {
            compose_tf3(Transform3 { p: p.p, q: p.q }, s.local_transform)
        };
        if let (Some(pa), Some(pb), Some(da), Some(db)) = (pa, pb, world.shape(sa), world.shape(sb))
        {
            let (ta, tb) = (shape_pose(pa, da), shape_pose(pb, db));
            let reverse = reverse_query(&self.bodies[&a], ta, &self.bodies[&b], tb);
            let (da, ta, db, tb) = if reverse {
                (db, tb, da, ta)
            } else {
                (da, ta, db, tb)
            };
            if let Some(w) =
                baryx_3d::geom::closest_points_3d(&da.shape, ta, &db.shape, tb, SimdMode::Auto)
                && let Some(normal) = from_bx_vec3(w.point_b - w.point_a).try_normalize()
            {
                return (
                    from_bx_vec3(w.point_a * 0.5 + w.point_b * 0.5),
                    if reverse { -normal } else { normal },
                    0.0,
                );
            }
        }
        let a = pa.map_or(Vec3::ZERO, |p| from_bx_vec3(p.p));
        let b = pb.map_or(Vec3::ZERO, |p| from_bx_vec3(p.p));
        (
            a * 0.5 + b * 0.5,
            (b - a).try_normalize().unwrap_or(Vec3::Y),
            0.0,
        )
    }
}

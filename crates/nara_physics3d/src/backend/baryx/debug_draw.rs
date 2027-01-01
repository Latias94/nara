use super::*;
use crate::debug_draw::{ShapeLines, sampled_indices};

impl BaryxWorld3d {
    pub(crate) fn debug_draw(
        &self,
        config: &crate::PhysicsDebugDraw3dConfig,
        draw: &mut nara_render_frame::DebugDraw3d,
    ) {
        let mut joints: Vec<_> = self.state.joints.iter().collect();
        joints.sort_unstable_by_key(|&(&e, j)| (j.order, e));
        for (_, joint) in joints {
            if draw.remaining_lines() == 0 {
                return;
            }
            let (Some(first_entry), Some(second_entry)) = (
                self.state.bodies.get(&joint.spec.first),
                self.state.bodies.get(&joint.spec.second),
            ) else {
                continue;
            };
            let (Some(first_pose), Some(second_pose)) = (
                self.storage.world().body_transform(first_entry.body_id),
                self.storage.world().body_transform(second_entry.body_id),
            ) else {
                continue;
            };
            let p1 = from_bx_vec3(first_pose.p);
            let q1 = from_bx_quat(first_pose.q);
            let p2 = from_bx_vec3(second_pose.p);
            let q2 = from_bx_quat(second_pose.q);
            let from = p1 + q1 * joint.spec.first_frame.translation;
            let to = p2 + q2 * joint.spec.second_frame.translation;
            draw.line(p1, from, config.joint_color);
            draw.line(from, to, config.joint_color);
            draw.line(to, p2, config.joint_color);
        }

        let mut heightfield_remaining = config.heightfield_max_lines;
        let mut entities: Vec<_> = self.state.bodies.keys().copied().collect();
        entities.sort_unstable_by_key(|&e| (self.entity_order(e), e));
        for entity in entities {
            if draw.remaining_lines() == 0 {
                return;
            }
            let Some(entry) = self.state.bodies.get(&entity) else {
                continue;
            };
            let Some(col) = entry.collider.as_ref() else {
                continue;
            };
            let Some(body_pose) = self.storage.world().body_transform(entry.body_id) else {
                continue;
            };
            let color = if col.sensor {
                config.sensor_color
            } else {
                match entry.motion {
                    RigidBodyMode::KinematicPosition | RigidBodyMode::KinematicVelocity => {
                        config.kinematic_color
                    }
                    RigidBodyMode::Dynamic
                        if !self
                            .storage
                            .world()
                            .is_body_awake(entry.body_id)
                            .unwrap_or(false) =>
                    {
                        config.sleeping_color
                    }
                    RigidBodyMode::Dynamic => config.dynamic_color,
                    RigidBodyMode::Static => config.static_color,
                }
            };
            let body_tf = Transform3 {
                p: body_pose.p,
                q: body_pose.q,
            };
            if let ColliderSpec::Primitive(Collider3d::Cuboid { half_extents }) = col.spec {
                let world_tf = compose_tf3(body_tf, compose_tf3(col.offset, col.base_offset));
                ShapeLines {
                    draw,
                    pose: from_bx_tf3(world_tf),
                    color,
                }
                .cuboid(half_extents);
                continue;
            }
            for &sid in &col.shapes {
                if draw.remaining_lines() == 0 {
                    return;
                }
                let Some(desc) = self.storage.world().shape(sid) else {
                    continue;
                };
                let world_tf = compose_tf3(body_tf, desc.local_transform);
                ShapeLines {
                    draw,
                    pose: from_bx_tf3(world_tf),
                    color,
                }
                .baryx_shape(&desc.shape, &mut heightfield_remaining);
            }
        }
    }
}
impl ShapeLines<'_> {
    fn baryx_shape(&mut self, shape: &Shape3d, heightfield_remaining: &mut usize) {
        match shape {
            Shape3d::Box(b) => self.cuboid(from_bx_vec3(b.half_extents)),
            Shape3d::Sphere(s) => self.sphere(from_bx_vec3(s.center), s.radius),
            Shape3d::Capsule(c) => {
                let a = from_bx_vec3(c.a);
                let b = from_bx_vec3(c.b);
                let center = (a + b) * 0.5;
                let axis_vec = b - a;
                let half_height = axis_vec.length() * 0.5;
                let rot = if half_height > 0.0 {
                    Quat::from_rotation_arc(Vec3::Y, axis_vec / (2.0 * half_height))
                } else {
                    Quat::IDENTITY
                };
                let pose = PhysicsPose3d::new(
                    self.pose.translation + self.pose.rotation * center,
                    self.pose.rotation * rot,
                );
                ShapeLines {
                    pose,
                    draw: self.draw,
                    color: self.color,
                }
                .capsule(half_height, c.radius);
            }
            Shape3d::Cylinder(c) => self.cylinder(c.half_height, c.radius),
            Shape3d::ConvexHull(hull) => {
                let budget = self.draw.remaining_lines();
                if budget == 0 {
                    return;
                }
                let verts = hull.vertices();
                let (indices, counts) = hull.face_loops_flat();
                let mut seen = HashSet::new();
                let mut perimeter = Vec::new();
                let mut cursor = 0usize;
                for count in counts {
                    let len = count as usize;
                    let loop_verts = &indices[cursor..cursor + len];
                    cursor += len;
                    for i in 0..len {
                        let a = loop_verts[i];
                        let b = loop_verts[(i + 1) % len];
                        let edge = [a.min(b), a.max(b)];
                        if seen.insert(edge) {
                            perimeter.push(edge);
                        }
                    }
                }
                for index in sampled_indices(perimeter.len(), budget) {
                    let [a, b] = perimeter[index];
                    self.line(
                        from_bx_vec3(verts[a as usize]),
                        from_bx_vec3(verts[b as usize]),
                    );
                }
            }
            Shape3d::TriMesh(mesh) => {
                self.trimesh(mesh.indices(), |i| from_bx_vec3(mesh.vertices()[i]))
            }
            Shape3d::HeightField(hf) => {
                let rows = hf.rows().saturating_sub(1) as usize;
                let columns = hf.cols().saturating_sub(1) as usize;
                let cols_total = hf.cols() as usize;
                let scale = from_bx_vec3(hf.scale());
                let samples = hf.samples();
                let point = |row: usize, col: usize| {
                    Vec3::new(
                        col as f32 * scale.x,
                        samples[row * cols_total + col] * scale.y,
                        row as f32 * scale.z,
                    )
                };
                self.heightfield(
                    rows,
                    columns,
                    heightfield_remaining,
                    |row, col| !hf.is_hole(col as u32, row as u32),
                    point,
                );
            }
            _ => {}
        }
    }
}

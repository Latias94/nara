use super::*;

impl BaryxWorld3d {
    pub(crate) fn debug_draw(
        &self,
        config: &crate::PhysicsDebugDraw3dConfig,
        draw: &mut nara_render_frame::DebugDraw3d,
    ) {
        let mut joints: Vec<_> = self.state.joints.values().collect();
        joints.sort_unstable_by_key(|j| registration_order(j.order));
        for joint in joints {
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
        entities.sort_unstable_by_key(|&e| registration_order(self.entity_order(e)));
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
                BaryxShapeLines {
                    draw,
                    tf: world_tf,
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
                BaryxShapeLines {
                    draw,
                    tf: world_tf,
                    color,
                }
                .shape(&desc.shape, &mut heightfield_remaining);
            }
        }
    }
}
const DEBUG_RING_SEGMENTS: usize = 24;
const DEBUG_CAP_SEGMENTS: usize = DEBUG_RING_SEGMENTS / 2;

struct BaryxShapeLines<'a> {
    draw: &'a mut nara_render_frame::DebugDraw3d,
    tf: Transform3,
    color: Color,
}

impl BaryxShapeLines<'_> {
    fn world_point(&self, point: Vec3) -> Vec3 {
        from_bx_vec3(self.tf.p + self.tf.q.rotate(to_bx_vec3(point)))
    }

    fn line(&mut self, a: Vec3, b: Vec3) {
        self.draw
            .line(self.world_point(a), self.world_point(b), self.color);
    }

    fn outline(&mut self, mut points: impl Iterator<Item = Vec3>) {
        let Some(first) = points.next() else {
            return;
        };
        let mut previous = first;
        for point in points {
            if self.draw.remaining_lines() == 0 {
                return;
            }
            self.line(previous, point);
            previous = point;
        }
        self.line(previous, first);
    }

    fn ring(&mut self, center: Vec3, x: Vec3, y: Vec3) {
        self.outline((0..DEBUG_RING_SEGMENTS).map(|i| {
            let (sin, cos) = (TAU * i as f32 / DEBUG_RING_SEGMENTS as f32).sin_cos();
            center + x * cos + y * sin
        }));
    }

    fn cuboid(&mut self, half_extents: Vec3) {
        let corners = [
            Vec3::NEG_ONE,
            Vec3::new(1.0, -1.0, -1.0),
            Vec3::new(1.0, 1.0, -1.0),
            Vec3::new(-1.0, 1.0, -1.0),
            Vec3::new(-1.0, -1.0, 1.0),
            Vec3::new(1.0, -1.0, 1.0),
            Vec3::ONE,
            Vec3::new(-1.0, 1.0, 1.0),
        ]
        .map(|p| self.world_point(p * half_extents));
        self.draw.box_outline(corners, self.color);
    }

    fn shape(&mut self, shape: &Shape3d, heightfield_remaining: &mut usize) {
        match shape {
            Shape3d::Box(b) => self.cuboid(from_bx_vec3(b.half_extents)),
            Shape3d::Sphere(s) => {
                let c = from_bx_vec3(s.center);
                let [x, y, z] = [Vec3::X, Vec3::Y, Vec3::Z].map(|axis| axis * s.radius);
                for (a, b) in [(x, y), (x, z), (y, z)] {
                    self.ring(c, a, b);
                }
            }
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
                let mut capsule = BaryxShapeLines {
                    draw: self.draw,
                    tf: compose_tf3(
                        self.tf,
                        Transform3 {
                            p: to_bx_vec3(center),
                            q: to_bx_quat(rot),
                        },
                    ),
                    color: self.color,
                };
                for axis in [Vec3::X, Vec3::Z] {
                    let upper = (0..=DEBUG_CAP_SEGMENTS).map(|i| {
                        let (sin, cos) = (PI * i as f32 / DEBUG_CAP_SEGMENTS as f32).sin_cos();
                        axis * (cos * c.radius) + Vec3::Y * (half_height + sin * c.radius)
                    });
                    capsule.outline(upper.clone().chain(upper.map(|p| -p)));
                }
                let x = Vec3::X * c.radius;
                let z = Vec3::Z * c.radius;
                for height in [-half_height, half_height] {
                    capsule.ring(Vec3::Y * height, x, z);
                }
            }
            Shape3d::Cylinder(c) => {
                let top = Vec3::Y * c.half_height;
                let bottom = -top;
                let x = Vec3::X * c.radius;
                let z = Vec3::Z * c.radius;
                self.ring(top, x, z);
                self.ring(bottom, x, z);
                for side in [x, -x, z, -z] {
                    self.line(top + side, bottom + side);
                }
            }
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
                for index in debug_sampled_indices(perimeter.len(), budget) {
                    let [a, b] = perimeter[index];
                    self.line(
                        from_bx_vec3(verts[a as usize]),
                        from_bx_vec3(verts[b as usize]),
                    );
                }
            }
            Shape3d::TriMesh(mesh) => {
                let triangles = mesh.indices();
                let initial_samples = self.draw.remaining_lines().div_ceil(3);
                if initial_samples == 0 {
                    return;
                }
                let stride = triangles.len().div_ceil(initial_samples).max(1);
                let verts = mesh.vertices();
                let mut edges = HashSet::new();
                for &[a, b, c] in
                    (0..stride).flat_map(|offset| triangles.iter().skip(offset).step_by(stride))
                {
                    for (a, b) in [(a, b), (b, c), (c, a)] {
                        if self.draw.remaining_lines() == 0 {
                            return;
                        }
                        if edges.insert([a.min(b), a.max(b)]) {
                            self.line(
                                from_bx_vec3(verts[a as usize]),
                                from_bx_vec3(verts[b as usize]),
                            );
                        }
                    }
                }
            }
            Shape3d::HeightField(hf) => {
                let budget = (*heightfield_remaining).min(self.draw.remaining_lines());
                if budget == 0 {
                    return;
                }
                let rows = hf.rows().saturating_sub(1) as usize;
                let columns = hf.cols().saturating_sub(1) as usize;
                let cols_total = hf.cols() as usize;
                let horizontal_count = (rows + 1) * columns;
                let vertical_count = (columns + 1) * rows;
                let budget = budget.min(horizontal_count + vertical_count);
                let horizontal_budget = budget
                    .div_ceil(2)
                    .min(horizontal_count)
                    .max(budget.saturating_sub(vertical_count));
                let vertical_budget = budget - horizontal_budget;
                let scale = from_bx_vec3(hf.scale());
                let samples = hf.samples();
                let point = |row: usize, col: usize| {
                    Vec3::new(
                        col as f32 * scale.x,
                        samples[row * cols_total + col] * scale.y,
                        row as f32 * scale.z,
                    )
                };
                let horizontal =
                    debug_sampled_indices(horizontal_count, horizontal_budget).map(|index| {
                        let row = index / columns;
                        let col = index % columns;
                        (point(row, col), point(row, col + 1))
                    });
                let vertical =
                    debug_sampled_indices(vertical_count, vertical_budget).map(|index| {
                        let row = index % rows;
                        let col = columns - index / rows;
                        (point(row, col), point(row + 1, col))
                    });
                let before = self.draw.lines().len();
                for (a, b) in horizontal.chain(vertical) {
                    self.line(a, b);
                }
                *heightfield_remaining -= self.draw.lines().len() - before;
            }
            _ => {}
        }
    }
}

fn debug_sampled_indices(total: usize, budget: usize) -> impl Iterator<Item = usize> {
    let count = total.min(budget);
    let span = total.saturating_sub(1) as u128;
    let intervals = count.saturating_sub(1).max(1) as u128;
    (0..count).map(move |index| (index as u128 * span / intervals) as usize)
}

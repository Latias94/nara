use super::*;

impl BaryxWorld2d {
    pub(crate) fn draw_debug(
        &self,
        config: &crate::PhysicsDebugDraw2dConfig,
        draw: &mut nara_render_frame::DebugDraw2d,
    ) {
        let ppm = self.state.pixels_per_meter;
        let inv_ppm = self.inv_ppm();

        let mut joint_owners: Vec<Entity> = self.state.joints.keys().copied().collect();
        joint_owners.sort_unstable_by_key(|&owner| (self.state.joints[&owner].order, owner));
        for owner in joint_owners {
            if draw.remaining_lines() == 0 {
                return;
            }
            let joint = &self.state.joints[&owner];
            let (Some(ta), Some(tb)) = (
                self.storage.world().body_transform(joint.body_a),
                self.storage.world().body_transform(joint.body_b),
            ) else {
                continue;
            };
            let pa = from_bx_vec2(ta.p) * ppm;
            let pb = from_bx_vec2(tb.p) * ppm;
            let from = from_bx_vec2(
                ta.p + ta
                    .q
                    .rotate(to_bx_vec2(joint.spec.first_frame.translation * inv_ppm)),
            ) * ppm;
            let to = from_bx_vec2(
                tb.p + tb
                    .q
                    .rotate(to_bx_vec2(joint.spec.second_frame.translation * inv_ppm)),
            ) * ppm;
            draw.line(pa, from, config.joint_color);
            draw.line(from, to, config.joint_color);
            draw.line(to, pb, config.joint_color);
        }

        for entity in self.body_entities() {
            if draw.remaining_lines() == 0 {
                return;
            }
            let entry = &self.state.bodies[&entity];
            if entry.parked {
                continue;
            }
            let Some(col) = &entry.collider else {
                continue;
            };
            let color = if col.sensor {
                config.sensor_color
            } else {
                match entry.motion {
                    RigidBodyMode::KinematicPosition | RigidBodyMode::KinematicVelocity => {
                        config.kinematic_color
                    }
                    RigidBodyMode::Dynamic => {
                        if self
                            .storage
                            .world()
                            .is_body_awake(entry.body_id)
                            .unwrap_or(true)
                        {
                            config.dynamic_color
                        } else {
                            config.sleeping_color
                        }
                    }
                    RigidBodyMode::Static => config.static_color,
                }
            };
            self.draw_entity_collider(entity, draw, color);
        }
    }

    pub(crate) fn draw_entity_collider(
        &self,
        entity: Entity,
        draw: &mut nara_render_frame::DebugDraw2d,
        color: nara_core::Color,
    ) {
        let Some(entry) = self.state.bodies.get(&entity) else {
            return;
        };
        if entry.parked {
            return;
        }
        let Some(col) = &entry.collider else {
            return;
        };
        let Some(tf) = self.storage.world().body_transform(entry.body_id) else {
            return;
        };
        let ppm = self.state.pixels_per_meter;
        for mounted in &col.shapes {
            if draw.remaining_lines() == 0 {
                break;
            }
            if let Some(desc) = self.storage.world().shape(mounted.id) {
                let stf = compose_tf2(tf, desc.local_transform);
                draw_bx_shape_2d(draw, stf, &desc.shape, ppm, color);
            }
        }
    }
}

fn draw_bx_shape_2d(
    draw: &mut nara_render_frame::DebugDraw2d,
    pose: Transform2,
    shape: &Shape2d,
    ppm: f32,
    color: nara_core::Color,
) {
    const CIRCLE_SEGMENTS: usize = 24;
    const CAP_SEGMENTS: usize = CIRCLE_SEGMENTS / 2;

    let world_pt = |local: BxVec2| from_bx_vec2(pose.p + pose.q.rotate(local)) * ppm;
    fn draw_loop(
        draw: &mut nara_render_frame::DebugDraw2d,
        world_pt: impl Fn(BxVec2) -> Vec2,
        color: nara_core::Color,
        mut pts: impl Iterator<Item = BxVec2>,
    ) {
        let Some(first) = pts.next() else {
            return;
        };
        let first = world_pt(first);
        let mut prev = first;
        for pt in pts {
            if draw.remaining_lines() == 0 {
                return;
            }
            let next = world_pt(pt);
            draw.line(prev, next, color);
            prev = next;
        }
        if draw.remaining_lines() > 0 {
            draw.line(prev, first, color);
        }
    }

    match shape {
        Shape2d::Box(b) => {
            let hx = b.half_extents.x;
            let hy = b.half_extents.y;
            draw.box_outline(
                [
                    world_pt(BxVec2::new(-hx, -hy)),
                    world_pt(BxVec2::new(hx, -hy)),
                    world_pt(BxVec2::new(hx, hy)),
                    world_pt(BxVec2::new(-hx, hy)),
                ],
                color,
            );
        }
        Shape2d::Circle(c) => {
            let center = c.center;
            let r = c.radius;
            draw_loop(
                draw,
                world_pt,
                color,
                (0..CIRCLE_SEGMENTS).map(move |i| {
                    let (sin, cos) = (TAU * i as f32 / CIRCLE_SEGMENTS as f32).sin_cos();
                    BxVec2::new(center.x + cos * r, center.y + sin * r)
                }),
            );
        }
        Shape2d::Capsule(c) => {
            let axis = c.b - c.a;
            let len = axis.length();
            let dir = if len > 1.0e-6 {
                axis * (1.0 / len)
            } else {
                BxVec2::new(0.0, 1.0)
            };
            let perp = BxVec2::new(dir.y, -dir.x);
            let r = c.radius;
            let cap_b = (0..=CAP_SEGMENTS).map(move |i| {
                let (sin, cos) = (PI * i as f32 / CAP_SEGMENTS as f32).sin_cos();
                c.b + perp * (cos * r) + dir * (sin * r)
            });
            let cap_a = (0..=CAP_SEGMENTS).map(move |i| {
                let (sin, cos) = (PI * i as f32 / CAP_SEGMENTS as f32).sin_cos();
                c.a - perp * (cos * r) - dir * (sin * r)
            });
            draw_loop(draw, world_pt, color, cap_b.chain(cap_a));
        }
        Shape2d::Segment(s) => {
            draw.line(world_pt(s.a), world_pt(s.b), color);
        }
        Shape2d::ChainSegment(c) => {
            draw.line(world_pt(c.a), world_pt(c.b), color);
        }
        Shape2d::Polygon(p) => {
            let count = (p.count as usize).min(p.vertices.len());
            draw_loop(draw, world_pt, color, p.vertices[..count].iter().copied());
        }
        Shape2d::Scaled(s) => {
            draw_bx_shape_2d(draw, pose, s.shape(), ppm, color);
        }
    }
}

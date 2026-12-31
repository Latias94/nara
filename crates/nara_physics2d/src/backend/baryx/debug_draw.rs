use super::*;
use crate::debug_draw::{draw_box, draw_capsule, outline};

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
            draw.polyline([pa, from, to, pb], config.joint_color);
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
    let world_pt = |local: BxVec2| from_bx_vec2(pose.p + pose.q.rotate(local)) * ppm;
    let project = |local| world_pt(to_bx_vec2(local));
    match shape {
        Shape2d::Box(b) => draw_box(draw, from_bx_vec2(b.half_extents), project, color),
        Shape2d::Circle(c) => draw.circle(world_pt(c.center), c.radius * ppm, color),
        Shape2d::Capsule(c) => draw_capsule(
            draw,
            from_bx_vec2(c.a),
            from_bx_vec2(c.b),
            c.radius,
            project,
            color,
        ),
        Shape2d::Segment(s) => {
            draw.line(world_pt(s.a), world_pt(s.b), color);
        }
        Shape2d::ChainSegment(c) => {
            draw.line(world_pt(c.a), world_pt(c.b), color);
        }
        Shape2d::Polygon(p) => {
            let count = (p.count as usize).min(p.vertices.len());
            outline(
                draw,
                p.vertices[..count].iter().copied().map(world_pt),
                color,
            );
        }
        Shape2d::Scaled(s) => {
            draw_bx_shape_2d(draw, pose, s.shape(), ppm, color);
        }
    }
}

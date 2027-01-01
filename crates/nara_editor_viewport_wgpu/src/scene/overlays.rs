use super::*;

impl PreviewScene {
    pub(crate) fn append_colliders(&self, frame: &mut OverlayFrame, stroke: OverlayStroke) {
        let world = self.runtime.world();
        for &entity in self.entities.values() {
            if let Some(geometry) =
                world.get::<nara_scene::components::ColliderGeometrySource>(entity)
            {
                if let Some(local) = world.get::<Transform>(entity)
                    && let Some(affine) = visible_affine(world, entity)
                    && let Some(angle) =
                        nara_physics::parented_collider_rotation_2d(affine, local.scale.truncate())
                    && let Ok((mut points, closed)) = geometry.shape.outline(local.scale.truncate())
                {
                    let pose = Affine2::from_angle_translation(angle, affine.translation);
                    if closed {
                        points.push(points[0]);
                    }
                    for edge in points.windows(2) {
                        frame.primitives.push(OverlayPrimitive::Line {
                            from: pose.transform_point2(edge[0]),
                            to: pose.transform_point2(edge[1]),
                            stroke,
                        });
                    }
                }
                continue;
            }
            if let (Some(collider), Some(local), Some(affine)) = (
                world.get::<ColliderSource>(entity),
                world.get::<Transform>(entity),
                visible_affine(world, entity),
            ) && let Ok(shape) = nara_physics2d::resolve_authored_collider(collider, local)
            {
                append_collider(
                    &mut frame.primitives,
                    shape,
                    affine,
                    local.scale.truncate(),
                    stroke,
                );
            }
        }
    }

    pub(crate) fn append_light_occluder(&self, id: EntityUuid, frame: &mut OverlayFrame) {
        use nara_render_2d::lighting::ExtractedLightOccluder2d;
        use nara_render_data::LightOccluderOptions2d;

        let world = self.world();
        let Some(&entity) = self.entities.get(&id) else {
            return;
        };
        if world.get::<LightOccluderOptions2d>(entity).is_none() {
            return;
        }
        let Some(contour) = ExtractedLightOccluder2d::for_entity(world, entity) else {
            return;
        };
        let mut vertices = contour.vertices();
        let first = vertices
            .next()
            .expect("captured shadow contour is nonempty");
        let mut from = first;
        let stroke = OverlayStroke::new(Color::rgba(0.9, 0.5, 0.95, 0.85), 1.5);
        for to in vertices.chain(std::iter::once(first)) {
            frame
                .primitives
                .push(OverlayPrimitive::Line { from, to, stroke });
            from = to;
        }
    }
}

fn append_collider(
    output: &mut Vec<OverlayPrimitive>,
    shape: nara_physics2d::Collider2d,
    affine: Affine2,
    local_scale: Vec2,
    stroke: OverlayStroke,
) {
    use nara_physics2d::Collider2d;

    match shape {
        Collider2d::Circle { radius } => {
            output.push(OverlayPrimitive::Circle {
                center: affine.translation,
                radius,
                stroke,
            });
        }
        Collider2d::Box { half_extents: half } => {
            let Some(rotation) = nara_physics::parented_collider_rotation_2d(affine, local_scale)
            else {
                return;
            };
            let pose = Affine2::from_angle_translation(rotation, affine.translation);
            output.push(OverlayPrimitive::Rect {
                corners: [
                    -half,
                    Vec2::new(half.x, -half.y),
                    half,
                    Vec2::new(-half.x, half.y),
                ]
                .map(|point| pose.transform_point2(point)),
                stroke,
            });
        }
        _ => {}
    }
}

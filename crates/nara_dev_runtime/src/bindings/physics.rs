use super::{view::*, *};
pub(super) fn install(p: &mut DevRuntimeProviders) {
    p.register_observe_view(ObserveView::Physics, Arc::new(physics));
    #[cfg(feature = "physics-3d")]
    p.register_observe_view(
        ObserveView::RouteClearance,
        Arc::new(|w, q, s| {
            let query = q
                .filter
                .route_clearance
                .as_ref()
                .ok_or("route_clearance required")?;
            let report = route(w, query)?;
            Ok(response(
                q,
                s,
                report.sample_count,
                report.sample_count,
                json!(report),
            ))
        }),
    );
}
#[cfg(feature = "physics-3d")]
fn route(w: &World, q: &RouteClearanceQuery) -> Result<RouteClearanceReport, String> {
    use nara_dev_protocol::spatial_eval::evaluate_route_clearance;
    q.validate()?;
    let physics = w
        .get_resource::<nara_physics3d::PhysicsWorld3d>()
        .ok_or("missing 3D physics world")?;
    let excluded = q
        .exclude_entities
        .iter()
        .map(|id| find(w, id))
        .collect::<Result<Vec<_>, _>>()?;
    let probe = route_probe::Probe::new(w, physics, &excluded)?;
    let report = evaluate_route_clearance(q, &probe)?;
    match probe.error.into_inner() {
        Some(error) => Err(error),
        None => Ok(report),
    }
}

#[cfg(feature = "physics-3d")]
mod route_probe {
    use super::*;
    use nara_core::{Quat, Vec3};
    use nara_dev_protocol::spatial_eval::{RouteBodyContact, RouteHit, RoutePhysicsProbe};
    use nara_ecs::Entity;
    use nara_physics3d::{
        Collider3d, PhysicsPose3d, PhysicsWorld3d,
        stateless::{
            StaticColliderId, StaticCollisionScene, StaticQueryFilter, StaticShape3d,
            shape_collider,
        },
    };
    use std::{cell::OnceCell, collections::BTreeMap};

    pub(super) struct Probe {
        scene: StaticCollisionScene,
        labels: BTreeMap<StaticColliderId, String>,
        pub(super) error: OnceCell<String>,
    }
    impl Probe {
        #[cfg(test)]
        pub(super) fn backend(&self) -> nara_physics3d::PhysicsBackend {
            self.scene.backend()
        }

        // Live ray hits expose only the owner. Give each committed part its own
        // query handle so a floor never hides a sibling wall or ceiling.
        pub(super) fn new(
            w: &World,
            physics: &PhysicsWorld3d,
            excluded: &[Entity],
        ) -> Result<Self, String> {
            let mut labels = BTreeMap::new();
            let mut colliders = Vec::new();
            let mut add = |entity: Entity,
                           part: usize,
                           shape: &nara_physics3d::Collider3d,
                           pose|
             -> Result<(), String> {
                let id = (u128::from(entity.to_bits()) << 64) | part as u128;
                labels.insert(id, label(w, entity));
                colliders.push((id, shape_collider(shape, pose).map_err(|e| e.to_string())?));
                Ok(())
            };
            for c in physics
                .colliders()
                .filter(|c| !c.sensor && !excluded.contains(&c.entity))
            {
                add(c.entity, c.part_index, c.shape, c.pose)?;
            }
            for c in physics
                .compound_colliders()
                .filter(|c| !c.sensor && !excluded.contains(&c.entity))
            {
                for (index, (local, shape)) in c.parts.iter().enumerate() {
                    let pose = PhysicsPose3d::new(
                        c.pose.translation + c.pose.rotation * local.translation,
                        c.pose.rotation * local.rotation.normalize(),
                    );
                    add(c.entity, index, shape, pose)?;
                }
            }
            Ok(Self {
                scene: StaticCollisionScene::with_ids_and_backend(physics.backend(), colliders)
                    .map_err(|e| e.to_string())?,
                labels,
                error: OnceCell::new(),
            })
        }
        fn cast(
            &self,
            origin: Vec3,
            direction: Vec3,
            max: f32,
            exclude: &[StaticColliderId],
        ) -> Option<RouteHit<StaticColliderId>> {
            let filter = StaticQueryFilter {
                exclude,
                ..Default::default()
            };
            let hit = self
                .scene
                .cast_ray(origin, direction, max, filter)
                .inspect_err(|e| {
                    let _ = self.error.set(e.to_string());
                })
                .ok()??;
            Some(RouteHit {
                hit_id: hit.id,
                entity_label: self.labels.get(&hit.id).cloned(),
                distance: hit.distance,
            })
        }
    }
    impl RoutePhysicsProbe for Probe {
        type HitId = StaticColliderId;
        fn raycast_down(
            &self,
            origin: Vec3,
            max: f32,
            _: &[String],
        ) -> Option<RouteHit<Self::HitId>> {
            self.cast(origin, -Vec3::Y, max, &[])
        }
        fn raycast_up(
            &self,
            origin: Vec3,
            max: f32,
            _: &[String],
            exclude: Option<&Self::HitId>,
        ) -> Option<RouteHit<Self::HitId>> {
            self.cast(
                origin,
                Vec3::Y,
                max,
                exclude.map_or(&[], std::slice::from_ref),
            )
        }
        fn body_contacts(
            &self,
            [x, z]: [f32; 2],
            bottom: f32,
            top: f32,
            radius: f32,
            _: &[String],
            exclude: &[Self::HitId],
        ) -> Vec<RouteBodyContact<Self::HitId>> {
            let Ok(cylinder) = StaticShape3d::new(&Collider3d::CylinderY {
                half_height: (top - bottom) * 0.5,
                radius,
            }) else {
                let _ = self.error.set("invalid route body cylinder".into());
                return Vec::new();
            };
            let pose = PhysicsPose3d::new(
                Vec3::new(x, bottom + (top - bottom) * 0.5, z),
                Quat::IDENTITY,
            );
            let filter = StaticQueryFilter {
                exclude,
                ..Default::default()
            };
            match self.scene.shape_contacts(&cylinder, pose, 0., filter) {
                Ok(result) if result.unsupported_ids.is_empty() => result
                    .contacts
                    .into_iter()
                    .map(|hit| RouteBodyContact {
                        hit_id: hit.id,
                        entity_label: self.labels.get(&hit.id).cloned(),
                        penetration: hit.penetration_depth,
                    })
                    .collect(),
                result => {
                    let _ = self.error.set(match result {
                        Err(e) => e.to_string(),
                        Ok(_) => "unsupported route body contact".into(),
                    });
                    Vec::new()
                }
            }
        }
    }
}

fn physics(
    w: &World,
    q: &ObserveRequest,
    s: SessionSampleStamp,
) -> Result<ObserveResponse, String> {
    let mut data = json!({});
    let mut total = 0;
    let fixed_dt = w
        .get_resource::<nara_app::FixedTime>()
        .map(|t| t.timestep().as_secs_f64());
    #[cfg(feature = "physics-2d")]
    {
        use nara_physics2d::*;
        let physics = w.get_resource::<PhysicsWorld2d>();
        let bodies = entities(w)
            .filter(|&e| w.get::<RigidBody2d>(e).is_some())
            .count();
        let colliders = entities(w)
            .filter(|&e| {
                w.get::<Collider2d>(e).is_some() || w.get::<CompoundCollider2d>(e).is_some()
            })
            .count();
        total += bodies;
        data["2d"] = json!({
            "bodies":bodies,"colliders":colliders,
            "contacts":physics.map(|p|p.committed_contacts().len()),
            "events":w.get_resource::<nara_ecs::Messages<CollisionEvent2d>>().map(|m|m.len()),
            "gravity":physics.map(|p|p.gravity().to_array()),
            "config":{"fixed_dt":fixed_dt,"pixels_per_meter":physics.map(|p|p.pixels_per_meter())}
        });
    }
    #[cfg(feature = "physics-3d")]
    {
        use nara_physics3d::*;
        let physics = w.get_resource::<PhysicsWorld3d>();
        let bodies = entities(w)
            .filter(|&e| w.get::<RigidBody3d>(e).is_some())
            .count();
        let colliders = entities(w)
            .filter(|&e| {
                w.get::<Collider3d>(e).is_some() || w.get::<CompoundCollider3d>(e).is_some()
            })
            .count();
        total += bodies;
        data["3d"] = json!({
            "bodies":bodies,"colliders":colliders,
            "contacts":physics.map(|p|p.committed_contacts().len()),
            "events":w.get_resource::<nara_ecs::Messages<CollisionEvent3d>>().map(|m|m.len()),
            "gravity":physics.map(|p|p.gravity().to_array()),
            "config":{"fixed_dt":fixed_dt}
        });
    }
    Ok(response(q, s, total, total, data))
}

#[cfg(all(test, feature = "physics-3d"))]
mod tests {
    use super::route_probe::Probe;
    use nara_core::Vec3;
    use nara_ecs::World;
    use nara_physics3d::{Collider3d, PhysicsBackend, PhysicsWorld3d, RigidBody3d};
    use nara_scene::spatial::Transform;

    #[test]
    fn route_probe_static_scene_matches_active_physics_world_backend() {
        for backend in [PhysicsBackend::Rapier, PhysicsBackend::Baryx] {
            let Ok(physics) = PhysicsWorld3d::try_with_backend(backend) else {
                continue;
            };
            let mut world = World::new();
            world.spawn((
                RigidBody3d::Static,
                Collider3d::Cuboid {
                    half_extents: Vec3::splat(1.0),
                },
                Transform::default(),
            ));
            let probe = Probe::new(&world, &physics, &[]).expect("probe should construct");
            assert_eq!(probe.backend(), backend);
        }
    }
}

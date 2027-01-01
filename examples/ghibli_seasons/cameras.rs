//! Virtual shots, autofocus, and the interactive orbit camera.

use nara::{prelude::*, scene::Easing};

use crate::{
    seasons::SeasonController,
    world_layout::{CameraShotKind, WATERWHEEL_HUB},
};

#[derive(Resource)]
pub struct ShowcaseCameraRig {
    pub camera_entity: Entity,
    shots: [Entity; CameraShotKind::ALL.len()],
    active: CameraShotKind,
    interactive: bool,
}

pub fn spawn_cameras(world: &mut World, target: RenderTarget, ctrl: &SeasonController) -> Entity {
    let interactive = target == RenderTarget::PrimaryWindow;
    let focus_anchor = world
        .spawn(Transform::from_translation(
            WATERWHEEL_HUB + Vec3::new(-0.23, 0.35, 0.55),
        ))
        .id();
    let shots = CameraShotKind::ALL.map(|kind| {
        let (transform, shot) = authored_shot(kind);
        let mut entity = world.spawn((
            transform,
            VirtualCamera {
                enabled: kind == ctrl.active_shot
                    && !(interactive && kind == CameraShotKind::FreeOrbit),
                projection: Some(shot.projection),
                ..VirtualCamera::pbr_3d()
            },
            shot.lens.expect("authored shot lens"),
        ));
        if kind == CameraShotKind::IntimateCloseup {
            entity.insert(LensTrack {
                focus_target: Some(focus_anchor),
            });
        }
        entity.id()
    });
    let (transform, shot) = authored_shot(ctrl.active_shot);
    let camera_entity = world
        .spawn((
            Camera {
                target,
                render_layers: RenderLayers::DEFAULT.union(crate::MEADOW_LAYER),
                projection: shot.projection,
                ..Camera::pbr_3d()
            },
            CameraBrain::new(0).with_default_blend(0.85, Easing::SineInOut),
            transform,
        ))
        .id();
    if interactive {
        let kind = CameraShotKind::FreeOrbit;
        let (eye, focus, _) = kind.pose();
        let offset = eye - focus;
        // The engine routes orbit input through the physical camera. Its rig pose becomes
        // the brain's fallback shot when the four authored virtual cameras are disabled.
        world.entity_mut(camera_entity).insert((
            authored_shot(kind).1.lens.expect("orbit lens"),
            OrbitCamera3d::default()
                .with_input_seat((ctrl.active_shot == kind).then_some(InputSeatId::PRIMARY))
                .with_focus(focus)
                .with_distance_range(5.0, 95.0)
                .with_distance(offset.length())
                .with_angles(
                    offset.x.atan2(offset.z),
                    (offset.y / offset.length()).asin(),
                )
                .with_orbit_damping(16.0),
        ));
    }
    world.insert_resource(ShowcaseCameraRig {
        camera_entity,
        shots,
        active: ctrl.active_shot,
        interactive,
    });
    camera_entity
}

fn authored_shot(kind: CameraShotKind) -> (Transform, CameraShot) {
    let (eye, mut focus, focal_length_mm) = kind.pose();
    if kind == CameraShotKind::CreekWalk {
        // Keep a forward center ray in the reflected camera's oblique frustum.
        focus.y = 2.1;
    }
    let transform = Transform::from_translation(eye).looking_at(focus, Vec3::Y);
    let shot = CameraShot::new(
        transform.affine(),
        CameraProjection::Perspective {
            fov_y: 0.8,
            near: 0.15,
            far: None,
        },
    )
    .with_lens(CameraLens {
        focal_length_mm,
        f_stop: match kind {
            CameraShotKind::CreekWalk => 5.6,
            CameraShotKind::IntimateCloseup => 2.0,
            _ => 8.0,
        },
        focus_distance: eye.distance(focus),
        ..Default::default()
    });
    (transform, shot)
}

pub fn sync_cameras(world: &mut World, ctrl: &SeasonController, snap: bool) {
    world.resource_scope(|world, mut rig: Mut<ShowcaseCameraRig>| {
        let changed = rig.active != ctrl.active_shot;
        if changed {
            for (kind, entity) in CameraShotKind::ALL.into_iter().zip(rig.shots) {
                let selected = kind == ctrl.active_shot;
                world
                    .get_mut::<VirtualCamera>(entity)
                    .expect("showcase shot")
                    .enabled = selected && !(rig.interactive && kind == CameraShotKind::FreeOrbit);
            }
            rig.active = ctrl.active_shot;
        }
        let camera = rig.camera_entity;
        let live_orbit = rig.interactive && ctrl.active_shot == CameraShotKind::FreeOrbit;
        if let Some(mut orbit) = world.get_mut::<OrbitCamera3d>(camera) {
            if changed {
                orbit.input_seat = live_orbit.then_some(InputSeatId::PRIMARY);
            }
            if live_orbit {
                // Keep Free Orbit focus in the hero valley and pitch safely above terrain & water.
                orbit.focus.x = orbit.focus.x.clamp(-95.0, 95.0);
                orbit.focus.z = orbit.focus.z.clamp(-95.0, 95.0);
                let ground = crate::world_layout::terrain_height(orbit.focus.x, orbit.focus.z)
                    .max(crate::world_layout::BASIN_WATER_Y);
                orbit.focus.y = orbit.focus.y.clamp(ground + 1.0, 48.0);
                let dist = orbit.distance.max(5.0);
                let horiz = Vec2::new(orbit.yaw.sin(), orbit.yaw.cos()) * dist;
                let eye_ground = crate::world_layout::terrain_height(
                    orbit.focus.x + horiz.x,
                    orbit.focus.z + horiz.y,
                )
                .max(crate::world_layout::BASIN_WATER_Y)
                    + 0.95;
                let min_pitch = ((eye_ground - orbit.focus.y) / dist)
                    .clamp(-0.95, 0.95)
                    .asin()
                    .max(0.04);
                orbit.pitch = orbit.pitch.clamp(min_pitch, 1.32);
            }
        }
        let enabled = ctrl.active_shot == CameraShotKind::IntimateCloseup
            && !world.resource::<crate::ShowcaseQuality>().skip_post;
        let mut optics = world
            .get_mut::<DepthOfFieldSettings>(camera)
            .expect("showcase optics");
        if optics.enabled != enabled {
            optics.enabled = enabled;
        }
        if snap && !live_orbit {
            let shot = rig.shots[ctrl.active_shot as usize];
            let mut brain = world
                .get_mut::<CameraBrain>(camera)
                .expect("showcase brain");
            if changed || brain.active() != Some(shot) || brain.transition().is_some() {
                brain.blend_state_mut().queue_cut(shot, 0.0);
            }
            if changed {
                world
                    .get_mut::<Camera>(camera)
                    .expect("showcase camera")
                    .reset_history();
            }
        } else if changed {
            world
                .get_mut::<CameraBrain>(camera)
                .expect("showcase brain")
                .clear_timeline_override();
        }
    });
}

#[test]
fn snap_interrupts_a_blend_to_the_already_active_shot() {
    let mut world = World::new();
    world.insert_resource(crate::ShowcaseQuality::default());
    let ctrl = SeasonController {
        active_shot: CameraShotKind::CreekWalk,
        ..Default::default()
    };
    let camera = spawn_cameras(&mut world, RenderTarget::PrimaryWindow, &ctrl);
    world
        .entity_mut(camera)
        .insert(DepthOfFieldSettings::default());
    let target = world.resource::<ShowcaseCameraRig>().shots[ctrl.active_shot as usize];
    {
        let mut brain = world.get_mut::<CameraBrain>(camera).unwrap();
        let state = brain.blend_state_mut();
        let from = authored_shot(CameraShotKind::HeroPanorama).1;
        state.retarget(Some(target), from, 1.0, Easing::Linear, true);
        state.advance(0.5, authored_shot(ctrl.active_shot).1, CameraShot::mix);
        assert_eq!(brain.active(), Some(target));
        assert_eq!(brain.blend_progress(), 0.5);
    }

    sync_cameras(&mut world, &ctrl, true);
    let mut brain = world.get_mut::<CameraBrain>(camera).unwrap();
    assert_eq!(
        brain.blend_state_mut().timeline_shot(Some),
        Some((target, Some(0.0)))
    );
}

use super::*;

#[derive(Default, Resource)]
pub(super) struct Score(pub(super) u32);

pub(super) fn digest(world: &World) -> Result<ReplayObservation, ReplaySampleError> {
    let mut bytes = [0; 32];
    bytes[..4].copy_from_slice(&world.resource::<Score>().0.to_le_bytes());
    Ok(ReplayObservation::digest_only(bytes))
}

pub(super) fn fixture() -> App {
    let mut app = App::new();
    app.add_plugins((InputPlugin, FixedInputReplayPlugin))
        .unwrap();
    app.init_resource::<Score>().unwrap();
    app.insert_resource(ActionMaps::new(
        ActionMap::from_bindings([ActionBinding::key(
            ActionId::new("fire").unwrap(),
            KeyCode::Space,
        )])
        .unwrap(),
    ))
    .unwrap();
    app.add_systems(
        CoreStage::FixedUpdate,
        (|input: Res<FixedActionState>, mut score: ResMut<Score>| {
            score.0 += u32::from(input.button("fire"));
            score.0 += u32::from(input.just_pressed("fire")) * 10;
        })
        .in_set(FixedUpdateSet::Simulate),
    )
    .unwrap();
    app
}

pub(super) fn edit(app: &mut App) -> nara_ecs::Mut<'_, FixedInputReplay> {
    app.world_mut().unwrap().resource_mut::<FixedInputReplay>()
}

pub(super) fn send_space(app: &mut App, phase: ButtonTransitionPhase) {
    app.world_mut()
        .unwrap()
        .write_message(InputEdge::primary(InputEdgeKind::Key {
            key: KeyCode::Space,
            phase,
        }))
        .unwrap();
}

pub(super) fn sample_log() -> ReplayLog {
    let mut app = fixture();
    edit(&mut app)
        .start_recording_with_metadata(
            digest,
            ReplayMetadata {
                seed: Some(31),
                ..Default::default()
            },
        )
        .unwrap();
    for _ in 0..4 {
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    }
    edit(&mut app).finish_recording().unwrap()
}

pub(super) fn recording_with_buffered_press() -> ReplayLog {
    let mut recorder = fixture();
    edit(&mut recorder).start_recording(digest);
    send_space(&mut recorder, ButtonTransitionPhase::Pressed);
    recorder
        .update_with_delta(FixedTime::DEFAULT_TIMESTEP * 3)
        .unwrap();
    edit(&mut recorder).finish_recording().unwrap()
}

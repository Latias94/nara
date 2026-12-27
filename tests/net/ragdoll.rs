use nara::{
    app::App,
    input::InputPlugin,
    net::{
        NetError,
        input::QuantizedInputFrame,
        reelback_core::RollbackBackend,
        rollback::{NaraSimulation, RollbackWorldRunner},
    },
    physics3d::ragdoll::RagdollBodies3d,
};

#[test]
fn rollback_rejects_the_ragdoll_proxy_owner() {
    let mut app = App::new();
    app.add_plugins(InputPlugin).unwrap();
    app.init_resource::<RagdollBodies3d>().unwrap();
    assert!(matches!(
        RollbackWorldRunner::new(app),
        Err(NetError::UnsupportedRollbackResource("RagdollBodies3d"))
    ));
}

#[test]
fn adding_a_ragdoll_owner_after_admission_rejects_capture() {
    let mut app = App::new();
    app.add_plugins(InputPlugin).unwrap();
    let runner = RollbackWorldRunner::new(app).unwrap();
    let mut simulation = NaraSimulation::<QuantizedInputFrame>::new(runner).unwrap();
    simulation
        .runner_mut()
        .app_mut()
        .init_resource::<RagdollBodies3d>()
        .unwrap();
    let audit = simulation.runner().coverage_audit();
    assert!(audit.missing_capture.contains(&"RagdollBodies3d"));
    assert!(audit.missing_digest.contains(&"RagdollBodies3d"));
    let mut slot = None;
    assert!(matches!(
        simulation.capture(&mut slot),
        Err(NetError::UnsupportedRollbackResource("RagdollBodies3d"))
    ));
    assert!(slot.is_none());
    assert!(!simulation.is_tainted());
}

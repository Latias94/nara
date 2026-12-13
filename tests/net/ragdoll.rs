use nara::{
    app::App,
    input::InputPlugin,
    net::{NetError, rollback::RollbackWorldRunner},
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

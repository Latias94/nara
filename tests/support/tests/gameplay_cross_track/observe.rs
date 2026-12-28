use super::*;
use nara_app::RuntimeInstance;
use nara_dev_runtime::{
    DevLaunchMode, DevRuntimeBindingsPlugin, DevRuntimeHost,
    dev_channel::{DevChannelClient, DevChannelHost, DevFrameKind},
    session_rpc::{
        ObserveFilter, ObserveRequest, ObserveResponse, ObserveView, SessionRpcRequest,
        SessionRpcResponse, wire,
    },
};
use nara_reflect::{
    ComponentRegistryPlugin, ComponentSchemaCatalog, ComponentTypeId, ComponentValue,
    RuntimeAccessError, RuntimeAccessOperation, RuntimeCapabilities, Schema,
};
use nara_scene::{
    LiveEntityAddress, SceneAsset, SceneManager, ScenePlugin,
    authoring::{SceneDocument, SceneEntity, builtin_component_schemas},
    bridge::*,
    cook::cook_flattened_scene,
    switch_scene_asset_sync,
};
use serde_json::json;
use std::time::{Duration, Instant};
fn query(rt: &mut RuntimeInstance, entity: EntityUuid) -> ObserveResponse {
    let mut peer = DevChannelHost::bind().unwrap();
    let mut bootstrap = vec![];
    peer.write_bootstrap(&mut bootstrap).unwrap();
    let client = DevChannelClient::connect(peer.address(), bootstrap.as_slice()).unwrap();
    let mut host = DevRuntimeHost::new(DevLaunchMode::Headless, Some(client));
    let request = SessionRpcRequest::Observe(ObserveRequest {
        view: ObserveView::Components,
        filter: ObserveFilter {
            entity_uuid: Some(entity.to_string()),
            component: Some(GameplayStatus::COMPONENT_ID.into()),
            ..Default::default()
        },
        fence: None,
        max_bytes: None,
    });
    let frame = wire::encode_request(&request).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut seq = None;
    loop {
        host.poll_commands(rt).unwrap();
        if seq.is_none() {
            match peer.send_frame(frame.clone()) {
                Ok(id) => seq = Some(id),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => panic!("{e}"),
            }
        }
        while let Some(reply) = peer.try_recv().unwrap() {
            if reply.kind == DevFrameKind::Ack && Some(reply.sequence) == seq {
                let response = wire::decode_response(&reply).unwrap();
                let SessionRpcResponse::Observe(data) = response else {
                    panic!("{response:?}")
                };
                return data;
            }
        }
        assert!(Instant::now() < deadline, "missing Components reply");
        std::thread::yield_now();
    }
}
#[test]
fn scene_provider_exposes_exact_status_and_bridge_rejects_mutation() {
    let mut app = App::new();
    let cat = catalog(&sword());
    app.insert_resource(GameplayRuntime::new(cat.clone()))
        .unwrap()
        .add_plugins((
            ComponentRegistryPlugin,
            nara_asset::AssetPlugin,
            ScenePlugin,
            GameplayPlugin,
            DevRuntimeBindingsPlugin,
        ))
        .unwrap();
    let id = "0193f100-2222-7000-8000-000000000001";
    let mut doc = SceneDocument::new(id.parse().unwrap());
    let [view, empty] = [7, 8].map(|n| EntityUuid::try_from_bytes([n; 16]).unwrap());
    doc.entities.extend([
        SceneEntity::new(view, "Status"),
        SceneEntity::new(empty, "Empty"),
    ]);
    let schemas =
        ComponentSchemaCatalog::from_components(builtin_component_schemas().unwrap()).unwrap();
    let bytes = cook_flattened_scene(&doc, &schemas).unwrap().bytes;
    let world = app.world_mut().unwrap();
    let instance = switch_scene_asset_sync(
        world,
        id.parse().unwrap(),
        &SceneAsset::from_cooked(bytes).unwrap(),
    )
    .unwrap();
    let address = |entity| LiveEntityAddress { instance, entity };
    let [live, blank] = [view, empty].map(|e| {
        world
            .resource::<SceneManager>()
            .resolve_live_entity(world, address(e))
            .unwrap()
    });
    world.entity_mut(live).insert(GameplayStatus::default());
    app.add_systems(
        CoreStage::FixedUpdate,
        (|runtime: Res<GameplayRuntime>, mut state: ResMut<GameplayState>| {
            let mut frame = tick(&state);
            frame.commands = vec![
                GameplayCommand::Spawn(actor(1)),
                GameplayCommand::Spawn(actor(2)),
                transition(actor(1), "strike", None),
            ];
            runtime.step(&mut state, &frame).unwrap();
        })
        .in_set(GameplaySet::Simulate),
    )
    .unwrap();
    let mut rt = RuntimeInstance::start(app).unwrap();
    rt.drive(FixedTime::DEFAULT_TIMESTEP).unwrap();
    let before = rt.world().resource::<GameplayState>().clone();
    let digest = simulation_digest(&before, &cat).unwrap();
    let observation = query(&mut rt, view);
    let items = observation.data["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["entity_uuid"], view.to_string());
    let list = items[0]["components"].as_array().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["component"], GameplayStatus::COMPONENT_ID);
    let fields = list[0]["fields"].as_array().unwrap();
    assert_eq!(fields.len(), 7);
    let actual: serde_json::Map<_, _> = fields
        .iter()
        .map(|f| (f["path"].as_str().unwrap().to_owned(), f["value"].clone()))
        .collect();
    let prefix = u64::from_be_bytes(before.binding.catalog_digest.0[..8].try_into().unwrap());
    assert_eq!(
        json!(actual),
        json!({
            "actor_count": 2,
            "sim_tick": 1,
            "active_effect_count": 0,
            "active_ability_count": 1,
            "pending_settled_count": 1,
            "catalog_id": "relay",
            "digest_hex_prefix": format!("{prefix:016x}")
        })
    );
    rt.with_driver_scope(|scope| {
        scope.with_world_mut(|world| {
            let component = ComponentTypeId::try_new(GameplayStatus::COMPONENT_ID).unwrap();
            let value = world
                .resource::<RuntimeCapabilities>()
                .read_component(world, live, &component)
                .unwrap();
            let session = RuntimeBridgeSession::open(world, Default::default()).unwrap();
            for (op, operation) in [
                (
                    RuntimeOp::WriteField {
                        target: address(view),
                        component: component.clone(),
                        path: "sim_tick".parse().unwrap(),
                        value: ComponentValue::U64(55),
                    },
                    RuntimeAccessOperation::Write,
                ),
                (
                    RuntimeOp::InsertComponent {
                        target: address(empty),
                        component: component.clone(),
                        value,
                    },
                    RuntimeAccessOperation::Insert,
                ),
                (
                    RuntimeOp::RemoveComponent {
                        target: address(view),
                        component: component.clone(),
                    },
                    RuntimeAccessOperation::Remove,
                ),
            ] {
                let reply = execute_runtime_batch(
                    world,
                    RuntimeBatchRequest {
                        protocol_version: RUNTIME_BRIDGE_PROTOCOL_VERSION,
                        session,
                        expected_revision: None,
                        operations: vec![op],
                    },
                );
                assert_eq!(
                    reply.results,
                    [RuntimeOpResult::Error(RuntimeBridgeError::Access(
                        RuntimeAccessError::Unauthorized {
                            component: component.clone(),
                            operation
                        }
                    ))]
                );
                assert!(world.get::<GameplayStatus>(blank).is_none());
                assert_eq!(
                    world.get::<GameplayStatus>(live),
                    Some(&project_status(&before))
                );
                assert_eq!(world.resource::<GameplayState>(), &before);
                assert_eq!(simulation_digest(world.resource(), &cat).unwrap(), digest);
            }
        })
    })
    .unwrap();
}

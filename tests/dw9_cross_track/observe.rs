use nara_app::{App, FrameIntent, RuntimeInstance, RuntimeTimeSettings};
use nara_asset::AssetPlugin;
use nara_audio::{AudioBusId, AudioClip, AudioMixer, AudioPlugin, MasteringProfile};
use nara_dev_runtime::{
    DevLaunchMode, DevRuntimeBindingsPlugin, DevRuntimeHost, LifecycleTestHost,
    dev_channel::{
        DevChannelClient, DevChannelFrame, DevChannelHost, DevControlCommand, DevControlEvent,
        DevControlRequest, DevFrameKind,
    },
    providers::SyntheticInputCorrelations,
    session_rpc::*,
};
use nara_ecs::{IntoScheduleConfigs, NonSendMut, ResMut, bevy_ecs::system::SystemState};
use nara_input::*;
use nara_ui::{
    core::{ActiveInputDevice, InputEvent, SeatId, layout::ViewportMetrics},
    *,
};
use nara_window::WindowId;
use std::time::{Duration, Instant};

const SECRETS: [&str; 8] = [
    "password_113",
    "preedit_113",
    "commit_113",
    "clipboard_113",
    "key_113",
    "debug_113",
    "device_113",
    "path_113",
];

struct Channel {
    peer: DevChannelHost,
    host: DevRuntimeHost,
    runtime: RuntimeInstance,
    lease: u64,
}
impl Channel {
    fn start(mut app: App) -> Self {
        app.world_mut()
            .unwrap()
            .resource_mut::<RuntimeTimeSettings>()
            .set_paused(true);
        let mut peer = DevChannelHost::bind().unwrap();
        let mut bootstrap = vec![];
        peer.write_bootstrap(&mut bootstrap).unwrap();
        let client = DevChannelClient::connect(peer.address(), bootstrap.as_slice()).unwrap();
        let mut channel = Self {
            peer,
            host: DevRuntimeHost::new(DevLaunchMode::Headless, Some(client)),
            runtime: RuntimeInstance::start(app).unwrap(),
            lease: 0,
        };
        let frame = channel.exchange(
            DevControlRequest {
                command: DevControlCommand::AcquireLease {
                    client_id: "dw9".into(),
                },
                lease_id: None,
            }
            .into_frame(),
        );
        let DevControlEvent::LeaseGranted { lease_id } =
            DevControlEvent::from_frame(&frame).unwrap()
        else {
            panic!("missing lease")
        };
        channel.lease = lease_id;
        channel
    }
    fn exchange(&mut self, request: DevChannelFrame) -> DevChannelFrame {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut sequence = None;
        loop {
            self.host.poll_commands(&mut self.runtime).unwrap();
            if self.runtime.pending_control().is_some() {
                self.runtime.drive(Duration::ZERO).unwrap();
            }
            if sequence.is_none() {
                match self.peer.send_frame(request.clone()) {
                    Ok(seq) => sequence = Some(seq),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => (),
                    Err(e) => panic!("{e}"),
                }
            }
            while let Some(frame) = self.peer.try_recv().unwrap() {
                // Scan the actual wire, including event, receipt and error frames.
                let payload = String::from_utf8_lossy(&frame.payload);
                for secret in SECRETS {
                    assert!(
                        !payload.contains(secret) && !frame.topic.contains(secret),
                        "leaked {secret}"
                    );
                }
                if frame.kind == DevFrameKind::Ack && Some(frame.sequence) == sequence {
                    return frame;
                }
            }
            assert!(Instant::now() < deadline, "missing channel acknowledgement");
            std::thread::yield_now();
        }
    }
    fn rpc(&mut self, request: SessionRpcRequest) -> SessionRpcResponse {
        wire::decode_response(&self.exchange(wire::encode_request(&request).unwrap())).unwrap()
    }
    fn run(&mut self, op: RunOp) -> RunResponse {
        let response = self.rpc(SessionRpcRequest::Run(RunRequest {
            lease_id: self.lease,
            op,
        }));
        let SessionRpcResponse::Run(run) = response else {
            panic!("{response:?}")
        };
        run
    }
    fn observe(
        &mut self,
        view: ObserveView,
        domain: CausalDomain,
        mode: CausalMode,
        target_id: Option<u64>,
    ) -> ObserveResponse {
        let query = CausalObserveQuery {
            domain,
            mode,
            target_id,
            window: None,
            seat: None,
            since: None,
        };
        let response = self.rpc(SessionRpcRequest::Observe(ObserveRequest {
            view,
            filter: ObserveFilter {
                causal: Some(query),
                ..Default::default()
            },
            fence: None,
            max_bytes: None,
        }));
        let SessionRpcResponse::Observe(r) = response else {
            panic!("{response:?}")
        };
        r
    }
}

fn menu(app: &mut App) -> CollectionFrame {
    let mut doc = UiDocument::from_fretb(
        include_bytes!("../../crates/nara_ui/tests/fixtures/control_reload.fretb"),
        "Hud",
    )
    .unwrap();
    doc.prepare(ViewportMetrics::new([480., 320.]), 1., 0.)
        .unwrap();
    let mut list = doc
        .attach_collection(doc.root(), CollectionConfig::default())
        .unwrap();
    let rows = IndexedCollectionSource::new((0..1000).map(|i| (i, SECRETS.join(" ")))).unwrap();
    let frame = list.project(&mut doc, &rows, 400., |_, text| text).unwrap();
    doc.prepare(ViewportMetrics::new([480., 320.]), 1., 0.)
        .unwrap();
    let w = app.world_mut().unwrap();
    w.insert_resource(rows);
    let surface = w.non_send_mut::<Ui>().mount_overlay(doc);
    let mut menus = SystemState::<MenuFocusCoordinator>::new(w);
    menus
        .get_mut(w)
        .unwrap()
        .open(MenuFocusScope {
            id: MenuScopeId(73),
            surface,
            window: WindowId::PRIMARY,
            seat: InputSeatId::PRIMARY,
            priority: 300,
            context: ActionContext::navigation(),
            modal: true,
            initial_focus: FocusKey {
                scope: SECRETS[5].into(),
                item: "previous".into(),
            },
            return_focus: None,
        })
        .unwrap();
    // The hostless game routes only navigation decisions accepted by the focused Fret control.
    app.add_systems(
        FrameIntent,
        (move |mut input: ResMut<InputFrame>, mut ui: NonSendMut<Ui>| {
            for i in 0..input.edges().len() {
                if input.navigation_sample(i)
                    == Some(NavigationSample::Button(NavigationAction::Confirm))
                {
                    let response =
                        ui.document_mut(surface)
                            .unwrap()
                            .dispatch(InputEvent::Confirm {
                                device: ActiveInputDevice::Keyboard,
                                seat: SeatId::PRIMARY,
                            });
                    if response.consumed {
                        input.consume_by(i, InputConsumptionOwner::Ui);
                    }
                }
            }
        })
        .in_set(InputSet::RouteUi),
    )
    .unwrap();
    frame
}

fn event(kind: SyntheticInputKind) -> TickInputEvent {
    TickInputEvent {
        tick_offset: 0,
        seat: 0,
        kind,
    }
}

#[test]
fn live_producers_correlate_ui_consumption_and_redact_wire_data() {
    use CausalMode::*;
    use SyntheticInputKind::*;
    let mut app = App::new();
    app.add_plugins((
        AssetPlugin,
        InputPlugin,
        AudioPlugin::mock(),
        UiPlugin,
        DevRuntimeBindingsPlugin,
    ))
    .unwrap();
    app.insert_resource(LifecycleTestHost::default()).unwrap();
    app.insert_resource(InputTrace::with_capacity(128)).unwrap();
    let map = ActionMapBuilder::gameplay()
        .bind_key(SECRETS[4], KeyCode::Enter)
        .unwrap()
        .build()
        .unwrap();
    app.insert_resource(ActionMaps::new(map)).unwrap();
    let frame = menu(&mut app);
    let mut mixer = app.world_mut().unwrap().resource_mut::<AudioMixer>();
    mixer
        .set_mastering_profile(MasteringProfile::ProductionSafe)
        .unwrap();
    let bus = AudioBusId::new(SECRETS.join("_"));
    mixer.add_bus(bus.clone()).unwrap();
    let clip = AudioClip::from_mono_f32(48000, &[0.9; 8192]).unwrap();
    let mut limits = mixer.voice_limits();
    limits.physical = 8;
    mixer.set_voice_limits(limits).unwrap();
    for _ in 0..8 {
        mixer.play_one_shot(&clip, &bus).unwrap();
    }
    assert!(mixer.play_one_shot(&clip, &bus).is_err());
    assert!(mixer.render_mock_pcm(&mut [0.; 4096]));
    let epoch = mixer.audio_epoch().get();
    let voice = *mixer.voice_decisions().last().unwrap();
    let mut c = Channel::start(app);
    let run = c.run(RunOp::StepFixed {
        ticks: 1,
        actions: vec![],
        inputs: vec![
            event(KeyDown {
                code: "Enter".into(),
                text: Some(SECRETS[0].into()),
            }),
            event(Text {
                text: SECRETS[3].into(),
            }),
            event(ImeBegin {
                window: 1,
                composition: 1,
            }),
            event(ImePreedit {
                window: 1,
                composition: 1,
                text: SECRETS[1].into(),
                cursor: None,
            }),
            event(ImeCommit {
                window: 1,
                composition: 1,
                text: SECRETS[2].into(),
            }),
        ],
    });
    assert_eq!(run.input_receipts.len(), 5);
    assert!(run.input_receipts.iter().all(|r| r.accepted));
    assert!(run.input_receipts[0].consumed_by_ui);
    assert!(!run.input_receipts[1].consumed_by_ui);
    let w = c.runtime.world();
    let id = w
        .resource::<SyntheticInputCorrelations>()
        .for_message(0)
        .unwrap();
    let ledger = w.resource::<InputCorrelationLedger>();
    assert_eq!(
        ledger.disposition(id),
        Some(InputDisposition {
            owner: InputConsumptionOwner::Ui,
            reason: InputDispositionReason::Consumed,
        })
    );
    let edge = ledger
        .records(id)
        .find(|r| {
            r.owner == InputConsumptionOwner::Ui && r.reason == InputDispositionReason::Consumed
        })
        .unwrap()
        .edge_id;
    let revision = w
        .resource::<ActionMaps>()
        .evaluator()
        .revision(InputSeatId::PRIMARY);
    assert!(revision.0 > 0);
    assert!(
        w.resource::<InputTrace>()
            .records()
            .any(|r| r.event_id == edge
                && r.binding_revision == revision
                && r.stage == InputTraceStage::Consumed
                && r.binding_id.is_some())
    );
    assert!(!w.resource::<FixedActionState>().pressed(SECRETS[4]));
    let focus = w.non_send::<Ui>().causal_snapshot().focus.node_id.unwrap();
    let audio = c
        .observe(ObserveView::Audio, CausalDomain::Audio, Summary, None)
        .data;
    assert_eq!(audio["available"], true);
    assert_eq!(audio["audio_epoch"], epoch);
    assert_eq!(audio["voices"]["rejected"], 1);
    assert!(audio["master"]["pre_limiter_peak"].as_f64().unwrap() > 1.);
    assert!(audio["master"]["gain_reduction_db"].as_f64().unwrap() > 0.);
    let why = c
        .observe(
            ObserveView::Audio,
            CausalDomain::Audio,
            Why,
            Some(voice.request_id),
        )
        .data;
    assert_eq!(why["why"]["request_id"], voice.request_id);
    assert_eq!(
        why["why"]["outcome"],
        nara_audio::VoiceAdmissionOutcome::Rejected as u8
    );
    assert_eq!(why["why"]["reason"], voice.reason as u8);
    assert_eq!(why["why"]["audio_epoch"], epoch);
    let ui = c
        .observe(ObserveView::Ui, CausalDomain::Ui, Why, Some(focus))
        .data;
    assert_eq!(ui["available"], true);
    assert_eq!(ui["focus"]["scope_id"], 73);
    assert_eq!(ui["focus"]["modal_depth"], 1);
    assert_eq!(ui["focus"]["node_id"], focus);
    assert_eq!(ui["why"]["target_id"], focus);
    assert_eq!(ui["virtualization"]["total_items"], 1000);
    assert_eq!(ui["virtualization"]["mounted_items"], frame.mounted);
    assert_eq!(ui["virtualization"]["visible_items"], frame.visible);
    assert!(frame.mounted >= frame.visible && frame.visible > 0);
    let input = c
        .observe(ObserveView::Status, CausalDomain::Input, Why, Some(edge))
        .data;
    let input = &input["input"];
    assert_eq!(input["available"], true);
    assert_eq!(input["binding_revision"], revision.0);
    assert_eq!(input["why"]["event_id"], edge);
    assert_eq!(input["why"]["consumed_by"], InputConsumptionOwner::Ui as u8);
    assert_eq!(input["why"]["fixed_action_emitted"], false);
    let fault = c.run(RunOp::Action {
        action_id: "test.audio_interrupted".into(),
        args: Default::default(),
    });
    assert!(fault.action_receipts[0].ok);
    let lifecycle = c
        .observe(ObserveView::Status, CausalDomain::Lifecycle, History, None)
        .data;
    let lifecycle = &lifecycle["lifecycle"];
    assert_eq!(lifecycle["available"], true);
    assert_eq!(lifecycle["generations"][4], epoch);
    assert_eq!(
        lifecycle["audio"]["phase"],
        nara_window::RecoveryPhase::Invalidated as u8
    );
    assert!(!lifecycle["history"].as_array().unwrap().is_empty());
}

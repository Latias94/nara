use nara_app::{
    App, ConfirmedEffectQueue, FixedClockSnapshot, FixedTime, PausePolicy, RuntimeInstance,
    RuntimeTelemetry, SessionPauseMode,
};
use nara_ecs::World;
use nara_input::{ActionMapBuilder, ActionMaps, InputPlugin, InputSeatId, KeyCode};
use nara_platform::{mock::MockPlatformAdapter, *};
use nara_reflect::Schema;
use nara_save::{manager::*, *};
use nara_test_support::{nara_dev_runtime, nara_input, nara_platform, nara_save, nara_video};
use nara_video::*;
use std::time::Duration;

pub const STEP: Duration = FixedTime::DEFAULT_TIMESTEP;
pub const STORE: &str = "store";
pub const PROFILE: &str = "private-boss-profile";
pub const SLOT: &str = "victory";
pub const REMOTE: InputSeatId = InputSeatId::new(1);

#[derive(Clone, Debug, PartialEq, Schema)]
#[schema(crate = "nara_reflect", id = "game.Victory", version = 1)]
pub struct Progress {
    pub stars: u32,
    pub outbox: Vec<u8>,
    pub note: String,
}

pub struct Game {
    pub runtime: RuntimeInstance,
    pub platform: PlatformHost,
    pub sdk: MockPlatformAdapter,
    pub commands: PlatformCommands,
    pub effects: ConfirmedEffectQueue<AchievementDelivery, AchievementKey>,
    pub outbox: AchievementOutbox,
    pub directory: tempfile::TempDir,
    pub player: VideoPlayer<MockVideoDecoder>,
    pub clock: MediaClock,
    pub cue: CutsceneSyncCue,
}

impl Game {
    pub fn new(mode: SessionPauseMode) -> Self {
        let mut app = App::new();
        let mut clock = app.capture_fixed_clock().unwrap().parts();
        clock.tick = 738;
        clock.elapsed = STEP * 738;
        app.import_fixed_clock(FixedClockSnapshot::try_from_parts(clock).unwrap())
            .unwrap();
        app.add_plugins((InputPlugin, nara_dev_runtime::DevRuntimeBindingsPlugin))
            .unwrap();
        let world = app.world_mut().unwrap();
        world.resource_mut::<PausePolicy>().mode = mode;
        for seat in [InputSeatId::PRIMARY, REMOTE] {
            let map = ActionMapBuilder::gameplay()
                .bind_key("attack", KeyCode::Space)
                .unwrap()
                .build()
                .unwrap();
            world
                .resource_mut::<ActionMaps>()
                .insert(seat, map)
                .unwrap();
        }
        let mut platform = PlatformHost::new(8);
        let sdk = MockPlatformAdapter::new(STORE);
        platform.register(Box::new(sdk.clone())).unwrap();
        let mut game = Self {
            runtime: RuntimeInstance::start(app).unwrap(),
            platform,
            sdk,
            commands: PlatformCommands::new(8),
            effects: Default::default(),
            outbox: AchievementOutbox::new(STORE, PROFILE).unwrap(),
            directory: tempfile::tempdir().unwrap(),
            player: VideoPlayer::new(MockVideoDecoder::default(), Default::default()),
            clock: MediaClock::new(
                MediaClockMode::Monotonic,
                StreamGeneration(0),
                0,
                MediaTime(0),
            ),
            cue: CutsceneSyncCue {
                sequence: 0,
                start_tick: 742,
                offset: MediaTime(0),
            },
        };
        assert_eq!(game.capability(), CapabilityStatus::Available);
        assert_eq!(
            game.commands.depth()
                + game.platform.in_flight()
                + game.platform.ingress().depth()
                + game.player.buffered()
                + game.effects.pending_count(),
            0
        );
        assert!(game.outbox.entries().is_empty());
        assert!(game.slot().snapshot().is_none());
        let PlatformResponse::Identity(account) = game.request(PlatformCommand::Refresh).unwrap()
        else {
            panic!("missing platform identity")
        };
        assert_eq!(account, "player-0");
        game
    }
    pub fn world<R>(&mut self, operation: impl FnOnce(&mut World) -> R) -> R {
        let result = self
            .runtime
            .with_driver_scope(|scope| scope.with_world_mut(operation))
            .unwrap();
        assert!(result.post_operation_fault.is_none());
        result.output
    }
    pub fn tick(&self) -> u64 {
        self.runtime.world().resource::<FixedTime>().tick()
    }
    pub fn telemetry(&self) -> &RuntimeTelemetry {
        self.runtime.world().resource()
    }
    pub fn store(&self) -> SaveStore<FileSaveBackend> {
        SaveStore::in_dir(self.directory.path())
    }
    pub fn slot(&self) -> ManagedSaveSlot<Progress, FileSaveBackend> {
        ManagedSaveSlot::with_store_blocking(
            SaveManagerConfig::for_app("victory", SLOT).unwrap(),
            self.store(),
        )
    }
    pub fn capability(&self) -> CapabilityStatus {
        self.platform
            .capabilities()
            .get(STORE)
            .capabilities
            .achievements
    }
    pub fn pump(&mut self) -> PlatformIngress {
        self.platform
            .pump_with_clock(Default::default(), || Duration::ZERO)
            .unwrap();
        let mut ingress = PlatformIngress::default();
        self.platform.stage_ingress(&mut ingress);
        ingress
    }
    pub fn dispatch(&mut self, command: PlatformCommand) -> PlatformRequestId {
        let id = self.commands.try_push(STORE, 0, command).unwrap();
        assert_eq!(self.platform.dispatch_commands(&mut self.commands, 1), 1);
        id
    }
    pub fn request(&mut self, command: PlatformCommand) -> Result<PlatformResponse, PlatformError> {
        let id = self.dispatch(command);
        let mut ingress = self.pump();
        assert_eq!(ingress.depth(), 1);
        let PlatformEvent::Completed(received, result) = ingress.drain().next().unwrap() else {
            panic!("missing SDK reply")
        };
        assert_eq!(received, id);
        result
    }
}

pub fn config(format: PixelFormat, coded_size: [u32; 2]) -> VideoStreamConfig {
    VideoStreamConfig {
        codec: VideoCodec::Intra,
        format,
        coded_size,
        profile: 0,
        bit_depth: 8,
        color: Default::default(),
        codec_private: vec![],
    }
}

pub fn packet(generation: StreamGeneration, pts: MediaTime) -> EncodedVideoPacket {
    EncodedVideoPacket {
        generation,
        pts,
        track: 1,
        dts: None,
        keyframe: true,
        data: vec![1].into(),
        duration: STEP,
    }
}

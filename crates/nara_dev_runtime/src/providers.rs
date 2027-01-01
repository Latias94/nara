//! Subsystem observation, patch, sync, input, action, event, and paused-maintenance hooks.

use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use nara_app::{
    App, CoreStage, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId,
    RollbackCompatibility,
};
use nara_dev_protocol::session_rpc::{
    ActionReceipt, CausalDomain, DevEventEnvelope, InputReceipt, ObserveRequest, ObserveResponse,
    ObserveView, PatchRequest, PatchResponse, ReloadSyncReceipt, ReloadSyncStage,
    SessionSampleStamp, StepUntilCondition, SyncRequest, TickInputEvent,
};
use nara_ecs::{Resource, World};
use serde_json::{Map, Value};

/// Bounded bridge from the message IDs returned by the ECS to the input ledger.
/// A single injection (for example a key with text) can produce several messages.
#[derive(Resource, Default)]
pub struct SyntheticInputCorrelations {
    messages: BTreeMap<usize, nara_input::InputCorrelationId>,
    pub(crate) injecting: Option<nara_input::InputCorrelationId>,
}
impl SyntheticInputCorrelations {
    /// The ID of the event being admitted by a custom input handler.
    pub fn injecting(&self) -> Option<nara_input::InputCorrelationId> {
        self.injecting
    }
    pub fn for_message(&self, message: usize) -> Option<nara_input::InputCorrelationId> {
        self.messages.get(&message).copied()
    }
    pub fn record_message(&mut self, message: usize, id: nara_input::InputCorrelationId) {
        self.messages.insert(message, id);
        if self.messages.len() > nara_input::InputCorrelationLedger::CAPACITY {
            self.messages.pop_first();
        }
    }
}

/// Optional outer-world snapshots for isolated test hosts and producers in a separate world.
/// Unpublished domains fall through to their live owner. No producer internals are required.
#[derive(Resource, Default)]
pub struct ObservedCausality {
    pub input: Option<(
        nara_input::InputCausalSnapshot,
        Option<nara_input::InputWhyDecision>,
    )>,
    #[cfg(feature = "ui-inspect")]
    pub ui: Option<(nara_ui::UiCausalSnapshot, Option<nara_ui::UiWhyDecision>)>,
    #[cfg(feature = "audio")]
    pub audio: Option<(
        nara_audio::AudioCausalSnapshot,
        Option<nara_audio::AudioWhyDecision>,
    )>,
}

/// Reports whether the initial content owned by a subsystem is ready to use.
pub trait DevRuntimeObservationProvider: Send + Sync + 'static {
    fn content_ready(&self, world: &World) -> bool;
}

impl<F: Fn(&World) -> bool + Send + Sync + 'static> DevRuntimeObservationProvider for F {
    fn content_ready(&self, world: &World) -> bool {
        self(world)
    }
}

/// Pumps subsystem work on the runtime thread, including during paused frames.
pub trait DevRuntimeControlProvider: Send + Sync + 'static {
    fn maintain(&self, world: &mut World);
}

impl<F: Fn(&mut World) + Send + Sync + 'static> DevRuntimeControlProvider for F {
    fn maintain(&self, world: &mut World) {
        self(world);
    }
}

/// Presentation and renderer-generation state observed by the runtime host.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DevOutputStatus {
    pub presented_frame: Option<u64>,
    pub submitted_frame: Option<u64>,
    pub renderer_generation: Option<u64>,
    pub renderer_fallback: bool,
    pub device_lost: bool,
}

/// An extracted camera and its backend-owned view identity. The runtime has no
/// dependency on the frame crate, so only the sprite snapshot interprets the ID.
pub struct DevCameraView<'a> {
    pub id: &'a dyn std::any::Any,
    pub viewport: nara_core::ViewportRect,
}

/// Returns a unique frame index for the currently valid primary presentation.
pub trait DevRuntimeOutputDriver: Send + Sync + 'static {
    fn presented_frame(&self, world: &World) -> Option<u64>;

    fn camera_view<'a>(
        &self,
        _world: &'a World,
        _camera: nara_ecs::Entity,
    ) -> Option<DevCameraView<'a>> {
        None
    }

    fn output_status(&self, world: &World) -> DevOutputStatus {
        DevOutputStatus {
            presented_frame: self.presented_frame(world),
            ..DevOutputStatus::default()
        }
    }
}

impl<F: Fn(&World) -> Option<u64> + Send + Sync + 'static> DevRuntimeOutputDriver for F {
    fn presented_frame(&self, world: &World) -> Option<u64> {
        self(world)
    }
}

/// Result of polling a live `nara_sync` request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DevSyncPoll {
    Pending { needs_present: bool },
    Complete(ReloadSyncReceipt),
}

pub type ObserveViewHandler = Arc<
    dyn Fn(&World, &ObserveRequest, SessionSampleStamp) -> Result<ObserveResponse, String>
        + Send
        + Sync,
>;
pub(crate) type ScopedObservation =
    fn(&mut World, &ObserveRequest, SessionSampleStamp) -> Result<ObserveResponse, String>;
pub type PatchHandler =
    Arc<dyn Fn(&mut World, &PatchRequest, SessionSampleStamp) -> PatchResponse + Send + Sync>;
pub type SyncBeginHandler = Arc<
    dyn Fn(&mut World, &SyncRequest, DevOutputStatus) -> Result<u64, ReloadSyncReceipt>
        + Send
        + Sync,
>;
pub type SyncPollHandler =
    Arc<dyn Fn(&mut World, u64, bool, DevOutputStatus) -> DevSyncPoll + Send + Sync>;
pub type SyncIdleHandler = Arc<dyn Fn(&World) -> bool + Send + Sync>;
pub type InputHandler =
    Arc<dyn Fn(&mut World, usize, u64, &TickInputEvent) -> InputReceipt + Send + Sync>;
pub type ActionHandler =
    Arc<dyn Fn(&mut World, usize, u64, &str, &Map<String, Value>) -> ActionReceipt + Send + Sync>;
pub type ConditionHandler =
    Arc<dyn Fn(&World, &StepUntilCondition) -> Result<bool, String> + Send + Sync>;
pub type SceneRevisionHandler = Arc<dyn Fn(&World) -> u64 + Send + Sync>;
/// Remaining work for one producer. Leave excess events queued or aggregate drops.
#[derive(Clone, Copy)]
pub struct EventBudget {
    pub count: usize,
    pub bytes: usize,
}
#[derive(Default)]
pub struct EventBatch {
    pub events: Vec<DevEventEnvelope>,
    pub dropped: u64,
    pub dropped_bytes: u64,
}
impl From<Vec<DevEventEnvelope>> for EventBatch {
    fn from(events: Vec<DevEventEnvelope>) -> Self {
        Self {
            events,
            ..Default::default()
        }
    }
}
/// Produce at most the supplied count and bytes, without scanning the unused tail.
pub type EventDrainHandler = Arc<dyn Fn(&mut World, EventBudget) -> EventBatch + Send + Sync>;

/// The host isolates unwinding panics in read-only observations. Providers remain
/// responsible for consistency of interior mutable state and recovery from poisoned
/// locks, including locks shared between observers and revision or output drivers.
#[derive(Default, Resource)]
pub struct DevRuntimeProviders {
    pub(crate) observations: Vec<Box<dyn DevRuntimeObservationProvider>>,
    pub(crate) maintenance: Vec<Arc<dyn DevRuntimeControlProvider>>,
    pub(crate) output: Option<Arc<dyn DevRuntimeOutputDriver>>,
    pub(crate) scoped_views: BTreeMap<ObserveView, ScopedObservation>,
    pub(crate) causal_views: BTreeMap<CausalDomain, ObserveViewHandler>,
    pub(crate) observe_views: BTreeMap<ObserveView, ObserveViewHandler>,
    pub(crate) patch_handler: Option<PatchHandler>,
    pub(crate) sync_begin: Option<SyncBeginHandler>,
    pub(crate) sync_poll: Option<SyncPollHandler>,
    pub(crate) sync_idle: Option<SyncIdleHandler>,
    pub(crate) frame_observer_installed: bool,
    pub(crate) replay_observer: Option<ReplayObserver>,
    pub(crate) input_handler: Option<InputHandler>,
    pub(crate) action_handler: Option<ActionHandler>,
    pub(crate) condition_handler: Option<ConditionHandler>,
    pub(crate) scene_revision: Option<SceneRevisionHandler>,
    pub(crate) event_drains: Vec<EventDrainHandler>,
    pub(crate) present_requested: Arc<AtomicBool>,
}

/// Stable gameplay observation after a fixed step. Events carry kind, actor, target and payload.
pub type ReplayEvent = (String, Option<u64>, Option<u64>, Vec<i64>);
pub type ReplayObserver = fn(&World) -> Result<([u8; 32], Vec<ReplayEvent>), String>;

impl DevRuntimeProviders {
    /// Override one built-in domain, including for fixture producers. The RPC boundary
    /// always projects the result onto the diagnostic allowlist before serialization.
    pub fn register_causal_view(&mut self, domain: CausalDomain, handler: ObserveViewHandler) {
        self.causal_views.insert(domain, handler);
    }

    /// Register the same gameplay observation used when recording the baseline.
    pub fn set_replay_observer(&mut self, observer: ReplayObserver) {
        self.replay_observer = Some(observer);
    }

    pub fn observe(&mut self, provider: impl DevRuntimeObservationProvider) {
        self.observations.push(Box::new(provider));
    }

    pub fn maintain(&mut self, provider: impl DevRuntimeControlProvider) {
        self.maintenance.push(Arc::new(provider));
    }

    pub fn set_output(&mut self, driver: impl DevRuntimeOutputDriver) {
        self.output = Some(Arc::new(driver));
    }

    pub fn register_observe_view(&mut self, view: ObserveView, handler: ObserveViewHandler) {
        self.scoped_views.remove(&view);
        self.observe_views.insert(view, handler);
    }

    pub fn set_patch_handler(&mut self, handler: PatchHandler) {
        self.patch_handler = Some(handler);
    }

    pub fn set_sync_handlers(
        &mut self,
        begin: SyncBeginHandler,
        poll: SyncPollHandler,
        idle: SyncIdleHandler,
    ) {
        self.sync_begin = Some(begin);
        self.sync_poll = Some(poll);
        self.sync_idle = Some(idle);
    }

    pub fn set_input_handler(&mut self, handler: InputHandler) {
        self.input_handler = Some(handler);
    }

    pub fn set_action_handler(&mut self, handler: ActionHandler) {
        self.action_handler = Some(handler);
    }

    pub fn set_condition_handler(&mut self, handler: ConditionHandler) {
        self.condition_handler = Some(handler);
    }

    pub fn set_scene_revision_handler(&mut self, handler: SceneRevisionHandler) {
        self.scene_revision = Some(handler);
    }

    pub fn add_event_drain(&mut self, drain: EventDrainHandler) {
        self.event_drains.push(drain);
    }

    pub fn request_paused_present(&self) {
        self.present_requested.store(true, Ordering::Release);
    }

    pub fn take_paused_present_request(&self) -> bool {
        self.present_requested.swap(false, Ordering::AcqRel)
    }

    pub fn output_status(&self, world: &World) -> DevOutputStatus {
        self.output
            .as_ref()
            .map_or_else(DevOutputStatus::default, |driver| {
                driver.output_status(world)
            })
    }

    pub fn sync_stage_supported(&self, stage: ReloadSyncStage, output_applicable: bool) -> bool {
        stage != ReloadSyncStage::Presented || output_applicable
    }

    pub(crate) fn install(app: &mut App) -> Result<(), PluginError> {
        app.init_resource::<Self>()?;
        Self::register_frame_observer(app)?;
        app.add_systems(CoreStage::TaskUpdate, pump_maintenance)?;
        Ok(())
    }
}

pub(crate) fn pump_maintenance(world: &mut World) {
    let providers = world.resource::<DevRuntimeProviders>().maintenance.clone();
    for provider in providers {
        provider.maintain(world);
    }
}

/// Installs feature-gated built-in subsystem providers into [`DevRuntimeProviders`].
/// Installed automatically by `DefaultPlugins` when the root `dev-agent` feature is enabled.
#[derive(Clone, Copy, Debug, Default)]
pub struct DevRuntimeBindingsPlugin;

pub const DEV_RUNTIME_BINDINGS_PLUGIN_ID: PluginId = PluginId::new("nara.dev-runtime.bindings");

impl Plugin for DevRuntimeBindingsPlugin {
    fn declaration() -> &'static PluginDeclaration {
        const DECLARATION: PluginDeclaration =
            PluginDeclaration::new(DEV_RUNTIME_BINDINGS_PLUGIN_ID, PluginCategory::Platform)
                .with_rollback_compatibility(RollbackCompatibility::PresentationOnly);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        app.init_resource::<DevRuntimeProviders>()?
            .init_resource::<crate::bindings::perf::HealthObservationState>()?;
        DevRuntimeProviders::register_frame_observer(app)?;
        crate::bindings::install(&mut app.world_mut()?.resource_mut::<DevRuntimeProviders>());
        Ok(())
    }
}

//! Process-wide notifications supplied by the platform driver.

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MemoryPressureLevel {
    #[default]
    Normal,
    Warning,
    Critical,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "runtime", derive(nara_ecs::Message))]
pub struct PlatformMemoryWarning {
    pub level: MemoryPressureLevel,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AudioFocusState {
    #[default]
    Gained,
    Lost,
    LostTransient,
    Duck,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "runtime", derive(nara_ecs::Message))]
pub struct PlatformAudioFocusEvent {
    pub state: AudioFocusState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "runtime", derive(nara_ecs::Message))]
pub enum PlatformLifecycleEvent {
    Resumed,
    Suspended,
    EnteringBackground,
    EnteringForeground,
}

/// Most recent values delivered at frame ingress, independent of individual window focus.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "runtime", derive(nara_ecs::Resource))]
pub struct PlatformServiceState {
    pub memory_pressure: MemoryPressureLevel,
    pub audio_focus: AudioFocusState,
    pub is_foreground: bool,
}

impl Default for PlatformServiceState {
    fn default() -> Self {
        Self {
            memory_pressure: MemoryPressureLevel::Normal,
            audio_focus: AudioFocusState::Gained,
            is_foreground: true,
        }
    }
}

#[cfg(all(feature = "winit", not(target_arch = "wasm32")))]
pub(crate) use delivery::native_memory_warning;
#[cfg(feature = "runtime")]
pub(crate) use delivery::{consume, install};
#[cfg(feature = "runtime")]
pub use delivery::{push_audio_focus_event, push_memory_warning, push_platform_lifecycle_event};

#[cfg(feature = "runtime")]
mod delivery {
    use super::{
        AudioFocusState, MemoryPressureLevel, PlatformAudioFocusEvent, PlatformLifecycleEvent,
        PlatformMemoryWarning, PlatformServiceState,
    };
    use crate::{LifecycleEvent as Event, LifecycleStateMachine, RecoveryPhase, RecoveryResult};
    use crate::{WindowDriverEventError, WindowSet, runtime::MAX_PENDING_WINDOW_EVENTS};
    use nara_app::{
        App, CoreStage, PlatformLifecycleBridge, PlatformLifecycleKind as Kind, PluginError,
        RuntimeWorldAccessError,
    };
    use nara_ecs::{IntoScheduleConfigs, Message, Messages, ResMut, Resource, World};

    #[derive(Default, Resource)]
    struct Pending {
        memory: Vec<PlatformMemoryWarning>,
        pressure: Option<MemoryPressureLevel>,
        #[cfg(all(feature = "winit", not(target_arch = "wasm32")))]
        last_warning: Option<bevy_platform::time::Instant>,
        audio: Vec<PlatformAudioFocusEvent>,
        lifecycle: Vec<PlatformLifecycleEvent>,
    }

    pub(crate) fn install(app: &mut App) -> Result<(), PluginError> {
        app.init_resource::<Pending>()?;
        app.init_resource::<PlatformServiceState>()?;
        app.add_message::<PlatformMemoryWarning>()?;
        app.add_message::<PlatformAudioFocusEvent>()?;
        app.add_message::<PlatformLifecycleEvent>()?;
        app.add_systems(CoreStage::First, publish.in_set(WindowSet::ApplyEvents))?;
        Ok(())
    }

    fn record_platform(
        machine: &LifecycleStateMachine,
        kind: Kind,
        ms: u64,
    ) -> Result<(), crate::LifecycleError> {
        let event = match kind {
            Kind::ApplicationResumed => Some(Event::ApplicationResumed),
            Kind::ApplicationSuspended => Some(Event::ApplicationSuspended),
            Kind::EnteringBackground => Some(Event::EnteringBackground),
            Kind::EnteringForeground => Some(Event::EnteringForeground),
            Kind::MemoryPressure(level) => Some(Event::MemoryPressure {
                level: match level {
                    0 => MemoryPressureLevel::Normal,
                    1 => MemoryPressureLevel::Warning,
                    _ => MemoryPressureLevel::Critical,
                },
            }),
            Kind::AudioInterrupted => machine
                .snapshot(None)
                .audio_epoch
                .map(|epoch| Event::AudioInterrupted { epoch }),
            Kind::AudioResumed => machine
                .snapshot(None)
                .audio_epoch
                .map(|epoch| Event::AudioResumed { epoch }),
            Kind::Closing => Some(Event::Close),
        };
        if let Some(event) = event {
            machine.record_at(event, ms)?;
        }
        Ok(())
    }

    // The bridge and the reducer have separate sequence spaces. Use the reducer's
    // allocator so native window and graphics transitions can interleave safely.
    pub(crate) fn consume(
        bridge: Option<ResMut<PlatformLifecycleBridge>>,
        machine: nara_ecs::Res<LifecycleStateMachine>,
        time: nara_ecs::Res<nara_app::RealTime>,
        mut pending_focus: nara_ecs::Local<Option<Kind>>,
        mut forwarded: nara_ecs::Local<Option<std::num::NonZeroU64>>,
    ) -> nara_ecs::SystemResult {
        use nara_app::{AudioEpoch, AudioOutputPhase as Output, AudioRecoveryDirective};
        let Some(mut bridge) = bridge else {
            return Ok(());
        };
        machine.observe_elapsed(time.elapsed);
        while let Some(fact) = bridge.pop_platform() {
            if matches!(fact.kind, Kind::AudioInterrupted | Kind::AudioResumed)
                && machine.snapshot(None).audio_epoch.is_none()
            {
                // Initial output is first reported in Last, possibly a frame later.
                *pending_focus = Some(fact.kind);
            } else {
                record_platform(&machine, fact.kind, fact.observed_ms)?;
            }
        }
        while let Some(fact) = bridge.pop_audio() {
            let epoch = fact.epoch.non_zero();
            if machine.snapshot(None).audio_epoch.is_none() {
                machine.record(Event::AudioAvailable { epoch })?;
            }
            if machine.snapshot(None).audio_epoch != Some(epoch) {
                continue;
            }
            match fact.phase {
                Output::Running => {
                    machine.record(Event::AudioResumed { epoch })?;
                    machine.record(Event::AudioHealthy { epoch })?;
                }
                Output::Interrupted => {
                    machine.record(Event::AudioInterrupted { epoch })?;
                }
                phase => {
                    machine.record(Event::AudioClosed { epoch })?;
                    let audio = machine.audio();
                    if phase != Output::Retiring
                        && audio.phase == RecoveryPhase::WaitingForRetirement
                        && let Some(ticket) = audio.scheduled
                    {
                        machine.record(Event::RecoveryFinished {
                            ticket,
                            result: RecoveryResult::Retired,
                        })?;
                    }
                }
            }
        }
        if machine.snapshot(None).audio_epoch.is_some()
            && let Some(kind) = pending_focus.take()
        {
            record_platform(&machine, kind, 0)?;
        }
        while let Some(receipt) = bridge.pop_receipt() {
            let Some(ticket) = machine.audio().in_flight.filter(|ticket| {
                ticket.request_serial == receipt.request_serial
                    && ticket.source_epoch == Some(receipt.source_epoch.non_zero())
            }) else {
                continue;
            };
            let result = match (receipt.phase, receipt.output_epoch) {
                (Output::Running, Some(epoch)) => RecoveryResult::Recovered(epoch.non_zero()),
                (Output::AwaitingGesture | Output::Interrupted, _) => {
                    RecoveryResult::AwaitingGesture
                }
                _ => RecoveryResult::Failed,
            };
            machine.record(Event::RecoveryFinished { ticket, result })?;
            if let RecoveryResult::Recovered(epoch) = result {
                machine.record(Event::AudioHealthy { epoch })?;
            }
        }
        let audio = machine.audio();
        if audio.phase == RecoveryPhase::Backoff {
            machine.dispatch_due(audio.scheduled)?;
        }
        // A full mailbox retains the in-flight ticket for the next frame. Never
        // issue it twice while the backend is processing the first directive.
        if let Some(ticket) = machine.audio().in_flight
            && *forwarded != Some(ticket.request_serial)
            && let Some(epoch) = ticket.source_epoch
        {
            match bridge.request_recovery(AudioRecoveryDirective {
                sequence: machine.sequence(),
                request_serial: ticket.request_serial,
                source_epoch: AudioEpoch::new(epoch),
            }) {
                Ok(()) => *forwarded = Some(ticket.request_serial),
                Err(nara_app::LifecycleBridgeError::Full) => (),
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    fn missing<T>() -> RuntimeWorldAccessError {
        RuntimeWorldAccessError::MissingResource {
            type_name: std::any::type_name::<T>(),
        }
    }

    fn enqueue<M: Message>(
        world: &mut World,
        queue: fn(&mut Pending) -> &mut Vec<M>,
        event: M,
        fact: Option<Kind>,
    ) -> Result<(), WindowDriverEventError> {
        if !world.contains_resource::<Messages<M>>() {
            return Err(missing::<Messages<M>>().into());
        }
        if !world.contains_resource::<PlatformServiceState>() {
            return Err(missing::<PlatformServiceState>().into());
        }
        let mut pending = world
            .get_resource_mut::<Pending>()
            .ok_or_else(missing::<Pending>)?;
        if queue(&mut pending).len() >= MAX_PENDING_WINDOW_EVENTS {
            return Err(WindowDriverEventError::CapacityExceeded);
        }
        // Installing the bridge opts into ordered delivery. Record the original arrival
        // before the independent per-category message queues are published at First.
        if let Some(kind) = fact
            && world.contains_resource::<PlatformLifecycleBridge>()
        {
            world
                .resource_mut::<PlatformLifecycleBridge>()
                .push_platform_now(kind)
                .map_err(|_| WindowDriverEventError::CapacityExceeded)?;
        } else if let Some(kind) = fact
            && let Some(machine) = world.get_resource::<crate::LifecycleStateMachine>()
        {
            record_platform(machine, kind, 0).map_err(crate::backend::WindowTargetError::from)?;
        }
        queue(&mut world.resource_mut::<Pending>()).push(event);
        Ok(())
    }

    /// Winit provides an ungraded pulse. Consecutive warnings within five seconds
    /// signal sustained pressure. Explicit levels remain absolute, including clear.
    #[cfg(all(feature = "winit", not(target_arch = "wasm32")))]
    pub(crate) fn native_memory_warning(
        world: &mut World,
        now: bevy_platform::time::Instant,
    ) -> Result<(), WindowDriverEventError> {
        let pending = world
            .get_resource::<Pending>()
            .ok_or_else(missing::<Pending>)?;
        let repeated = pending.last_warning.is_some_and(|last| {
            now.saturating_duration_since(last) <= std::time::Duration::from_secs(5)
        });
        let level = if repeated || !foreground(world) {
            MemoryPressureLevel::Critical
        } else {
            MemoryPressureLevel::Warning
        };
        push_memory_warning(world, level)?;
        world.resource_mut::<Pending>().last_warning = Some(now);
        Ok(())
    }

    /// Queue a pressure change for the next First stage. Normal clears a warning.
    pub fn push_memory_warning(
        world: &mut World,
        level: MemoryPressureLevel,
    ) -> Result<(), WindowDriverEventError> {
        enqueue(
            world,
            |p| &mut p.memory,
            PlatformMemoryWarning { level },
            Some(Kind::MemoryPressure(match level {
                MemoryPressureLevel::Normal => 0,
                MemoryPressureLevel::Warning => 1,
                MemoryPressureLevel::Critical => 2,
            })),
        )?;
        let mut pending = world.resource_mut::<Pending>();
        pending.pressure = Some(level);
        #[cfg(all(feature = "winit", not(target_arch = "wasm32")))]
        if level == MemoryPressureLevel::Normal {
            pending.last_warning = None;
        }
        Ok(())
    }

    /// Queue audio focus feedback for the next First stage.
    pub fn push_audio_focus_event(
        world: &mut World,
        state: AudioFocusState,
    ) -> Result<(), WindowDriverEventError> {
        enqueue(
            world,
            |p| &mut p.audio,
            PlatformAudioFocusEvent { state },
            match state {
                AudioFocusState::Gained => Some(Kind::AudioResumed),
                AudioFocusState::Lost | AudioFocusState::LostTransient => {
                    Some(Kind::AudioInterrupted)
                }
                AudioFocusState::Duck => None,
            },
        )
    }

    fn is_foreground(event: PlatformLifecycleEvent) -> bool {
        matches!(
            event,
            PlatformLifecycleEvent::Resumed | PlatformLifecycleEvent::EnteringForeground
        )
    }

    fn foreground(world: &World) -> bool {
        world
            .get_resource::<Pending>()
            .and_then(|p| p.lifecycle.last().copied())
            .map_or_else(
                || {
                    world
                        .get_resource::<PlatformServiceState>()
                        .is_none_or(|s| s.is_foreground)
                },
                is_foreground,
            )
    }

    /// Queue an application lifecycle change for the next First stage.
    pub fn push_platform_lifecycle_event(
        world: &mut World,
        event: PlatformLifecycleEvent,
    ) -> Result<(), WindowDriverEventError> {
        let changed = foreground(world) != is_foreground(event);
        enqueue(
            world,
            |p| &mut p.lifecycle,
            event,
            Some(match event {
                PlatformLifecycleEvent::Resumed => Kind::ApplicationResumed,
                PlatformLifecycleEvent::Suspended => Kind::ApplicationSuspended,
                PlatformLifecycleEvent::EnteringBackground => Kind::EnteringBackground,
                PlatformLifecycleEvent::EnteringForeground => Kind::EnteringForeground,
            }),
        )?;
        if changed {
            let mut pending = world.resource_mut::<Pending>();
            pending.pressure = Some(if is_foreground(event) {
                MemoryPressureLevel::Normal
            } else {
                MemoryPressureLevel::Critical
            });
            #[cfg(all(feature = "winit", not(target_arch = "wasm32")))]
            {
                pending.last_warning = None;
            }
        }
        Ok(())
    }

    fn publish(
        mut pending: ResMut<Pending>,
        mut state: ResMut<PlatformServiceState>,
        mut memory: ResMut<Messages<PlatformMemoryWarning>>,
        mut audio: ResMut<Messages<PlatformAudioFocusEvent>>,
        mut lifecycle: ResMut<Messages<PlatformLifecycleEvent>>,
    ) {
        if let Some(level) = pending.pressure.take() {
            state.memory_pressure = level;
        }
        if !pending.memory.is_empty() {
            memory.write_batch(pending.memory.drain(..));
        }
        if let Some(event) = pending.audio.last() {
            state.audio_focus = event.state;
            audio.write_batch(pending.audio.drain(..));
        }
        if let Some(event) = pending.lifecycle.last() {
            state.is_foreground = is_foreground(*event);
            lifecycle.write_batch(pending.lifecycle.drain(..));
        }
    }
}

#[cfg(all(test, feature = "runtime"))]
mod tests {
    use super::*;
    use crate::{
        WindowDriverEventError, WindowPlugin, WindowSet, runtime::MAX_PENDING_WINDOW_EVENTS,
    };
    use nara_app::{App, CoreStage};
    use nara_ecs::{IntoScheduleConfigs, MessageReader, Messages, Res};
    use std::time::Duration;

    #[test]
    fn ordered_bridge_observes_arrival_before_category_publication() {
        use nara_app::{PlatformLifecycleBridge, PlatformLifecycleKind as Kind};
        let mut app = App::new();
        app.add_plugin(WindowPlugin::default()).unwrap();
        let world = app.world_mut().unwrap();
        world.init_resource::<PlatformLifecycleBridge>();
        push_platform_lifecycle_event(world, PlatformLifecycleEvent::Suspended).unwrap();
        push_audio_focus_event(world, AudioFocusState::LostTransient).unwrap();
        push_memory_warning(world, MemoryPressureLevel::Critical).unwrap();
        push_audio_focus_event(world, AudioFocusState::Gained).unwrap();
        let mut bridge = world.resource_mut::<PlatformLifecycleBridge>();
        for kind in [
            Kind::ApplicationSuspended,
            Kind::AudioInterrupted,
            Kind::MemoryPressure(2),
            Kind::AudioResumed,
        ] {
            assert_eq!(bridge.pop_platform().unwrap().kind, kind);
        }
    }
    #[test]
    fn first_publishes_ordered_messages_and_latest_state_together() {
        let mut app = App::new();
        app.add_plugin(WindowPlugin {
            primary_window: None,
        })
        .unwrap();
        app.add_systems(
            CoreStage::First,
            (|state: Res<PlatformServiceState>,
              mut memory: MessageReader<PlatformMemoryWarning>,
              mut audio: MessageReader<PlatformAudioFocusEvent>,
              mut lifecycle: MessageReader<PlatformLifecycleEvent>| {
                assert_eq!(state.memory_pressure, MemoryPressureLevel::Critical);
                assert_eq!(state.audio_focus, AudioFocusState::Duck);
                assert!(!state.is_foreground);
                assert_eq!(
                    memory.read().map(|e| e.level).collect::<Vec<_>>(),
                    [MemoryPressureLevel::Warning, MemoryPressureLevel::Critical]
                );
                assert_eq!(audio.read().next().unwrap().state, AudioFocusState::Duck);
                assert_eq!(
                    lifecycle.read().next(),
                    Some(&PlatformLifecycleEvent::Suspended)
                );
            })
            .after(WindowSet::ApplyEvents),
        )
        .unwrap();
        let world = app.world_mut().unwrap();
        push_memory_warning(world, MemoryPressureLevel::Warning).unwrap();
        push_memory_warning(world, MemoryPressureLevel::Critical).unwrap();
        push_audio_focus_event(world, AudioFocusState::Duck).unwrap();
        push_platform_lifecycle_event(world, PlatformLifecycleEvent::Suspended).unwrap();
        assert_eq!(
            *world.resource::<PlatformServiceState>(),
            PlatformServiceState::default()
        );
        assert!(
            world
                .resource::<Messages<PlatformMemoryWarning>>()
                .is_empty()
        );
        app.step_fixed(Duration::from_millis(16)).unwrap();
        assert!(app.world().resource::<PlatformServiceState>().is_foreground);
        assert!(
            app.world()
                .resource::<Messages<PlatformMemoryWarning>>()
                .is_empty()
        );
        app.update_with_delta(Duration::ZERO).unwrap();
        assert!(!app.world().resource::<PlatformServiceState>().is_foreground);
    }

    #[test]
    fn queues_reject_overflow_independently_and_reopen_after_delivery() {
        let mut app = App::new();
        let world = app.world_mut().unwrap();
        assert!(matches!(
            push_memory_warning(world, MemoryPressureLevel::Warning),
            Err(WindowDriverEventError::Access(_))
        ));
        app.add_plugin(WindowPlugin::default()).unwrap();
        let world = app.world_mut().unwrap();
        for _ in 0..MAX_PENDING_WINDOW_EVENTS {
            push_memory_warning(world, MemoryPressureLevel::Warning).unwrap();
            push_audio_focus_event(world, AudioFocusState::LostTransient).unwrap();
            push_platform_lifecycle_event(world, PlatformLifecycleEvent::EnteringBackground)
                .unwrap();
        }
        let full = Err(WindowDriverEventError::CapacityExceeded);
        assert_eq!(
            push_memory_warning(world, MemoryPressureLevel::Normal),
            full
        );
        assert_eq!(push_audio_focus_event(world, AudioFocusState::Lost), full);
        assert_eq!(
            push_platform_lifecycle_event(world, PlatformLifecycleEvent::Resumed),
            full
        );
        app.update_with_delta(Duration::ZERO).unwrap();
        let world = app.world_mut().unwrap();
        assert_eq!(
            world.resource::<Messages<PlatformLifecycleEvent>>().len(),
            MAX_PENDING_WINDOW_EVENTS
        );
        assert_eq!(
            *world.resource::<PlatformServiceState>(),
            PlatformServiceState {
                memory_pressure: MemoryPressureLevel::Warning,
                audio_focus: AudioFocusState::LostTransient,
                is_foreground: false,
            }
        );
        push_memory_warning(world, MemoryPressureLevel::Normal).unwrap();
        push_audio_focus_event(world, AudioFocusState::Gained).unwrap();
        push_platform_lifecycle_event(world, PlatformLifecycleEvent::EnteringForeground).unwrap();
        app.update_with_delta(Duration::ZERO).unwrap();
        assert_eq!(
            *app.world().resource::<PlatformServiceState>(),
            PlatformServiceState::default()
        );
    }
}

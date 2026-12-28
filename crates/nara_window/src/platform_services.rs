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

#[cfg(feature = "runtime")]
pub(crate) use delivery::install;
#[cfg(feature = "runtime")]
pub use delivery::{push_audio_focus_event, push_memory_warning, push_platform_lifecycle_event};

#[cfg(feature = "runtime")]
mod delivery {
    use super::{
        AudioFocusState, MemoryPressureLevel, PlatformAudioFocusEvent, PlatformLifecycleEvent,
        PlatformMemoryWarning, PlatformServiceState,
    };
    use crate::{WindowDriverEventError, WindowSet, runtime::MAX_PENDING_WINDOW_EVENTS};
    use nara_app::{
        App, CoreStage, PlatformLifecycleBridge, PlatformLifecycleKind as Kind, PluginError,
        RuntimeWorldAccessError,
    };
    use nara_ecs::{IntoScheduleConfigs, Message, Messages, ResMut, Resource, World};

    #[derive(Default, Resource)]
    struct Pending {
        memory: Vec<PlatformMemoryWarning>,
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
        }
        if let Some(kind) = fact
            && let Some(machine) = world.get_resource::<crate::LifecycleStateMachine>()
        {
            use crate::LifecycleEvent as Event;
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
                _ => None,
            };
            if let Some(event) = event {
                machine
                    .record(event)
                    .map_err(crate::backend::WindowTargetError::from)?;
            }
        }
        queue(&mut world.resource_mut::<Pending>()).push(event);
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
        )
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

    /// Queue an application lifecycle change for the next First stage.
    pub fn push_platform_lifecycle_event(
        world: &mut World,
        event: PlatformLifecycleEvent,
    ) -> Result<(), WindowDriverEventError> {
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
        )
    }

    fn publish(
        mut pending: ResMut<Pending>,
        mut state: ResMut<PlatformServiceState>,
        mut memory: ResMut<Messages<PlatformMemoryWarning>>,
        mut audio: ResMut<Messages<PlatformAudioFocusEvent>>,
        mut lifecycle: ResMut<Messages<PlatformLifecycleEvent>>,
    ) {
        if let Some(event) = pending.memory.last() {
            state.memory_pressure = event.level;
            memory.write_batch(pending.memory.drain(..));
        }
        if let Some(event) = pending.audio.last() {
            state.audio_focus = event.state;
            audio.write_batch(pending.audio.drain(..));
        }
        if let Some(event) = pending.lifecycle.last() {
            state.is_foreground = matches!(
                event,
                PlatformLifecycleEvent::Resumed | PlatformLifecycleEvent::EnteringForeground
            );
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

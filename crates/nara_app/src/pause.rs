//! Host-owned pause reasons are sampled before elapsed frame planning.
use super::{Resource, RuntimeTimeSettings, SystemSet, World};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PauseReason {
    UserMenu,
    PlatformOverlay,
    Background,
    ControllerDisconnected,
    Cutscene,
    Custom(u32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PauseOwnerId(pub u64);

#[derive(Default, Debug, Resource)]
pub struct PauseReasonSet(BTreeMap<PauseReason, BTreeSet<PauseOwnerId>>);
impl PauseReasonSet {
    /// Idempotent for an existing (reason, owner) pair. Independent owners may
    /// hold the same reason until the last owner releases it.
    pub fn acquire(&mut self, reason: PauseReason, owner: PauseOwnerId) -> bool {
        self.0.entry(reason).or_default().insert(owner)
    }

    pub fn release(&mut self, reason: PauseReason, owner: PauseOwnerId) -> bool {
        let Some(owners) = self.0.get_mut(&reason) else {
            return false;
        };
        let removed = owners.remove(&owner);
        if owners.is_empty() {
            self.0.remove(&reason);
        }
        removed
    }

    pub fn contains(&self, reason: PauseReason) -> bool {
        self.0.contains_key(&reason)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, SystemSet)]
pub enum PauseSet {
    /// Ordering label for hosts. Core samples the resulting set before frame planning.
    Resolve,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SessionPauseMode {
    #[default]
    SinglePlayer,
    MultiplayerKeepSim,
    DedicatedServer,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum MediaPolicy {
    #[default]
    Keep,
    Duck,
    Pause,
}

#[derive(Clone, Copy, Debug, Default, Resource)]
pub struct PausePolicy {
    pub mode: SessionPauseMode,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Resource)]
pub struct EffectivePauseState {
    pub simulation_paused: bool,
    pub block_input: bool,
    pub media: MediaPolicy,
}

impl PausePolicy {
    /// Policy affects local input and media even when network simulation must continue.
    pub fn resolve(self, reasons: &PauseReasonSet) -> EffectivePauseState {
        reasons.resolve(self.mode)
    }
}

impl PauseReasonSet {
    pub fn set(&mut self, reason: PauseReason, owner: PauseOwnerId, active: bool) -> bool {
        if active {
            self.acquire(reason, owner)
        } else {
            self.release(reason, owner)
        }
    }
    pub fn active_owners(&self, reason: PauseReason) -> impl Iterator<Item = PauseOwnerId> + '_ {
        self.0.get(&reason).into_iter().flatten().copied()
    }
    pub fn clear_owner(&mut self, owner: PauseOwnerId) -> usize {
        let mut released = 0;
        self.0.retain(|_, owners| {
            released += usize::from(owners.remove(&owner));
            !owners.is_empty()
        });
        released
    }
    /// The media clock is independent of simulation. A cutscene can take input
    /// and pause gameplay without freezing its own clock.
    pub fn resolve(&self, mode: SessionPauseMode) -> EffectivePauseState {
        use PauseReason::*;
        let mut state = EffectivePauseState::default();
        for reason in self.0.keys() {
            if mode == SessionPauseMode::DedicatedServer && !matches!(reason, Custom(_)) {
                continue;
            }
            state.simulation_paused = mode != SessionPauseMode::MultiplayerKeepSim;
            state.block_input = mode != SessionPauseMode::DedicatedServer;
            state.media = state.media.max(match reason {
                Cutscene => MediaPolicy::Keep,
                Background => MediaPolicy::Pause,
                _ if !state.simulation_paused => MediaPolicy::Duck,
                _ => MediaPolicy::Pause,
            });
        }
        state
    }
}
pub(crate) fn project(world: &mut World) {
    let mut state = match (
        world.get_resource::<PausePolicy>(),
        world.get_resource::<PauseReasonSet>(),
    ) {
        (Some(policy), Some(reasons)) => policy.resolve(reasons),
        _ => EffectivePauseState::default(),
    };
    if let Some(mut settings) = world.get_resource_mut::<RuntimeTimeSettings>() {
        if settings.policy_paused() != state.simulation_paused {
            settings.policy_paused = state.simulation_paused;
        }
        state.simulation_paused = settings.paused();
    }
    if let Some(mut effective) = world.get_resource_mut::<EffectivePauseState>()
        && *effective != state
    {
        *effective = state;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{App, RuntimeFrameStatus, RuntimeTimeContinuation};
    use std::time::Duration;
    #[test]
    fn nested_owners_stop_this_frame_and_preserve_explicit_toggle() {
        let mut app = App::new();
        let world = app.world_mut().unwrap();
        let mut reasons = world.resource_mut::<PauseReasonSet>();
        let overlay = PauseReason::PlatformOverlay;
        let menu = PauseReason::UserMenu;
        let a = PauseOwnerId(1);
        let b = PauseOwnerId(2);
        assert!(reasons.acquire(menu, a));
        assert!(reasons.acquire(overlay, a));
        assert!(reasons.acquire(overlay, b));
        let dt = Duration::from_millis(50);
        app.update_with_delta(dt).unwrap();
        assert_eq!(app.world().resource::<RuntimeFrameStatus>().fixed_steps, 0);
        let world = app.world_mut().unwrap();
        let mut reasons = world.resource_mut::<PauseReasonSet>();
        reasons.release(menu, a);
        reasons.release(overlay, b);
        assert!(reasons.contains(overlay));
        let mut settings = world.resource_mut::<RuntimeTimeSettings>();
        assert!(settings.policy_paused());
        settings.toggle_pause();
        assert!(settings.explicit_paused());
        world.resource_mut::<PauseReasonSet>().release(overlay, a);
        app.update_with_delta(dt).unwrap();
        let settings = app.world().resource::<RuntimeTimeSettings>();
        assert!(!settings.policy_paused());
        assert!(settings.paused());
    }

    #[test]
    fn continuation_projects_live_owners() {
        let mut app = App::new();
        let world = app.world_mut().unwrap();
        let saved = RuntimeTimeContinuation::capture(world).unwrap();
        world
            .resource_mut::<PauseReasonSet>()
            .acquire(PauseReason::PlatformOverlay, PauseOwnerId(3));
        saved.apply(world).unwrap();
        assert!(world.resource::<RuntimeTimeSettings>().policy_paused());
        world.resource_mut::<PausePolicy>().mode = SessionPauseMode::MultiplayerKeepSim;
        saved.apply(world).unwrap();
        assert!(!world.resource::<RuntimeTimeSettings>().paused());
        assert!(world.resource::<EffectivePauseState>().block_input);
    }

    #[test]
    fn managed_runtime_stops_and_resumes_at_the_owner_boundary() {
        use crate::{RuntimeControl, RuntimeControlRequestResult, RuntimeInstance, RuntimeState};
        let mut runtime = RuntimeInstance::start(App::new()).unwrap();
        let dt = Duration::from_millis(50);
        let overlay = |runtime: &mut RuntimeInstance, active: bool| {
            runtime
                .with_driver_scope(|scope| {
                    scope.with_world_mut(|world| {
                        let mut reasons = world.resource_mut::<PauseReasonSet>();
                        if active {
                            reasons.acquire(PauseReason::PlatformOverlay, PauseOwnerId(1));
                        } else {
                            reasons.release(PauseReason::PlatformOverlay, PauseOwnerId(1));
                        }
                    })
                })
                .unwrap();
        };
        overlay(&mut runtime, true);
        runtime.drive(dt).unwrap();
        assert_eq!(runtime.state(), RuntimeState::Paused);
        overlay(&mut runtime, false);
        runtime.drive(dt).unwrap();
        assert!(runtime.world().resource::<RuntimeFrameStatus>().fixed_steps > 0);
        overlay(&mut runtime, true);
        runtime.drive(dt).unwrap();
        assert!(matches!(
            runtime.request_control(RuntimeControl::Pause),
            RuntimeControlRequestResult::Accepted(_)
        ));
        runtime.drive(dt).unwrap();
        overlay(&mut runtime, false);
        runtime.drive(dt).unwrap();
        assert_eq!(runtime.state(), RuntimeState::Paused);
        assert!(
            runtime
                .world()
                .resource::<RuntimeTimeSettings>()
                .explicit_paused()
        );
    }

    #[test]
    fn policy_matrix_and_owner_cleanup() {
        use PauseReason::*;
        use SessionPauseMode::*;
        let mut set = PauseReasonSet::default();
        let a = PauseOwnerId(1);
        let b = PauseOwnerId(2);
        for reason in [
            UserMenu,
            ControllerDisconnected,
            PlatformOverlay,
            Cutscene,
            Background,
        ] {
            assert!(set.set(reason, a, true));
            assert!(!set.set(reason, a, true));
            assert_eq!(set.resolve(DedicatedServer), EffectivePauseState::default());
            assert!(set.resolve(SinglePlayer).simulation_paused);
            let multi = set.resolve(MultiplayerKeepSim);
            assert!(!multi.simulation_paused && multi.block_input);
            assert_eq!(
                multi.media,
                match reason {
                    Cutscene => MediaPolicy::Keep,
                    Background => MediaPolicy::Pause,
                    _ => MediaPolicy::Duck,
                }
            );
            set.clear_owner(a);
        }
        set.acquire(Cutscene, a);
        assert_eq!(set.resolve(SinglePlayer).media, MediaPolicy::Keep);
        set.acquire(UserMenu, b);
        set.acquire(PlatformOverlay, b);
        set.acquire(PlatformOverlay, a);
        set.acquire(Background, b);
        assert_eq!(set.active_owners(PlatformOverlay).count(), 2);
        assert_eq!(set.resolve(MultiplayerKeepSim).media, MediaPolicy::Pause);
        set.release(Background, b);
        assert_eq!(set.resolve(MultiplayerKeepSim).media, MediaPolicy::Duck);
        assert_eq!(set.clear_owner(b), 2);
        assert!(set.contains(PlatformOverlay));
        assert_eq!(set.clear_owner(a), 2);
        assert!(set.is_empty());
    }
    #[test]
    fn exact_display_and_bounded_resume_honor_their_own_clock_contracts() {
        use crate::time::{FrameDrive, FrameTime};
        let mut app = App::new();
        let world = app.world_mut().unwrap();
        let dt = Duration::from_millis(50);
        world
            .resource_mut::<PauseReasonSet>()
            .acquire(PauseReason::PlatformOverlay, PauseOwnerId(1));
        project(world);
        let plan = |drive| FrameTime::plan(world, dt, drive).unwrap();
        for paused in [true, false] {
            let frame = plan(FrameDrive::DisplayBoundary { paused });
            assert_eq!(frame.paused, paused);
            assert_eq!(frame.steps, 0);
        }
        let exact = plan(FrameDrive::Exact {
            step: dt,
            count: std::num::NonZeroU32::MIN,
        });
        assert!(!exact.paused);
        assert_eq!(exact.steps, 1);
        let bounded = FrameDrive::BoundedResume {
            delta: dt,
            remainder: Default::default(),
            limit: 1,
        };
        assert!(plan(bounded).paused);
        assert_eq!(plan(bounded).steps, 0);
        world
            .resource_mut::<PauseReasonSet>()
            .clear_owner(PauseOwnerId(1));
        project(world);
        assert_eq!(FrameTime::plan(world, dt, bounded).unwrap().steps, 1);
    }
    #[test]
    fn resume_is_applied_while_live_owner_keeps_runtime_paused() {
        use crate::{
            RuntimeControl, RuntimeControlRequestResult, RuntimeControlStatus, RuntimeInstance,
            RuntimeState,
        };
        let mut app = App::new();
        let world = app.world_mut().unwrap();
        let owner = PauseOwnerId(1);
        world
            .resource_mut::<PauseReasonSet>()
            .acquire(PauseReason::PlatformOverlay, owner);
        let saved = RuntimeTimeContinuation::capture(world).unwrap();
        world.resource_mut::<PauseReasonSet>().clear_owner(owner);
        saved.apply(world).unwrap();
        assert!(!world.resource::<RuntimeTimeSettings>().policy_paused());
        world
            .resource_mut::<PauseReasonSet>()
            .acquire(PauseReason::PlatformOverlay, owner);
        let mut rt = RuntimeInstance::start(app).unwrap();
        let dt = Duration::from_millis(50);
        for control in [RuntimeControl::Pause, RuntimeControl::Resume] {
            let RuntimeControlRequestResult::Accepted(ticket) = rt.request_control(control) else {
                panic!()
            };
            rt.drive_elapsed(dt).unwrap();
            assert_eq!(
                rt.control_status(ticket),
                Some(RuntimeControlStatus::Applied)
            );
            assert_eq!(rt.state(), RuntimeState::Paused);
            assert_eq!(
                rt.world()
                    .resource::<RuntimeTimeSettings>()
                    .explicit_paused(),
                control == RuntimeControl::Pause
            );
        }
        rt.with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                world.resource_mut::<PauseReasonSet>().clear_owner(owner);
            })
        })
        .unwrap();
        rt.drive_elapsed(dt).unwrap();
        assert_eq!(rt.world().resource::<RuntimeFrameStatus>().fixed_steps, 0);
        rt.drive_elapsed(dt).unwrap();
        assert!(rt.world().resource::<RuntimeFrameStatus>().fixed_steps > 0);
    }
    #[test]
    fn multiplayer_overlay_keeps_ticks_live_and_signals_neutral_input() {
        let mut app = App::new();
        let world = app.world_mut().unwrap();
        world.resource_mut::<PausePolicy>().mode = SessionPauseMode::MultiplayerKeepSim;
        world
            .resource_mut::<PauseReasonSet>()
            .acquire(PauseReason::PlatformOverlay, PauseOwnerId(1));
        for _ in 0..120 {
            app.update_with_delta(Duration::from_millis(30)).unwrap();
            assert!(app.world().resource::<EffectivePauseState>().block_input);
            assert!(app.world().resource::<RuntimeFrameStatus>().fixed_steps > 0);
        }
    }

    #[test]
    fn closing_overlay_keeps_menu_and_cutscene_clock_independent() {
        let mut app = App::new();
        let owner = PauseOwnerId(1);
        let change = |app: &mut App, reason, open| {
            app.world_mut()
                .unwrap()
                .resource_mut::<PauseReasonSet>()
                .set(reason, owner, open);
        };
        let dt = Duration::from_millis(30);
        change(&mut app, PauseReason::Cutscene, true);
        change(&mut app, PauseReason::UserMenu, true);
        change(&mut app, PauseReason::PlatformOverlay, true);
        for _ in 0..120 {
            app.update_with_delta(dt).unwrap();
            assert_eq!(app.world().resource::<RuntimeFrameStatus>().fixed_steps, 0);
        }
        change(&mut app, PauseReason::PlatformOverlay, false);
        app.update_with_delta(dt).unwrap();
        assert_eq!(
            app.world().resource::<EffectivePauseState>().media,
            MediaPolicy::Pause
        );
        change(&mut app, PauseReason::UserMenu, false);
        app.update_with_delta(dt).unwrap();
        assert_eq!(
            app.world().resource::<EffectivePauseState>().media,
            MediaPolicy::Keep
        );
        change(&mut app, PauseReason::Cutscene, false);
        app.update_with_delta(dt).unwrap();
        assert!((1..=2).contains(&app.world().resource::<RuntimeFrameStatus>().fixed_steps));
    }
}

use std::{collections::BTreeMap, time::Duration};

use crate::{RealTime, ScaledTimeRemainder};
use nara_ecs::{Res, ResMut, Resource};

/// Static group key. Dynamic names can also be passed as strings.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ClockGroupId(pub &'static str);

impl ClockGroupId {
    pub const WORLD: Self = Self("world");
    pub const COMBAT: Self = Self("combat");
    pub const UI: Self = Self("ui");
    pub const CAMERA: Self = Self("camera");
}

impl AsRef<str> for ClockGroupId {
    fn as_ref(&self) -> &str {
        self.0
    }
}

/// Overlapping freezes keep the later end time, measured in unscaled time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HitstopTimer {
    remaining: Duration,
}

impl HitstopTimer {
    pub fn remaining(&self) -> Duration {
        self.remaining
    }

    pub fn trigger(&mut self, duration: Duration) {
        self.remaining = self.remaining.max(duration);
    }

    pub fn clear(&mut self) {
        self.remaining = Duration::ZERO;
    }

    /// Consumes the frozen part of this step and returns the unfrozen remainder.
    #[must_use]
    pub fn advance(&mut self, unscaled_delta: Duration) -> Duration {
        let frozen = self.remaining.min(unscaled_delta);
        self.remaining -= frozen;
        unscaled_delta - frozen
    }
}

/// State of one group after the latest advance.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SimulationClock {
    pub scale: f32,
    pub paused: bool,
    pub hitstop: HitstopTimer,
    pub elapsed: Duration,
    pub last_delta: Duration,
    remainder: ScaledTimeRemainder,
}

impl Default for SimulationClock {
    fn default() -> Self {
        Self {
            scale: 1.0,
            paused: false,
            hitstop: HitstopTimer::default(),
            elapsed: Duration::ZERO,
            last_delta: Duration::ZERO,
            remainder: ScaledTimeRemainder::ZERO,
        }
    }
}

impl SimulationClock {
    pub fn hitstop_remaining(&self) -> Duration {
        self.hitstop.remaining()
    }

    fn advance(&mut self, delta: Duration) {
        let running = self.hitstop.advance(delta);
        let rate = if self.paused { 0.0 } else { self.scale };
        (self.last_delta, self.remainder) = self
            .remainder
            .advance(running, rate)
            .unwrap_or((Duration::MAX, ScaledTimeRemainder::ZERO));
        self.elapsed = self.elapsed.saturating_add(self.last_delta);
    }
}

/// Independent clocks for the four standard groups and user-defined groups.
/// Custom groups start on first configuration. Absent groups read as zero.
#[derive(Clone, Debug, Resource)]
pub struct SimulationClocks {
    groups: BTreeMap<String, SimulationClock>,
}

impl Default for SimulationClocks {
    fn default() -> Self {
        use ClockGroupId as Id;
        Self {
            groups: [Id::WORLD, Id::COMBAT, Id::UI, Id::CAMERA]
                .map(|id| (id.0.to_owned(), SimulationClock::default()))
                .into(),
        }
    }
}

impl SimulationClocks {
    pub fn clock(&self, group: impl AsRef<str>) -> Option<&SimulationClock> {
        self.groups.get(group.as_ref())
    }

    fn clock_mut(&mut self, group: impl AsRef<str>) -> &mut SimulationClock {
        let name = group.as_ref();
        if !self.groups.contains_key(name) {
            self.groups
                .insert(name.to_owned(), SimulationClock::default());
        }
        self.groups.get_mut(name).unwrap()
    }

    pub fn set_scale(&mut self, group: impl AsRef<str>, scale: f32) {
        self.clock_mut(group).scale = if scale.is_finite() {
            scale.clamp(0.0, 100.0)
        } else {
            0.0
        };
    }

    pub fn set_paused(&mut self, group: impl AsRef<str>, paused: bool) {
        self.clock_mut(group).paused = paused;
    }

    pub fn trigger_hitstop(&mut self, group: impl AsRef<str>, duration: Duration) {
        self.clock_mut(group).hitstop.trigger(duration);
    }

    pub fn clear_hitstop(&mut self, group: impl AsRef<str>) {
        self.clock_mut(group).hitstop.clear();
    }

    /// Hitstop counts down even while paused. Scaled durations saturate on overflow.
    pub fn advance(&mut self, unscaled_delta: Duration) {
        for clock in self.groups.values_mut() {
            clock.advance(unscaled_delta);
        }
    }

    pub fn delta(&self, group: impl AsRef<str>) -> Duration {
        self.clock(group)
            .map_or(Duration::ZERO, |clock| clock.last_delta)
    }

    pub fn delta_secs(&self, group: impl AsRef<str>) -> f32 {
        self.delta(group).as_secs_f32()
    }

    pub fn elapsed(&self, group: impl AsRef<str>) -> Duration {
        self.clock(group)
            .map_or(Duration::ZERO, |clock| clock.elapsed)
    }

    pub fn in_hitstop(&self, group: impl AsRef<str>) -> bool {
        self.clock(group)
            .is_some_and(|clock| !clock.hitstop_remaining().is_zero())
    }
}

/// Initialize [SimulationClocks] and add this system to [crate::CoreStage::First]
/// for elapsed frames, including paused frames. For fixed simulation, call
/// [SimulationClocks::advance] with the tick duration once per tick instead.
pub fn advance_simulation_clocks(time: Res<RealTime>, mut clocks: ResMut<SimulationClocks>) {
    clocks.advance(time.delta());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{App, CoreStage};
    use ClockGroupId as Id;

    #[test]
    fn hitstop_keeps_the_longer_freeze_and_scales_only_the_remainder() {
        let mut clocks = SimulationClocks::default();
        clocks.set_scale(Id::COMBAT, 0.5);
        clocks.trigger_hitstop(Id::COMBAT, Duration::from_millis(25));
        clocks.advance(Duration::from_millis(10));
        assert_eq!(clocks.delta(Id::COMBAT), Duration::ZERO);
        clocks.trigger_hitstop(Id::COMBAT, Duration::from_millis(2));
        assert!(clocks.in_hitstop(Id::COMBAT));
        clocks.advance(Duration::from_millis(20));
        assert!(!clocks.in_hitstop(Id::COMBAT));
        assert_eq!(clocks.delta(Id::COMBAT), Duration::from_micros(2500));
        assert_eq!(clocks.elapsed(Id::UI), Duration::from_millis(30));
    }

    #[test]
    fn pause_and_clear_are_local_and_fractional_nanos_survive_frame_splits() {
        let mut clocks = SimulationClocks::default();
        clocks.set_paused(Id::COMBAT, true);
        clocks.trigger_hitstop(Id::COMBAT, Duration::from_nanos(1));
        clocks.trigger_hitstop(Id::CAMERA, Duration::MAX);
        clocks.clear_hitstop(Id::CAMERA);
        clocks.set_scale("projectiles", 0.25);
        for _ in 0..4 {
            clocks.advance(Duration::from_nanos(1));
        }
        assert_eq!(clocks.elapsed("projectiles"), Duration::from_nanos(1));
        assert_eq!(clocks.elapsed(Id::COMBAT), Duration::ZERO);
        assert!(!clocks.in_hitstop(Id::COMBAT));
        assert_eq!(clocks.elapsed(Id::UI), Duration::from_nanos(4));
        assert_eq!(clocks.elapsed(Id::CAMERA), clocks.elapsed(Id::UI));
    }

    #[test]
    fn rates_and_durations_are_bounded() {
        let mut clocks = SimulationClocks::default();
        for scale in [f32::NAN, -2.0, f32::INFINITY] {
            clocks.set_scale(Id::WORLD, scale);
            clocks.advance(Duration::from_secs(1));
            assert_eq!(clocks.delta_secs(Id::WORLD), 0.0);
        }
        clocks.set_scale(Id::WORLD, 101.0);
        clocks.advance(Duration::from_secs(1));
        assert_eq!(clocks.delta_secs(Id::WORLD), 100.0);
        clocks.advance(Duration::MAX);
        assert_eq!(clocks.elapsed(Id::WORLD), Duration::MAX);
    }

    #[test]
    fn first_stage_uses_real_time_while_virtual_time_is_paused() {
        let mut app = App::new();
        app.init_resource::<SimulationClocks>()
            .unwrap()
            .add_systems(CoreStage::First, advance_simulation_clocks)
            .unwrap();
        app.world_mut()
            .unwrap()
            .resource_mut::<crate::RuntimeTimeSettings>()
            .pause();
        let frame = Duration::from_millis(17);
        app.update_with_delta(frame).unwrap();
        assert_eq!(
            app.world().resource::<SimulationClocks>().elapsed(Id::UI),
            frame
        );
    }
}

//! Host-side effects. Device ids name connections, never physical slots.
use crate::{
    GamepadRumble, HapticCapability, InputSeatId, MAX_GAMEPAD_RUMBLE_DURATION,
    rumble::motor_strength,
};
use nara_app::{CueReconcileAction, PresentationCueLedger};
use nara_ecs::{Res, ResMut, Resource};
use std::{collections::BTreeMap, time::Duration};
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HapticSourceId(pub u64);
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HapticTarget {
    Seat(InputSeatId),
    Device(u64),
    AllRouted,
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HapticRequest {
    pub target: HapticTarget,
    pub source: HapticSourceId,
    pub priority: u8,
    pub strong: f32,
    pub weak: f32,
    pub duration: Duration,
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum HapticCommand {
    Play(HapticRequest),
    StopSource {
        target: HapticTarget,
        source: HapticSourceId,
    },
    StopTarget(HapticTarget),
    StopAll,
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HapticPreferences {
    pub enabled: bool,
    pub intensity: f32,
}
impl Default for HapticPreferences {
    fn default() -> Self {
        Self {
            enabled: true,
            intensity: 1.,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ConfirmedHapticId {
    pub session: u64,
    pub tick: u64,
    pub source: HapticSourceId,
    pub ordinal: u32,
    pub seat: InputSeatId,
}
#[derive(Debug)]
struct Device {
    seat: InputSeatId,
    generation: u64,
    active: Vec<(HapticRequest, Duration)>,
    last: Option<(f32, f32, Duration)>,
    capability: HapticCapability,
}
impl Device {
    fn play(&mut self, r: HapticRequest, now: Duration) -> bool {
        self.active.retain(|(a, _)| a.source != r.source);
        if self.active.len() == 32 {
            let (index, (old, _)) = self
                .active
                .iter()
                .enumerate()
                .min_by_key(|(_, (a, _))| a.priority)
                .unwrap();
            if old.priority > r.priority {
                return false;
            }
            self.active.remove(index);
        }
        self.active.push((r, now.saturating_add(r.duration)));
        true
    }
    fn mix(&self, intensity: f32) -> Option<(f32, f32, Duration)> {
        let p = self.active.iter().map(|(a, _)| a.priority).max()?;
        // Only the expiration of a winning motor can change the output.
        let (mut strong, mut weak) = (0f32, 0f32);
        for (a, _) in self.active.iter().filter(|(a, _)| a.priority == p) {
            strong = strong.max(a.strong);
            weak = weak.max(a.weak);
        }
        let expiry = |strong_channel: bool| {
            self.active
                .iter()
                .filter(|(r, _)| {
                    r.priority == p
                        && if strong_channel {
                            r.strong == strong
                        } else {
                            r.weak == weak
                        }
                })
                .map(|(_, t)| *t)
                .max()
                .unwrap()
        };
        let until = expiry(true).min(expiry(false));
        let strong = motor_strength(strong * intensity);
        let weak = motor_strength(weak * intensity);
        (strong > 0. || weak > 0.).then_some((strong, weak, until))
    }
}
#[derive(Default, Debug, Resource)]
pub struct HapticsMixer {
    now: Duration,
    devices: BTreeMap<u64, Device>,
    preferences: BTreeMap<InputSeatId, HapticPreferences>,
    silent: bool,
    plays: usize,
    speculative: bool,
    fenced: bool,
    confirmed: PresentationCueLedger<ConfirmedHapticId>,
    output: Vec<GamepadRumble>,
}
impl HapticsMixer {
    /// Replace a route after retiring the previous connection at the backend.
    pub fn route_device(
        &mut self,
        id: u64,
        generation: u64,
        seat: InputSeatId,
        capability: HapticCapability,
    ) {
        if self
            .devices
            .get(&id)
            .is_some_and(|old| old.generation > generation)
        {
            return;
        }
        if let Some(d) = self.devices.get_mut(&id)
            && d.generation == generation
            && d.seat == seat
        {
            if capability != HapticCapability::Available {
                d.active.clear();
                d.last = None;
            }
            d.capability = capability;
            return;
        }
        self.devices.insert(
            id,
            Device {
                seat,
                generation,
                active: Vec::new(),
                last: None,
                capability,
            },
        );
    }
    /// Retire all device routes when the host closes its backend.
    pub fn retire_devices(&mut self) {
        self.devices.clear();
        self.output.clear();
    }
    pub fn disconnect(&mut self, id: u64, generation: u64) -> bool {
        if self
            .devices
            .get(&id)
            .is_some_and(|d| d.generation == generation)
        {
            self.devices.remove(&id);
            true
        } else {
            false
        }
    }
    pub fn capability(&self, id: u64) -> HapticCapability {
        self.devices
            .get(&id)
            .map_or(HapticCapability::Unknown, |d| d.capability)
    }
    pub fn summary(&self, seat: InputSeatId) -> crate::InputHapticsSummary {
        let mut capability = HapticCapability::Unknown;
        let mut active = false;
        for device in self.devices.values().filter(|d| d.seat == seat) {
            if capability != HapticCapability::Available {
                capability = device.capability;
            }
            active |= device.last.is_some();
        }
        crate::InputHapticsSummary {
            capability,
            active,
            supported: capability == HapticCapability::Available,
        }
    }
    pub fn active_sources(&self, id: u64) -> usize {
        self.devices.get(&id).map_or(0, |d| d.active.len())
    }
    pub fn set_preferences(&mut self, seat: InputSeatId, mut preferences: HapticPreferences) {
        preferences.intensity = motor_strength(preferences.intensity);
        self.preferences.insert(seat, preferences);
        if !preferences.enabled {
            self.stop(HapticTarget::Seat(seat), None);
        }
    }
    fn stop(&mut self, target: HapticTarget, source: Option<HapticSourceId>) {
        stop(&mut self.devices, target, source);
    }
    /// Sticky through host cleanup, even when the override is removed mid-frame.
    pub fn set_speculative(&mut self, speculative: bool) {
        self.speculative = speculative;
        if speculative {
            self.enter_replay_fence();
        }
    }
    fn enter_replay_fence(&mut self) {
        if !self.fenced {
            self.stop(HapticTarget::AllRouted, None);
            self.plays = 0;
            self.fenced = true;
        }
    }
    /// Call after removing the override and ending replay, before settling the host journal.
    pub fn end_replay_fence(&mut self) {
        if !self.speculative {
            self.fenced = false;
        }
    }
    pub fn suppressed(&self) -> bool {
        self.speculative || self.fenced
    }
    pub fn submit(&mut self, command: HapticCommand) -> bool {
        if self.suppressed() {
            return false;
        }
        match command {
            HapticCommand::Play(r) => {
                return play(
                    r,
                    self.now,
                    &mut self.plays,
                    &mut self.devices,
                    &self.preferences,
                );
            }
            HapticCommand::StopSource { target, source } => self.stop(target, Some(source)),
            HapticCommand::StopTarget(target) => self.stop(target, None),
            HapticCommand::StopAll => self.stop(HapticTarget::AllRouted, None),
        }
        true
    }
    /// Call from the host after settlement. Seat and source come from the journal.
    pub fn submit_confirmed_haptic(
        &mut self,
        id: ConfirmedHapticId,
        mut request: HapticRequest,
    ) -> bool {
        if self.suppressed() {
            return false;
        }
        request.source = id.source;
        request.target = HapticTarget::Seat(id.seat);
        self.confirmed.submit_confirmed(id, || {
            play(
                request,
                self.now,
                &mut self.plays,
                &mut self.devices,
                &self.preferences,
            )
            .then_some(())
            .ok_or(())
        }) == Ok(CueReconcileAction::AdmitConfirmed)
    }
    /// Retire only once the host can no longer deliver effects for this session.
    pub fn retire_session(&mut self, session: u64) {
        self.confirmed.retire_where(|id| id.session == session);
    }
    /// Forget confirmed identities up to an irrevocable host watermark.
    /// The journal must guarantee no further delivery through that tick.
    pub fn retire_through(&mut self, session: u64, tick: u64) {
        self.confirmed
            .retire_where(|id| id.session == session && id.tick <= tick);
    }
    pub fn begin_frame(&mut self, elapsed: Duration) {
        self.now = elapsed;
        for d in self.devices.values_mut() {
            d.active.retain(|(_, expiry)| *expiry > elapsed);
        }
    }
    /// Produce changed outputs only. Submit synchronously before the next poll.
    pub fn finish_frame(&mut self) -> &[GamepadRumble] {
        self.plays = 0;
        self.output.clear();
        let silent = self.suppressed();
        self.silent = silent;
        self.fenced = false;
        for (&id, d) in &mut self.devices {
            if silent {
                d.active.clear();
                // Keep the hardware state until a live dispatch can stop or replace it.
                continue;
            }
            let prefs = self.preferences.get(&d.seat).copied().unwrap_or_default();
            let next = d.mix(prefs.intensity);
            if next != d.last {
                d.last = next;
                self.output.push(match next {
                    Some((strong, weak, until)) => GamepadRumble::Pulse {
                        gamepad: Some(id),
                        strong,
                        weak,
                        duration: until - self.now,
                    },
                    None => GamepadRumble::Stop { gamepad: Some(id) },
                });
            }
        }
        &self.output
    }
    pub fn frame_suppressed(&self) -> bool {
        self.silent
    }
    pub fn submissions(&self) -> &[GamepadRumble] {
        &self.output
    }
}
fn stop(devices: &mut BTreeMap<u64, Device>, target: HapticTarget, source: Option<HapticSourceId>) {
    for (&id, d) in devices {
        if target.includes(id, d.seat) {
            d.active
                .retain(|(a, _)| source.is_some_and(|s| s != a.source));
        }
    }
}
fn play(
    mut r: HapticRequest,
    now: Duration,
    plays: &mut usize,
    devices: &mut BTreeMap<u64, Device>,
    preferences: &BTreeMap<InputSeatId, HapticPreferences>,
) -> bool {
    r.duration = r.duration.min(MAX_GAMEPAD_RUMBLE_DURATION);
    r.strong = motor_strength(r.strong);
    r.weak = motor_strength(r.weak);
    if r.duration.is_zero() || (r.strong == 0. && r.weak == 0.) {
        stop(devices, r.target, Some(r.source));
        return true;
    }
    if *plays >= 256 {
        return false;
    }
    *plays += 1;
    let mut accepted = false;
    for (&id, d) in devices {
        if r.target.includes(id, d.seat)
            && d.capability == HapticCapability::Available
            && preferences.get(&d.seat).is_none_or(|p| p.enabled)
        {
            accepted |= d.play(r, now);
        }
    }
    accepted
}
impl HapticTarget {
    fn includes(self, id: u64, seat: InputSeatId) -> bool {
        match self {
            Self::Seat(s) => s == seat,
            Self::Device(d) => id == d,
            Self::AllRouted => true,
        }
    }
}

pub(crate) fn begin(
    mut mixer: ResMut<HapticsMixer>,
    real: Res<nara_app::RealTime>,
    source: Option<Res<crate::FixedInputOverride>>,
    #[cfg(feature = "replay")] replay: Option<Res<crate::replay::FixedInputReplay>>,
) {
    mixer.begin_frame(real.elapsed);
    if source.is_some() {
        mixer.enter_replay_fence();
    }
    #[cfg(feature = "replay")]
    {
        if replay.is_some_and(|r| !r.accepts_live_input()) {
            mixer.enter_replay_fence();
        }
    }
}
pub(crate) fn fence_tick(
    mut mixer: ResMut<HapticsMixer>,
    source: Option<Res<crate::FixedInputOverride>>,
    #[cfg(feature = "replay")] replay: Option<Res<crate::replay::FixedInputReplay>>,
) {
    if source.is_some() {
        mixer.enter_replay_fence();
    }
    #[cfg(feature = "replay")]
    {
        if replay.is_some_and(|r| !r.accepts_live_input()) {
            mixer.enter_replay_fence();
        }
    }
}
pub(crate) fn finish(mut mixer: ResMut<HapticsMixer>) {
    mixer.finish_frame();
}

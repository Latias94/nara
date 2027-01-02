//! Scoped, unscaled countdowns. Each consumer samples before the game ticks the bank once.
use nara_app::{
    FixedBytes, FixedCapturedResource, FixedCheckpointError, FixedResourceCheckpoint,
    FixedRestorePhase,
};
use nara_ecs::{Component, Entity, Resource, World};
use std::time::Duration;

/// Independent clocks. Attach to an animation player to override its default Actor channel.
/// World is an independent channel, so pausing it never implicitly pauses the UI.
#[derive(Component, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TimeScaleChannel {
    World,
    Actor,
    Camera,
    Particles,
    Ui,
    Custom(u32),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HitStopRequest {
    pub channel: TimeScaleChannel,
    /// None affects every consumer of the channel.
    pub entity: Option<Entity>,
    pub scale: f32,
    pub duration_secs: f32,
    pub priority: u8,
}

impl HitStopRequest {
    pub(crate) fn valid(self) -> bool {
        self.scale.is_finite()
            && self.scale >= 0.0
            && self.duration_secs.is_finite()
            && self.duration_secs > 0.0
    }
}

#[derive(Clone, Debug, PartialEq)]
struct Stop {
    request: HitStopRequest,
    remaining: f64,
}

/// Opaque same-world snapshot, including masked requests and their remaining lifetimes.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TimeScaleBankSnapshot(Vec<Stop>);

/// Insert as an optional resource to scale clip, graph and spring playback. The host owns
/// the clock. Call [Self::tick] once after all consumers of an unscaled simulation step,
/// even during a full freeze. Do not tick separately for each presentation frame or player.
#[derive(Resource, Clone, Debug, Default, PartialEq)]
pub struct TimeScaleBank {
    active: Vec<Stop>,
}

impl TimeScaleBank {
    /// Reject invalid scales and nonpositive or nonfinite durations without changing state.
    pub fn request(&mut self, mut request: HitStopRequest) -> bool {
        if !request.valid() {
            return false;
        }
        request.scale += 0.0;
        self.active.push(Stop {
            request,
            remaining: f64::from(request.duration_secs),
        });
        true
    }

    /// Priority wins across both scopes. At equal priority the slowest scale wins.
    #[must_use]
    pub fn scale(&self, channel: TimeScaleChannel, entity: Option<Entity>) -> f32 {
        self.scale_for(channel, |e| Some(e) == entity)
    }

    pub(crate) fn scale_for(
        &self,
        channel: TimeScaleChannel,
        matches: impl Fn(Entity) -> bool,
    ) -> f32 {
        self.active
            .iter()
            .map(|stop| stop.request)
            .filter(|r| r.channel == channel && r.entity.is_none_or(&matches))
            .max_by(|a, b| {
                a.priority
                    .cmp(&b.priority)
                    .then_with(|| b.scale.total_cmp(&a.scale))
            })
            .map_or(1.0, |r| r.scale)
    }

    /// The selected scale applies to the entire step, including a final partial tick.
    #[must_use]
    pub fn effective_dt(
        &self,
        base_dt: f32,
        channel: TimeScaleChannel,
        entity: Option<Entity>,
    ) -> f32 {
        if !base_dt.is_finite() || base_dt <= 0.0 {
            return 0.0;
        }
        (base_dt * self.scale(channel, entity)).min(f32::MAX)
    }

    pub fn tick(&mut self, dt_secs: f32) {
        if !dt_secs.is_finite() || dt_secs <= 0.0 {
            return;
        }
        self.active.retain_mut(|stop| {
            stop.remaining -= f64::from(dt_secs);
            // Absorb f32 input rounding, e.g. ten 10 ms ticks against a 100 ms stop.
            stop.remaining > f64::from(stop.request.duration_secs) * f64::from(f32::EPSILON)
        });
    }

    #[must_use]
    pub fn snapshot(&self) -> TimeScaleBankSnapshot {
        TimeScaleBankSnapshot(self.active.clone())
    }

    pub fn restore(&mut self, snapshot: &TimeScaleBankSnapshot) {
        self.active.clone_from(&snapshot.0);
    }
}

pub(crate) fn playback_channel(world: &World, owner: Entity) -> TimeScaleChannel {
    world
        .get::<TimeScaleChannel>(owner)
        .copied()
        .unwrap_or(TimeScaleChannel::Actor)
}

pub(crate) fn playback_delta(
    world: &World,
    owner: Entity,
    delta: Duration,
    speed: f32,
) -> Option<Duration> {
    let scale = world.get_resource::<TimeScaleBank>().map_or(1.0, |bank| {
        bank.scale(playback_channel(world, owner), Some(owner))
    });
    // Round once after composing both rates, so a small speed can offset a large scale.
    let rate = f64::from(scale) * f64::from(speed);
    if rate == 1.0 {
        Some(delta)
    } else {
        Duration::try_from_secs_f64(delta.as_secs_f64() * rate).ok()
    }
}

impl FixedResourceCheckpoint for TimeScaleBank {
    const KEY: &'static str = "nara.animation.time-scale.v1";
    fn optional() -> bool {
        true
    }
    fn related(&self, _: &World, entities: &mut Vec<Entity>) {
        entities.extend(self.active.iter().filter_map(|s| s.request.entity));
    }
    fn capture(&self, _: &World) -> Result<FixedCapturedResource, FixedCheckpointError> {
        let saved = self.clone();
        Ok(FixedCapturedResource {
            preflight: None,
            restore: Box::new(move |world, phase| {
                if phase == FixedRestorePhase::Write {
                    world.insert_resource(saved.clone());
                }
                Ok(())
            }),
        })
    }
    fn encode(&self, _: &World, out: &mut FixedBytes<'_>) {
        let mut entries: Vec<_> = self
            .active
            .iter()
            .map(|stop| {
                out.entry_bytes(|entry| {
                    let r = stop.request;
                    r.channel.write(entry);
                    entry.option(r.entity, |out, e| out.entity(e));
                    entry.floats([r.scale, r.duration_secs]);
                    entry.tag(r.priority);
                    entry.f64(stop.remaining);
                })
            })
            .collect();
        entries.sort_unstable();
        out.len_prefix(entries.len());
        for entry in entries {
            out.bytes(&entry);
        }
    }
}

impl TimeScaleChannel {
    fn write(&self, out: &mut FixedBytes<'_>) {
        match *self {
            TimeScaleChannel::World => out.tag(0),
            TimeScaleChannel::Actor => out.tag(1),
            TimeScaleChannel::Camera => out.tag(2),
            TimeScaleChannel::Particles => out.tag(3),
            TimeScaleChannel::Ui => out.tag(4),
            TimeScaleChannel::Custom(id) => {
                out.tag(5);
                out.u64(id.into());
            }
        }
    }
}

impl nara_app::FixedCheckpoint for TimeScaleChannel {
    const KEY: &'static str = "nara.animation.time-scale-channel.v1";
    fn fixed_in_world(&self, world: &World, owner: Entity) -> bool {
        world
            .get::<crate::AnimationPlayer>(owner)
            .is_some_and(|p| p.clock == crate::SimClock::Fixed)
            || world
                .get::<crate::graph::AnimationGraphPlayer>(owner)
                .is_some_and(|p| p.clock == crate::SimClock::Fixed)
    }

    fn same_fixed_state(&self, saved: &Self) -> bool {
        self == saved
    }
    fn encode(&self, _: &World, _: Entity, out: &mut FixedBytes<'_>) {
        self.write(out);
    }
}

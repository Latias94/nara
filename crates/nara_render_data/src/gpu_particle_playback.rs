use std::any::TypeId;
use std::sync::{Arc, OnceLock};

use nara_ecs::{
    Component, Entity,
    bevy_ecs::{lifecycle::HookContext, world::DeferredWorld},
};

use crate::GpuParticleEmitter2d;

static EMITTER_3D_TYPE_ID: OnceLock<TypeId> = OnceLock::new();

/// Registers the 3D GPU particle emitter component type so [`GpuParticlePlayback`] can detect
/// 3D attachment across crate boundaries without depending on `nara_render_data_3d`.
pub fn register_emitter_3d_type<T: 'static>() {
    let _ = EMITTER_3D_TYPE_ID.set(TypeId::of::<T>());
}

/// GPU particle playback shared by 2D and 3D emitters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GpuParticlePlaybackMode {
    #[default]
    Playing,
    Paused,
    Stopped,
}

/// Live playback controls and burst requests. The emitter component owns the authored settings.
#[derive(Debug, Default, Component)]
#[component(clone_behavior = Ignore, on_insert = sync_attached_emitters)]
pub struct GpuParticlePlayback {
    mode: GpuParticlePlaybackMode,
    streams: [Stream; 2],
    attached: [bool; 2],
}

#[derive(Debug, Default)]
struct Stream {
    generation: Arc<()>,
    bursts: u32,
}

/// The simulation that owns a playback stream on the entity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuParticleDimension {
    TwoD,
    ThreeD,
}

impl GpuParticleDimension {
    pub fn detach(self, mut world: DeferredWorld<'_>, entity: Entity) {
        if let Some(mut playback) = world.get_mut::<GpuParticlePlayback>(entity) {
            playback.attached[self as usize] = false;
            if playback.attached.contains(&true) {
                playback.streams[self as usize] = Stream::default();
            } else {
                *playback = GpuParticlePlayback::default();
            }
        }
    }
}

pub fn sync_attached_emitters(mut world: DeferredWorld<'_>, context: HookContext) {
    let entity = context.entity;
    let has_3d = EMITTER_3D_TYPE_ID
        .get()
        .and_then(|&tid| world.components().get_id(tid))
        .is_some_and(|cid| world.entity(entity).contains_id(cid));
    let attached = [world.get::<GpuParticleEmitter2d>(entity).is_some(), has_3d];
    if let Some(mut playback) = world.get_mut::<GpuParticlePlayback>(entity) {
        playback.attached = attached;
        if attached.contains(&true) {
            for (stream, attached) in playback.streams.iter_mut().zip(attached) {
                if !attached {
                    stream.bursts = 0;
                }
            }
        }
    }
}

impl GpuParticlePlayback {
    pub const fn mode(&self) -> GpuParticlePlaybackMode {
        self.mode
    }

    pub const fn is_playing(&self) -> bool {
        matches!(self.mode, GpuParticlePlaybackMode::Playing)
    }

    /// Resumes a paused stream or starts a cleared stream from its first emission.
    pub fn play(&mut self) {
        self.mode = GpuParticlePlaybackMode::Playing;
    }

    /// Freezes both particle age and the emission clock.
    pub fn pause(&mut self) {
        if self.is_playing() {
            self.mode = GpuParticlePlaybackMode::Paused;
        }
    }

    /// Discards all live particles and queued bursts.
    pub fn stop(&mut self) {
        if self.mode != GpuParticlePlaybackMode::Stopped {
            self.restart();
            self.mode = GpuParticlePlaybackMode::Stopped;
        }
    }

    /// Discards the previous stream and replays the initial burst at the next simulation step.
    pub fn restart(&mut self) {
        self.mode = GpuParticlePlaybackMode::Playing;
        self.streams = Default::default();
    }

    /// Queues extra births for each attached emitter's next playing step. A paused emitter
    /// retains its request independently of the other emitter.
    pub fn burst(&mut self, count: u32) {
        if self.mode != GpuParticlePlaybackMode::Stopped {
            let preparing = !self.attached.contains(&true);
            for (stream, attached) in self.streams.iter_mut().zip(self.attached) {
                if preparing || attached {
                    stream.bursts = stream.bursts.saturating_add(count);
                }
            }
        }
    }

    /// Captures the identity of the current particle stream for a renderer cache.
    pub fn generation(&self, dimension: GpuParticleDimension) -> &Arc<()> {
        &self.streams[dimension as usize].generation
    }

    /// Takes immediate births for one simulation step.
    pub fn take_burst(&mut self, dimension: GpuParticleDimension) -> u32 {
        if self.is_playing() {
            std::mem::take(&mut self.streams[dimension as usize].bursts)
        } else {
            0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara_ecs::World;

    #[test]
    fn playback_2d_delivers_bursts_and_resets_when_last_emitter_is_removed() {
        use GpuParticleDimension::TwoD;

        let mut world = World::new();
        let mut initial = GpuParticlePlayback::default();
        initial.burst(2);
        let entity = world.spawn((GpuParticleEmitter2d::default(), initial)).id();
        let mut playback = world.get_mut::<GpuParticlePlayback>(entity).unwrap();
        let generation = Arc::clone(playback.generation(TwoD));
        playback.burst(5);
        assert_eq!(playback.take_burst(TwoD), 7);
        assert_eq!(playback.take_burst(TwoD), 0);
        playback.pause();
        playback.burst(4);
        assert_eq!(playback.take_burst(TwoD), 0);

        world.entity_mut(entity).remove::<GpuParticleEmitter2d>();
        let mut playback = world.get_mut::<GpuParticlePlayback>(entity).unwrap();
        assert!(!Arc::ptr_eq(playback.generation(TwoD), &generation));
        assert_eq!(playback.mode(), GpuParticlePlaybackMode::Playing);
        assert_eq!(playback.take_burst(TwoD), 0);
    }
}

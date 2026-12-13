use std::sync::Arc;

use nara_ecs::Component;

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
#[component(clone_behavior = Ignore)]
pub struct GpuParticlePlayback {
    mode: GpuParticlePlaybackMode,
    generation: Arc<()>,
    bursts: u32,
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
            *self = Self {
                mode: GpuParticlePlaybackMode::Stopped,
                ..Self::default()
            };
        }
    }

    /// Discards the previous stream and replays the initial burst at the next simulation step.
    pub fn restart(&mut self) {
        *self = Self::default();
    }

    /// Queues extra births for the next playing step. A paused emitter retains the request.
    pub fn burst(&mut self, count: u32) {
        if self.mode != GpuParticlePlaybackMode::Stopped {
            self.bursts = self.bursts.saturating_add(count);
        }
    }

    /// Captures the identity of the current particle stream for a renderer cache.
    pub fn generation(&self) -> &Arc<()> {
        &self.generation
    }

    /// Takes immediate births for one simulation step.
    pub fn take_burst(&mut self) -> u32 {
        if self.is_playing() {
            std::mem::take(&mut self.bursts)
        } else {
            0
        }
    }
}

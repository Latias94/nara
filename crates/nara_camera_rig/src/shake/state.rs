use crate::{
    effects::{CameraShakeNoise, CameraTrauma},
    finite_nonnegative,
};
use nara_app::{App, PluginError, VirtualTime};
use nara_core::{Affine2, Mat4, Quat, Vec2, Vec3};
use nara_ecs::{
    Allow, Commands, Component, Disabled, Entity, On, Query, With, Without,
    bevy_ecs::lifecycle::Remove,
};

use super::CameraShake;

use crate::CAMERA_RIG_PLUGIN_ID;

/// Live trauma and noise phase for [`CameraShake`].
#[derive(Debug, Default, Component)]
#[component(clone_behavior = Ignore)]
pub struct CameraShakeState {
    trauma: CameraTrauma,
    elapsed: f64,
    last_frame: Option<u64>,
}

impl CameraShakeState {
    // Both projections share one frame identity, local phase and pre-decay sample.
    fn advance_clock(&mut self, settings: &CameraShake, frame: u64, time: &VirtualTime) -> f32 {
        let delta = if self.last_frame.replace(frame) == Some(frame) {
            std::time::Duration::ZERO
        } else {
            time.delta
        };
        self.elapsed += delta.as_secs_f64();
        self.trauma.advance(
            settings.initial_trauma,
            settings.decay,
            delta.as_secs_f32(),
            frame,
        )
    }

    pub(crate) fn advance(&mut self, shake: &CameraShake, time: &VirtualTime) -> Affine2 {
        let strength = self.advance_clock(shake, time.frame, time);
        if strength == 0.0 {
            return Affine2::IDENTITY;
        }
        let elapsed = self.elapsed * f64::from(finite_nonnegative(shake.frequency));
        let translation = strength
            * Vec2::new(
                finite_nonnegative(shake.max_translation.x)
                    * CameraShakeNoise(shake.seed).sample_1d(elapsed * 9.0),
                finite_nonnegative(shake.max_translation.y)
                    * CameraShakeNoise(shake.seed ^ 0xa511_e9b3).sample_1d(elapsed * 11.0),
            );
        let rotation = strength
            * finite_nonnegative(shake.max_rotation.z)
            * CameraShakeNoise(shake.seed ^ 0x63d8_3595).sample_1d(elapsed * 13.0);
        Affine2::from_angle_translation(rotation, translation)
    }
    #[must_use]
    pub const fn trauma(&self) -> f32 {
        self.trauma.get()
    }

    #[must_use]
    pub const fn elapsed(&self) -> f64 {
        self.elapsed
    }

    #[must_use]
    pub const fn is_shaking(&self) -> bool {
        self.trauma() > 0.0
    }

    /// Sets the live trauma in `0..=1`. NaN sets it to zero.
    pub fn set_trauma(&mut self, amount: f32) {
        self.trauma.set(amount);
    }

    /// Adds a finite positive impulse, saturating at full trauma.
    pub fn add_trauma(&mut self, amount: f32) {
        self.trauma.add(amount);
    }

    /// Adds a one-shot trauma impulse.
    pub fn impulse(&mut self, amount: f32) {
        self.add_trauma(amount);
    }

    /// Stops the shake, suppresses any unapplied initial trauma, and rewinds the noise phase.
    pub fn reset(&mut self) {
        self.trauma.reset();
        self.elapsed = 0.0;
    }

    /// Stops the shake and records `settings.initial_trauma` as already applied.
    pub fn clear(&mut self, settings: &CameraShake) {
        self.trauma.clear(settings.initial_trauma);
        self.elapsed = 0.0;
    }

    pub(crate) fn sample_frame(
        &mut self,
        settings: &CameraShake,
        frame: u64,
        time: &VirtualTime,
    ) -> Option<Mat4> {
        let strength = self.advance_clock(settings, frame, time);
        if strength == 0.0 {
            return None;
        }
        let phase = self.elapsed * f64::from(finite_nonnegative(settings.frequency));
        let point = [phase, phase * 0.73 + 17.0, phase * 0.41 + 31.0];
        let axis = |axis: u32, amplitude| {
            strength
                * finite_nonnegative(amplitude)
                * CameraShakeNoise(settings.seed ^ axis.wrapping_mul(0x9e37_79b9)).sample_3d(point)
        };
        let translation = Vec3::new(
            axis(1, settings.max_translation.x),
            axis(2, settings.max_translation.y),
            axis(3, settings.max_translation.z),
        );
        let rotation = Quat::from_rotation_y(axis(5, settings.max_rotation.y))
            * Quat::from_rotation_x(axis(4, settings.max_rotation.x))
            * Quat::from_rotation_z(axis(6, settings.max_rotation.z));
        Some(Mat4::from_rotation_translation(rotation, translation))
    }
}

pub(crate) fn install(app: &mut App) -> Result<(), PluginError> {
    app.register_required_components::<CameraShake, CameraShakeState>(CAMERA_RIG_PLUGIN_ID)?;
    app.add_observer(reset_removed_shake)?;
    Ok(())
}

fn reset_removed_shake(
    event: On<Remove<CameraShake>>,
    mut states: Query<&mut CameraShakeState, Allow<Disabled>>,
) {
    if let Ok(mut state) = states.get_mut(event.entity) {
        *state = CameraShakeState::default();
    }
}

pub(crate) fn maintain_shake_state(
    mut commands: Commands,
    missing: Query<Entity, (With<CameraShake>, Without<CameraShakeState>)>,
    detached: Query<Entity, (Without<CameraShake>, With<CameraShakeState>)>,
) {
    for entity in &missing {
        commands
            .entity(entity)
            .try_insert(CameraShakeState::default());
    }
    for entity in &detached {
        commands.entity(entity).try_remove::<CameraShakeState>();
    }
}

#[test]
fn flat_phase_is_local_repeatable_and_rewindable() {
    let settings = CameraShake {
        initial_trauma: 1.,
        decay: 1.,
        ..Default::default()
    };
    let mut state = CameraShakeState::default();
    let mut time = VirtualTime {
        frame: 1,
        elapsed: std::time::Duration::from_secs(40),
        delta: std::time::Duration::from_millis(125),
    };
    let first = state.advance(&settings, &time);
    assert_eq!(first, state.advance(&settings, &time));
    assert_eq!(state.elapsed(), 0.125);
    assert_eq!(state.trauma(), 0.875);
    state.reset();
    state.impulse(1.);
    time.frame += 1;
    time.elapsed += time.delta;
    assert_eq!(first, state.advance(&settings, &time));
}

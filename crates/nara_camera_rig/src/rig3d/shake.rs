use crate::effects::{CameraShakeNoise, CameraTrauma, finite_nonnegative};
use nara_app::{App, PluginError, VirtualTime};
use nara_core::{Mat4, Quat, Vec3};
use nara_ecs::{
    Allow, Commands, Component, Disabled, Entity, On, Query, With, Without,
    bevy_ecs::lifecycle::Remove,
};

use super::CameraShake3d;

use super::CAMERA_RIG_3D_PLUGIN_ID;

/// Live trauma and noise phase for [`CameraShake3d`].
#[derive(Debug, Default, Component)]
#[component(clone_behavior = Ignore)]
pub struct CameraShake3dState {
    trauma: CameraTrauma,
    elapsed: f64,
    last_frame: Option<u64>,
}

impl CameraShake3dState {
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
    pub fn clear(&mut self, settings: &CameraShake3d) {
        self.trauma.clear(settings.initial_trauma);
        self.elapsed = 0.0;
    }

    pub(super) fn sample_frame(
        &mut self,
        settings: &CameraShake3d,
        frame: u64,
        time: &VirtualTime,
    ) -> Option<Mat4> {
        let delta = if self.last_frame.replace(frame) == Some(frame) {
            std::time::Duration::ZERO
        } else {
            time.delta
        };
        self.elapsed += delta.as_secs_f64();
        let strength = self.trauma.advance(
            settings.initial_trauma,
            settings.decay,
            delta.as_secs_f32(),
            frame,
        );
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

pub(super) fn install(app: &mut App) -> Result<(), PluginError> {
    app.register_required_components::<CameraShake3d, CameraShake3dState>(CAMERA_RIG_3D_PLUGIN_ID)?;
    app.add_observer(reset_removed_shake)?;
    Ok(())
}

fn reset_removed_shake(
    event: On<Remove<CameraShake3d>>,
    mut states: Query<&mut CameraShake3dState, Allow<Disabled>>,
) {
    if let Ok(mut state) = states.get_mut(event.entity) {
        *state = CameraShake3dState::default();
    }
}

pub(super) fn maintain_shake_state(
    mut commands: Commands,
    missing: Query<Entity, (With<CameraShake3d>, Without<CameraShake3dState>)>,
    detached: Query<Entity, (Without<CameraShake3d>, With<CameraShake3dState>)>,
) {
    for entity in &missing {
        commands
            .entity(entity)
            .try_insert(CameraShake3dState::default());
    }
    for entity in &detached {
        commands.entity(entity).try_remove::<CameraShake3dState>();
    }
}

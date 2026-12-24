use std::{f32::consts::TAU, time::Duration};

use nara::{asset::add_asset, ecs::bevy_ecs::error::Result, prelude::*};

pub(crate) const ARRIVAL_BUS: &str = "arrival";
#[cfg(feature = "desktop")]
pub(crate) const MENU_BUS: &str = "menu";

#[derive(Resource)]
pub(crate) struct Sounds {
    pub(crate) pickup: Handle<AudioClip>,
    pub(crate) impact: Handle<AudioClip>,
    pub(crate) escaped: Handle<AudioClip>,
    pub(crate) expired: Handle<AudioClip>,
}

impl Sounds {
    pub(crate) fn register(world: &mut World) -> Result<Self> {
        Ok(Self {
            pickup: add_clip(world, &[(523.25, 65), (783.99, 105)])?,
            impact: add_clip(world, &[(185.0, 70), (116.54, 105)])?,
            escaped: add_clip(world, &[(523.25, 90), (659.25, 90), (1046.50, 230)])?,
            expired: add_clip(world, &[(246.94, 140), (185.0, 230)])?,
        })
    }
}

#[cfg(feature = "desktop")]
#[derive(Resource)]
pub(crate) struct MenuSounds {
    pub(crate) focus: Handle<AudioClip>,
    pub(crate) confirm: Handle<AudioClip>,
}

#[cfg(feature = "desktop")]
impl MenuSounds {
    pub(crate) fn register(world: &mut World) -> Result<Self> {
        Ok(Self {
            focus: add_clip(world, &[(659.25, 23)])?,
            confirm: add_clip(world, &[(587.33, 29), (880.0, 42)])?,
        })
    }
}

fn add_clip(world: &mut World, notes: &[(f32, u16)]) -> Result<Handle<AudioClip>> {
    const SAMPLE_RATE: u32 = 22_050;
    let mut samples = Vec::new();
    for &(frequency, milliseconds) in notes {
        // Each note starts on the next whole frame after its own truncated sample count.
        let count = SAMPLE_RATE * u32::from(milliseconds) / 1_000;
        let duration = Duration::from_millis(u64::from(milliseconds)).as_secs_f32();
        for sample in 0..count {
            let age = sample as f32 / SAMPLE_RATE as f32;
            let attack = (age * 180.0).min(1.0);
            let release = ((duration - age) * 32.0).clamp(0.0, 1.0);
            let phase = TAU * frequency * age;
            let signal = (phase.sin() + 0.18 * (2.0 * phase).sin()) * 0.25;
            samples.push(signal * attack * release);
        }
    }
    let clip = AudioClip::from_mono_f32(SAMPLE_RATE, &samples)?;
    Ok(add_asset(world, clip)?)
}

//! Daylight presets, the valley camera and interactive style controls.

use super::SceneMotion;
use crate::pipeline::{PainterlySettings, PainterlyStyle};
use nara::prelude::*;
use std::str::FromStr;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Resource)]
pub enum TimePreset {
    Afternoon,
    Sunset,
    Night,
}

impl TimePreset {
    #[cfg(not(target_arch = "wasm32"))]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Afternoon => "Summer Afternoon",
            Self::Sunset => "Sunset",
            Self::Night => "Summer Night",
        }
    }

    const fn hours(self) -> f32 {
        match self {
            Self::Afternoon => 14.5,
            Self::Sunset => 18.78,
            Self::Night => 21.5,
        }
    }

    const fn next(self) -> Self {
        match self {
            Self::Afternoon => Self::Sunset,
            Self::Sunset => Self::Night,
            Self::Night => Self::Afternoon,
        }
    }
}

impl FromStr for TimePreset {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "afternoon" => Ok(Self::Afternoon),
            "sunset" => Ok(Self::Sunset),
            "night" => Ok(Self::Night),
            _ => Err(format!(
                "unknown preset {value:?}, expected afternoon|sunset|night"
            )),
        }
    }
}

pub(super) fn spawn_atmosphere(
    world: &mut World,
    target: RenderTarget,
    preset: TimePreset,
    motion: SceneMotion,
) {
    let cycle = DayNightCycle3d {
        time_of_day_hours: preset.hours(),
        paused: motion != SceneMotion::Interactive,
        day_length_seconds: 960.0,
        ..Default::default()
    };
    let mut sky = AtmosphericSky3d {
        star_intensity: 2.0,
        milky_way_intensity: 1.55,
        cirrus_coverage: 0.085,
        horizon_haze: 0.15,
        ..Default::default()
    };
    cycle.apply_to_sky(&mut sky);
    world.spawn((
        Name::new("Valley atmosphere"),
        cycle,
        sky,
        VolumetricFog3d {
            base_density: 0.0,
            max_distance: 68.0,
            grid_dimensions: FogGridDimensions(if cfg!(target_arch = "wasm32") {
                [48, 28, 24]
            } else {
                [64, 36, 32]
            }),
            aerial_perspective: AerialPerspectiveSettings3d {
                enabled: true,
                horizon_blend_start: 0.0,
                horizon_blend_end: 0.14,
                horizon_blend_strength: 0.72,
                ..Default::default()
            },
            ..Default::default()
        },
    ));
    world.spawn((
        Name::new("Valley overlook"),
        nara::post_process3d::prelude::TemporalUpscaler {
            scale: nara::post_process3d::prelude::RenderScalePolicy::Dynamic { min: 0.5, max: 1.0 },
            ..Default::default()
        },
        nara::render_wgpu::ColorGradingSettings {
            saturation: 1.04,
            ..Default::default()
        },
        TaaSettings {
            sharpen_strength: 0.,
            ..Default::default()
        },
        BloomSettings {
            enabled: true,
            soft_knee: 0.0,
            mode: BloomMode::MipChain,
            threshold: 1.2,
            intensity: 0.16,
            radius: 19.0,
        },
        Camera {
            target,
            projection: CameraProjection::Perspective {
                fov_y: 49.0_f32.to_radians(),
                near: 0.15,
                far: None,
            },
            ..Camera::pbr_3d()
        },
        Transform::from_xyz(10.8, 7.7, 18.6).looking_at(Vec3::new(-0.8, 4.0, -12.2), Vec3::Y),
        GtaoSettings::default(),
        AutoExposure3d {
            exposure_compensation_ev: 0.55,
            low_light_bias_ev: -3.2,
            adaptation_speed_up: 6.0,
            adaptation_speed_down: 4.0,
            low_percentile: 0.20,
            high_percentile: 0.83,
            ..Default::default()
        },
    ));
    world.spawn((
        Name::new("Summer sun"),
        DayNightSunLight,
        DirectionalLight {
            shadows_enabled: true,
            ..Default::default()
        },
    ));
    world.spawn((
        Name::new("Moon"),
        DayNightMoonLight,
        DirectionalLight {
            shadows_enabled: true,
            ..Default::default()
        },
    ));
    world.spawn(AmbientLight::default());
    world.spawn((
        Name::new("Summer cumulus"),
        VolumetricClouds3d {
            coverage: 0.48,
            shadow_strength: 0.65,
            shadow_extent: 600.0,
            temporal_blend: 0.85,
            base_altitude: 140.0,
            layer_thickness: 320.0,
            cloud_scale: 0.0025,
            density: 0.032,
            anvil_bias: 0.44,
            weather_scale: 1.0 / 3200.0,
            weather_contrast: 1.08,
            ray_steps: 44,
            light_steps: 7,
            silver_lining: 0.66,
            detail_erosion: 0.47,
            ambient_tint: Color::rgb(0.92, 0.98, 1.0),
            ..Default::default()
        },
    ));
    world.spawn(VolumetricGodrays3d {
        intensity: 0.28,
        density: 0.018,
        temporal_blend: 0.85,
        max_distance: 125.0,
        ..Default::default()
    });
}

pub(super) fn handle_keys(
    keys: Res<ButtonInput<KeyCode>>,
    mut settings: ResMut<PainterlySettings>,
    mut preset: ResMut<TimePreset>,
    mut clock: ResMut<RuntimeTimeSettings>,
    mut cycles: Query<&mut DayNightCycle3d>,
) {
    let mut next_preset = *preset;
    let style_key = [
        KeyCode::Digit1,
        KeyCode::Digit2,
        KeyCode::Digit3,
        KeyCode::Digit4,
        KeyCode::Digit5,
    ]
    .into_iter()
    .zip(PainterlyStyle::ALL)
    .find(|(key, _)| keys.just_pressed(*key));
    if let Some((_, style)) = style_key {
        if style == PainterlyStyle::NightCafe || settings.style == PainterlyStyle::NightCafe {
            next_preset = style.default_preset();
        }
        settings.style = style;
    }
    if keys.just_pressed(KeyCode::KeyS) {
        settings.split_screen = !settings.split_screen;
    }
    if keys.just_pressed(KeyCode::KeyT) {
        next_preset = next_preset.next();
    }
    if next_preset != *preset {
        *preset = next_preset;
        for mut cycle in &mut cycles {
            cycle.time_of_day_hours = preset.hours();
        }
    }
    if keys.just_pressed(KeyCode::Space) {
        let paused = !clock.paused();
        clock.set_paused(paused);
    }
}

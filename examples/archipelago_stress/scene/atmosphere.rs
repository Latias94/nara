//! Camera cuts, daylight presets and ocean modes for the interactive and fixed-time scenes.

use nara::prelude::*;

use crate::DemoResult;

use super::{TAA, TAA_SAMPLES, terrain::ISLAND_SIZE};

#[derive(Clone, Copy, PartialEq, Eq, Component)]
pub enum Preset {
    Dawn,
    Noon,
    Sunset,
    Night,
}

impl Preset {
    pub(crate) fn hour(self) -> f32 {
        match self {
            Self::Dawn => 5.99,
            Self::Noon => 12.35,
            Self::Sunset => 17.16,
            Self::Night => 3.32,
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn label(self) -> &'static str {
        match self {
            Self::Dawn => "Dawn",
            Self::Noon => "Noon",
            Self::Sunset => "Sunset",
            Self::Night => "Starry night",
        }
    }

    fn next(self) -> Self {
        match self {
            Self::Dawn => Self::Noon,
            Self::Noon => Self::Sunset,
            Self::Sunset => Self::Night,
            Self::Night => Self::Dawn,
        }
    }
}

#[derive(Clone, Copy)]
pub enum Ocean {
    Fft,
    Gerstner,
}

impl Ocean {
    #[cfg(not(target_arch = "wasm32"))]
    pub fn label(self) -> &'static str {
        match self {
            Self::Fft => "FFT",
            Self::Gerstner => "Gerstner",
        }
    }

    pub(crate) fn model(self) -> WaterWaveModel {
        match self {
            Self::Fft => WaterWaveModel::FftSpectrum(OceanSpectrumConfig {
                resolution: 128,
                patch_size: 96.0,
                wind_speed: 11.0,
                choppiness: 1.25,
                amplitude_scale: 1.0,
                foam_threshold: 0.34,
                foam_strength: 0.90,
                caustic_strength: 0.35,
                seed: 42,
                ..Default::default()
            }),
            Self::Gerstner => WaterWaveModel::Gerstner,
        }
    }

    pub(super) fn surface(self) -> Water3d {
        Water3d {
            size: Vec2::splat(ISLAND_SIZE),
            subdivisions: 128,
            infinite_ocean: true,
            use_world_wind: true,
            shallow_color: SHALLOW_WATER,
            deep_color: DEEP_WATER,
            subsurface_color: Color::rgb(0.022, 0.73, 0.39),
            absorption: Vec3::new(0.69, 0.19, 0.11),
            foam_color: SEA_FOAM,
            foam_depth: 0.41,
            foam_decay_rate: 0.75,
            wave_model: self.model(),
            wave_amplitude: 0.32,
            wave_frequency: 0.63,
            refraction_strength: 0.016,
            roughness: 0.18,
            ..Default::default()
        }
    }
}

const SHALLOW_WATER: Color = Color::rgb(0.018, 0.59, 0.40);
const DEEP_WATER: Color = Color::rgb(0.004, 0.112, 0.144);
const SEA_FOAM: Color = Color::rgb(0.88, 0.97, 0.94);

#[derive(Clone, Copy, PartialEq, Eq, Component)]
pub(super) enum Shot {
    Cove,
    Lagoon,
    Lighthouse,
    Stars,
}

impl Shot {
    fn lens(self) -> (&'static str, Vec3, Vec3, f32) {
        match self {
            Self::Cove => (
                "Cove overlook",
                Vec3::new(66.0, 11.0, 49.5),
                Vec3::new(-41.0, 11.3, -5.0),
                55.5,
            ),
            Self::Lagoon => (
                "Lagoon at water level",
                Vec3::new(32.0, 3.4, 32.0),
                Vec3::new(-34.0, 10.5, 1.0),
                54.0,
            ),
            Self::Lighthouse => (
                "Lighthouse terrace",
                Vec3::new(-19.0, 35.0, 39.0),
                Vec3::new(-64.0, 43.0, 12.0),
                46.0,
            ),
            Self::Stars => (
                "Stargazing bluff",
                Vec3::new(66.0, 11.0, 49.5),
                Vec3::new(-46.0, 33.2, 29.5),
                58.5,
            ),
        }
    }
}

const SHOTS: [(KeyCode, Shot); 4] = [
    (KeyCode::Digit1, Shot::Cove),
    (KeyCode::Digit2, Shot::Lagoon),
    (KeyCode::Digit3, Shot::Lighthouse),
    (KeyCode::Digit4, Shot::Stars),
];

pub(super) fn spawn_atmosphere(
    world: &mut World,
    target: RenderTarget,
    preset: Preset,
    interactive: bool,
) -> DemoResult<Entity> {
    world.spawn((
        Name::new("Solar light"),
        DayNightSunLight,
        DirectionalLight {
            shadows_enabled: true,
            ..Default::default()
        },
    ));
    world.spawn((
        Name::new("Lunar light"),
        DayNightMoonLight,
        DirectionalLight {
            shadows_enabled: true,
            ..Default::default()
        },
    ));
    world.spawn(AmbientLight::default());
    let clouds = VolumetricClouds3d {
        planet_radius: 500_000.0,
        base_altitude: 245.0,
        layer_thickness: 175.0,
        coverage: 0.46,
        density: 0.016,
        cloud_scale: 0.0017,
        weather_scale: 1.0 / 6_200.0,
        weather_contrast: 1.65,
        detail_erosion: 0.56,
        forward_scattering: 0.54,
        ray_steps: 42,
        shadow_strength: 0.72,
        shadow_extent: 900.0,
        temporal_blend: 0.85,
        resolution_scale: 0.5,
        ..Default::default()
    };
    let godrays = VolumetricGodrays3d {
        intensity: 0.22,
        density: 0.025,
        anisotropy: 0.82,
        temporal_blend: 0.75,
        dust_strength: 0.45,
        max_distance: 190.0,
        ..Default::default()
    };
    #[cfg(target_arch = "wasm32")]
    let (clouds, godrays) = {
        let tier = RenderQualityTier::Medium;
        let step_scale = tier.cloud_step_scale();
        let clouds = VolumetricClouds3d {
            ray_steps: (42.0 * step_scale).round().clamp(16.0, 56.0) as u32,
            light_steps: (clouds.light_steps as f32 * step_scale)
                .round()
                .clamp(2.0, 8.0) as u32,
            resolution_scale: (0.5 * tier.cloud_resolution_scale()).clamp(0.25, 1.0),
            ..clouds
        };
        (clouds, godrays.with_quality_tier(tier))
    };
    world.spawn(clouds);
    world.spawn(godrays);
    world.spawn(VolumetricFog3d {
        base_density: 0.0,
        max_distance: 160.0,
        grid_dimensions: FogGridDimensions(if cfg!(target_arch = "wasm32") {
            [48, 28, 24]
        } else {
            [64, 36, 32]
        }),
        aerial_perspective: AerialPerspectiveSettings3d {
            enabled: true,
            horizon_blend_start: 0.0,
            horizon_blend_end: 0.16,
            horizon_blend_strength: 0.80,
            ..Default::default()
        },
        ..Default::default()
    });
    let active = if preset == Preset::Night {
        Shot::Stars
    } else {
        Shot::Cove
    };
    let mut eye = Transform::IDENTITY;
    for (_, shot) in SHOTS {
        let (name, position, subject, fov) = shot.lens();
        let pose = Transform::from_translation(position)
            .try_looking_at(subject, Vec3::Y)
            .ok_or("invalid archipelago camera pose")?;
        if shot == active {
            eye = pose;
        }
        world.spawn((
            Name::new(name),
            shot,
            pose,
            VirtualCamera {
                enabled: shot == active,
                projection: Some(CameraProjection::Perspective {
                    fov_y: fov.to_radians(),
                    near: 0.12,
                    far: None,
                }),
                ..VirtualCamera::pbr_3d()
            },
        ));
    }
    let camera = world
        .spawn((
            Name::new("Archipelago camera"),
            eye,
            preset,
            Camera::pbr_3d().with_target(target),
            CameraBrain::default(),
            FloatingOrigin3d,
            MotionVectors3d { enabled: true },
            TemporalJitter3d {
                sample_count: TAA_SAMPLES,
                ..Default::default()
            },
            (
                TAA,
                nara::post_process3d::prelude::TemporalUpscaler {
                    scale: nara::post_process3d::prelude::RenderScalePolicy::Dynamic {
                        min: 0.5,
                        max: 1.0,
                    },
                    ..Default::default()
                },
                nara::render_wgpu::ColorGradingSettings {
                    saturation: 1.04,
                    ..Default::default()
                },
            ),
            BloomSettings {
                enabled: true,
                soft_knee: 0.0,
                mode: BloomMode::MipChain,
                threshold: 1.5,
                intensity: 0.14,
                radius: 6.0,
            },
            DayNightCycle3d {
                time_of_day_hours: preset.hour(),
                paused: !interactive,
                day_length_seconds: 240.0,
                latitude_deg: 17.5,
                day_of_year: 218.0,
                lunar_day: 14.3,
                ..Default::default()
            },
            AtmosphericSky3d {
                star_intensity: 1.5,
                milky_way_intensity: 1.4,
                cirrus_coverage: 0.30,
                ibl_update_interval_frames: 4,
                turbidity: 0.78,
                mie_scattering: 0.019,
                horizon_haze: 0.16,
                moon_intensity: 0.16,
                ground_albedo: Color::rgb(0.032, 0.16, 0.25),
                ..Default::default()
            },
            AutoExposure3d {
                max_ev: 5.7,
                adaptation_speed_up: 5.5,
                adaptation_speed_down: 4.0,
                exposure_compensation_ev: 0.12,
                low_light_bias_ev: -2.6,
                low_percentile: 0.16,
                high_percentile: 0.87,
                ..Default::default()
            },
            if cfg!(target_arch = "wasm32") {
                GtaoSettings {
                    half_resolution: RenderQualityTier::Medium.gtao_half_resolution(),
                    ..Default::default()
                }
            } else {
                GtaoSettings::default()
            },
        ))
        .id();
    Ok(camera)
}

pub(super) fn controls(
    keys: Res<ButtonInput<KeyCode>>,
    mut camera: Query<(&mut Camera, &mut DayNightCycle3d, &mut Preset)>,
    mut shots: Query<(&Shot, &mut VirtualCamera)>,
    mut waters: Query<&mut Water3d>,
) {
    let Ok((mut camera, mut cycle, mut current)) = camera.single_mut() else {
        return;
    };
    let selected = SHOTS
        .into_iter()
        .find_map(|(key, shot)| keys.just_pressed(key).then_some(shot));
    if keys.just_pressed(KeyCode::KeyT) {
        *current = current.next();
        cycle.time_of_day_hours = current.hour();
        camera.reset_history();
    }
    if let Some(selected) = selected {
        for (shot, mut camera) in &mut shots {
            camera.enabled = *shot == selected;
        }
        camera.reset_history();
    }
    if keys.just_pressed(KeyCode::Space) {
        cycle.paused = !cycle.paused;
    }
    if keys.just_pressed(KeyCode::KeyG) {
        for mut water in &mut waters {
            water.wave_model = match water.wave_model {
                WaterWaveModel::FftSpectrum(_) => Ocean::Gerstner.model(),
                WaterWaveModel::Gerstner => Ocean::Fft.model(),
            };
        }
    }
}

//! Seasonal atmosphere, responsive lighting, and the main view's post-process stack.

use nara::{prelude::*, render_wgpu::desktop::DesktopPresentation};

use crate::{
    DemoResult, ShowcaseQuality,
    cameras::ShowcaseCameraRig,
    seasons::{self, SeasonClimate, SeasonController, TimeOfDay},
    world_layout::{BRIDGE_XZ, CameraShotKind, LANTERN_ANCHORS, MILL_XZ},
};

// World-space silhouettes fan out across the northern ridge directly above the workshop skyline.
const TOWERS: [(Vec3, Vec3); 8] = [
    (Vec3::new(-40.0, 118.0, -560.0), Vec3::new(82.0, 56.0, 66.0)),
    (Vec3::new(72.0, 140.0, -580.0), Vec3::new(86.0, 74.0, 74.0)),
    (Vec3::new(165.0, 152.0, -570.0), Vec3::new(96.0, 86.0, 78.0)),
    (Vec3::new(265.0, 168.0, -585.0), Vec3::new(88.0, 96.0, 82.0)),
    (Vec3::new(360.0, 138.0, -560.0), Vec3::new(84.0, 68.0, 68.0)),
    (Vec3::new(455.0, 146.0, -575.0), Vec3::new(86.0, 72.0, 70.0)),
    (Vec3::new(540.0, 158.0, -590.0), Vec3::new(82.0, 82.0, 74.0)),
    (Vec3::new(625.0, 132.0, -570.0), Vec3::new(90.0, 60.0, 66.0)),
];
const IBL_OBSERVER: Vec3 = Vec3::new(MILL_XZ.x, 2.0, MILL_XZ.y);

#[derive(Resource)]
struct AtmosphereRig {
    sun: Entity,
    ambient: Entity,
    weather: Entity,
    towers: [Entity; TOWERS.len()],
    dirty: [Entity; 3],
    luts: [ColorGradingLut; 4],
    light_state: Vec3,
    dirty_seconds: f32,
    style: Vec2,
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Resource)]
struct LutWarmup {
    camera: Entity,
    image: Handle<RenderImage2d>,
}

#[cfg(target_arch = "wasm32")]
#[derive(Resource, Clone, Copy)]
enum LutWarmup {
    Pending,
    Staged {
        camera: Entity,
        image: Handle<RenderImage2d>,
        after_frame: u64,
        after_generation: u64,
    },
}

fn spawn_lut_warmup(
    world: &mut World,
    climate: &SeasonClimate,
) -> DemoResult<(Entity, Handle<RenderImage2d>)> {
    let image = RenderImage2d::allocate_handle()?;
    let packet = RenderImagePacket::new(
        image,
        Extent2d {
            width: 8,
            height: 8,
        },
    )?;
    let rig = world.resource::<AtmosphereRig>();
    let grade = ColorGradingSettings {
        enabled: true,
        lut: Some(rig.luts[(climate.lut_primary + 2) % rig.luts.len()].clone()),
        secondary_lut: Some(rig.luts[(climate.lut_secondary + 2) % rig.luts.len()].clone()),
        ..Default::default()
    };
    let camera = world
        .spawn((
            Camera {
                target: RenderTarget::Image(image),
                render_layers: RenderLayers::NONE,
                ..Camera::pbr_3d()
            },
            grade,
            Transform::IDENTITY,
            PlanarReflectionGuard,
        ))
        .id();
    world.resource_mut::<RenderImageTargets>().insert(packet);
    Ok((camera, image))
}

#[cfg(not(target_arch = "wasm32"))]
pub fn stage_interactive_luts(world: &mut World, climate: &SeasonClimate) -> DemoResult<()> {
    // The stock grading pass caches dual-LUT pairs by image content. Render the other pair
    // alongside the first window frame so the four LUTs are resident before the HUD is usable.
    let (camera, image) = spawn_lut_warmup(world, climate)?;
    world.insert_resource(LutWarmup { camera, image });
    Ok(())
}

#[cfg(target_arch = "wasm32")]
pub fn stage_interactive_luts(world: &mut World, _climate: &SeasonClimate) -> DemoResult<()> {
    // Defer the extra 8x8 warmup view until after the first canvas frame has presented so
    // initial WebGPU startup avoids an extra view graph and pipeline batch on Frame 1.
    world.insert_resource(LutWarmup::Pending);
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
pub fn retire_lut_warmup(world: &mut World) {
    if world.contains_resource::<LutWarmup>()
        && world.resource::<DesktopPresentation>().latest().is_some()
        && let Some(warmup) = world.remove_resource::<LutWarmup>()
    {
        world.despawn(warmup.camera);
        world
            .resource_mut::<RenderImageTargets>()
            .remove(warmup.image);
    }
}

#[cfg(target_arch = "wasm32")]
pub fn retire_lut_warmup(world: &mut World) {
    let Some(warmup) = world.get_resource::<LutWarmup>() else {
        return;
    };
    let Some(presented) = world
        .get_resource::<DesktopPresentation>()
        .and_then(DesktopPresentation::latest)
    else {
        return;
    };
    match *warmup {
        LutWarmup::Pending => {
            world.remove_resource::<LutWarmup>();
            let climate = world
                .get_resource::<crate::ShowcaseRevisions>()
                .map(|rev| rev.climate.clone())
                .unwrap_or_else(|| world.resource::<SeasonController>().climate());
            if let Ok((camera, image)) = spawn_lut_warmup(world, &climate) {
                world.insert_resource(LutWarmup::Staged {
                    camera,
                    image,
                    after_frame: presented.frame_index,
                    after_generation: presented.surface_generation,
                });
            }
        }
        LutWarmup::Staged {
            camera,
            image,
            after_frame,
            after_generation,
        } if presented.frame_index != after_frame
            || presented.surface_generation != after_generation =>
        {
            world.remove_resource::<LutWarmup>();
            world.despawn(camera);
            world.resource_mut::<RenderImageTargets>().remove(image);
        }
        LutWarmup::Staged { .. } => {}
    }
}

pub fn spawn_atmosphere_and_gi(world: &mut World, climate: &SeasonClimate) -> DemoResult<()> {
    let quality = *world.resource::<ShowcaseQuality>();
    let image = weather_tile()?;
    let sun = world
        .spawn((DirectionalLight::default(), Transform::IDENTITY))
        .id();
    let ambient = world.spawn(AmbientLight::default()).id();
    let weather = world
        .spawn((
            cloud_deck(climate, quality),
            godrays(climate, quality),
            volume_fog(climate, quality),
            CloudWeatherMap3d {
                image: Some(image.into()),
                world_origin: Vec2::new(-900.0, -1_350.0),
                world_extent: Vec2::new(1_800.0, 2_100.0),
                blend: 0.95,
            },
        ))
        .id();
    let towers = std::array::from_fn(|i| {
        let (center, radii) = TOWERS[i];
        world
            .spawn((
                tower(climate, i, radii, quality),
                Transform::from_translation(center),
            ))
            .id()
    });
    let dirty = [
        (
            Vec3::new(MILL_XZ.x, 3.0, MILL_XZ.y),
            Vec3::new(10.0, 5.0, 8.0),
        ),
        (
            Vec3::new(BRIDGE_XZ.x, 2.2, BRIDGE_XZ.y),
            Vec3::new(9.5, 4.0, 5.5),
        ),
        (LANTERN_ANCHORS[6], Vec3::new(5.0, 4.0, 5.0)),
    ]
    .map(|(center, half_extents)| {
        world
            .spawn((
                GiDirtyRegion3d {
                    shape: GiDirtyRegionShape3d::Box { half_extents },
                    min_hysteresis: 0.22,
                    ..Default::default()
                },
                Transform::from_translation(center),
            ))
            .id()
    });
    let shadow_res =
        ((2048.0 * quality.tier.shadow_resolution_scale()).round() as u32).clamp(512, 4096);
    world.insert_resource(ShadowConfig3d {
        static_cascade_cache: true,
        anchored_displacement_freeze_texels: 3.0,
        anchored_mid_cascade_interval: 2,
        cascade_resolution: shadow_res,
        shadow_distance: 140.0 * quality.tier.shadow_distance_scale(),
        cascade_overlap: 0.16,
        softness: 1.65,
        ..Default::default()
    });
    world.insert_resource(GpuDrivenConfig::for_quality_tier(quality.tier));
    world.insert_resource(AtmosphereRig {
        sun,
        ambient,
        weather,
        towers,
        dirty,
        luts: seasons::seasonal_luts(),
        light_state: light_state(climate),
        dirty_seconds: 0.25,
        style: Vec2::ONE,
    });
    Ok(())
}

pub fn install_camera_effects(world: &mut World, camera: Entity) {
    let quality = *world.resource::<ShowcaseQuality>();
    let gi_active = quality.tier.gi_enabled() && !quality.skip_gi;
    world.entity_mut(camera).insert((
        HdrSettings::agx(),
        TaaSettings {
            enabled: !quality.skip_post,
            blend_factor: 0.9,
            sharpen_strength: 0.17,
            ..Default::default()
        },
        TemporalJitter3d {
            enabled: !quality.skip_post,
            ..Default::default()
        },
        BloomSettings {
            enabled: !quality.skip_post,
            threshold: 1.25,
            soft_knee: 0.6,
            intensity: 0.105,
            radius: 0.48,
            ..Default::default()
        },
        SscsSettings {
            enabled: quality.tier.sscs_enabled() && !quality.skip_shadows,
            max_distance: 2.4,
            intensity: 0.7,
            ..Default::default()
        },
        GtaoSettings {
            enabled: true,
            radius: 1.65,
            intensity: 0.68,
            half_resolution: quality.tier.gtao_half_resolution(),
        },
        SsilSettings {
            enabled: gi_active,
            intensity: 0.24,
            radius: 2.8,
            ..Default::default()
        },
        DepthOfFieldSettings {
            enabled: false,
            max_blur_px: 13.0,
            ..Default::default()
        },
    ));
    if gi_active {
        world.entity_mut(camera).insert(DdgiVolume3d {
            near: DdgiCascade3d {
                spacing: 3.5,
                counts: UVec3::new(10, 5, 10),
            },
            far: DdgiCascade3d {
                spacing: 8.0,
                counts: UVec3::new(12, 6, 12),
            },
            hysteresis: 0.88,
            adaptive_hysteresis_strength: 0.85,
            intensity: 0.66,
            ..Default::default()
        });
    }
}

pub fn sync_atmosphere_and_gi(
    world: &mut World,
    ctrl: &SeasonController,
    climate: &SeasonClimate,
    dt: f32,
    snap: bool,
    weather_changed: bool,
    shot_changed: bool,
) {
    let state = light_state(climate);
    let target = Vec2::new(
        u8::from(ctrl.painterly_enabled) as f32,
        u8::from(ctrl.ink_enabled) as f32,
    );
    let rig = world.resource::<AtmosphereRig>();
    if !weather_changed
        && !shot_changed
        && rig.dirty_seconds == 0.0
        && rig.light_state == state
        && rig.style == target
    {
        return;
    }
    let quality = *world.resource::<ShowcaseQuality>();
    let camera = world.resource::<ShowcaseCameraRig>().camera_entity;
    world.resource_scope(|world, mut rig: Mut<AtmosphereRig>| {
        if state.distance(rig.light_state) > 0.0002 {
            rig.dirty_seconds = 0.25;
        } else {
            rig.dirty_seconds = (rig.dirty_seconds - dt).max(0.0);
        }
        rig.light_state = state;
        for entity in rig.dirty {
            if let Some(mut region) = world.get_mut::<GiDirtyRegion3d>(entity)
                && (region.enabled != (rig.dirty_seconds > 0.0)
                    || region.urgency != (rig.dirty_seconds * 4.0).min(1.0))
            {
                region.enabled = rig.dirty_seconds > 0.0;
                region.urgency = (rig.dirty_seconds * 4.0).min(1.0);
            }
        }

        let previous_style = rig.style;
        rig.style = if snap || dt == 0.0 {
            target
        } else {
            rig.style.lerp(target, 1.0 - (-dt * 18.0).exp())
        };
        if rig.style.distance_squared(target) < 1e-10 {
            rig.style = target;
        }
        if shot_changed || weather_changed {
            let ev = if ctrl.active_shot == CameraShotKind::SeasonWitness {
                0.0
            } else {
                match climate.time_of_day {
                    TimeOfDay::Noon => -0.12,
                    TimeOfDay::GoldenHour => 0.10,
                    TimeOfDay::BlueHour => 0.38,
                    TimeOfDay::Moonlight => 0.6,
                }
            };
            let mut view = world.get_mut::<Camera>(camera).expect("showcase camera");
            if view.pbr().is_some_and(|pbr| pbr.exposure != ev) {
                view.pbr_mut().unwrap().exposure = ev;
            }
        }
        if shot_changed || previous_style != rig.style {
            world.entity_mut(camera).insert((
                PainterlySettings3d {
                    enabled: !quality.skip_post && rig.style.x > 0.002,
                    strength: 0.61 * rig.style.x,
                    brush_radius: 4.0,
                    anisotropy: 0.74,
                    sharpness: 1.35,
                    highlight_protection: 0.88,
                    highlight_threshold: 1.6,
                    distance_fade_start: 320.0,
                    distance_fade_end: 1_500.0,
                },
                InkCreaseSettings3d {
                    enabled: !quality.skip_post && rig.style.y > 0.002,
                    ink_color: Color::rgb(0.095, 0.078, 0.092),
                    opacity: 0.26 * rig.style.y,
                    thickness: 1.0,
                    distance_fade_start: 15.0,
                    distance_fade_end: 110.0,
                    ..Default::default()
                },
            ));
        }
        if !weather_changed {
            return;
        }
        let [spring, summer, autumn, winter] = climate.weights;
        // The climate describes the direction of incoming light; the sky points toward its source.
        let to_light = -climate.sun_direction;
        world.entity_mut(rig.sun).insert((
            DirectionalLight {
                color: climate.sun_color,
                intensity: climate.sun_intensity,
                shadows_enabled: !quality.skip_shadows,
            },
            Transform::IDENTITY.with_looking_to(climate.sun_direction, Vec3::Y),
        ));
        world.entity_mut(rig.ambient).insert(AmbientLight {
            color: rgb(climate.sky_shadow_tint),
            intensity: 0.45 * climate.ambient_intensity,
        });
        let clouds = cloud_deck(climate, quality);
        world.entity_mut(rig.weather).insert((
            clouds,
            godrays(climate, quality),
            volume_fog(climate, quality),
        ));

        let moonlight = climate.time_of_day == TimeOfDay::Moonlight;
        let twilight = climate.time_of_day == TimeOfDay::BlueHour;
        let daylight = (0.35 + 0.18 * climate.sun_intensity).min(1.0);
        let mut ibl = CloudIblSummary3d {
            sunlit_tint: (Vec3::new(1.0, 0.98, 0.95).lerp(as_vec3(climate.sun_color), 0.47)).into(),
            shadow_tint: (climate.sky_shadow_tint * 0.68).into(),
            intensity: daylight,
            ..CloudIblSummary3d::from_clouds(clouds)
        };
        for (i, ((center, radii), entity)) in TOWERS.into_iter().zip(rig.towers).enumerate() {
            let volume = tower(climate, i, radii, quality);
            world.entity_mut(entity).insert(volume);
            // Four broad lobes cover the paired silhouettes while retaining their actual directions.
            if volume.enabled && i % 2 == 0 {
                let (next_center, next_radii) = TOWERS[i + 1];
                let next = tower(climate, i + 1, next_radii, quality);
                let pair = HeroCloudVolume3d {
                    radii: volume.radii.max(next.radii) + (next_center - center).abs() * 0.5,
                    density: (volume.density + next.density) * 0.5,
                    ..volume
                };
                let mut lobe = pair.ibl_lobe((center + next_center) * 0.5 - IBL_OBSERVER);
                let lit = Vec3::from_slice(&lobe.direction_angular_radius)
                    .dot(to_light)
                    .max(0.0);
                let tint = ibl
                    .shadow_tint
                    .to_vec3()
                    .lerp(ibl.sunlit_tint.to_vec3(), 0.52 + 0.36 * lit);
                lobe.radiance_weight = (tint * daylight).extend(lobe.radiance_weight[3]).to_array();
                ibl.hero_lobes[i / 2] = lobe;
            }
        }
        let sky = AtmosphericSky3d {
            sun_direction: if moonlight { -to_light } else { to_light },
            sun_color: if twilight {
                Color::rgb(0.44, 0.63, 1.0)
            } else {
                climate.sun_color
            },
            sun_intensity: if moonlight {
                2.0
            } else if twilight {
                2.45
            } else {
                6.4 + climate.sun_intensity * 0.56
            },
            moon_direction: if moonlight { to_light } else { -to_light },
            moon_intensity: 0.3,
            rayleigh_scattering: spring * Vec3::new(0.036, 0.098, 0.248)
                + summer * Vec3::new(0.016, 0.072, 0.265)
                + autumn * Vec3::new(0.058, 0.088, 0.195)
                + winter * Vec3::new(0.022, 0.056, 0.248),
            mie_scattering: 0.011 + 0.006 * spring + 0.018 * autumn + 0.005 * winter,
            turbidity: 0.62 + 0.20 * spring + 0.36 * autumn + 0.16 * winter,
            horizon_haze: 0.10 + 28.0 * climate.fog_density,
            ground_albedo: rgb(
                as_vec3(climate.fog_color) * if twilight || moonlight { 0.15 } else { 0.28 }
            ),
            cirrus_coverage: if quality.skip_clouds {
                0.0
            } else {
                0.02 + 0.11 * autumn
            },
            ibl_update_interval_frames: 3,
            cloud_ibl: if quality.skip_clouds {
                CloudIblSummary3d::CLEAR
            } else {
                ibl
            },
            ..AtmosphericSky3d::CLEAR
        };
        let mut entity = world.entity_mut(camera);
        entity.insert((
            sky,
            EnvironmentSettings3d {
                intensity: 0.85 + climate.ambient_intensity * 0.24,
                ..Default::default()
            },
            ColorGradingSettings {
                enabled: !quality.skip_post,
                saturation: 1.045,
                lut: Some(rig.luts[climate.lut_primary].clone()),
                secondary_lut: Some(rig.luts[climate.lut_secondary].clone()),
                lut_blend: climate.lut_blend,
                ..Default::default()
            },
        ));
        if quality.skip_froxel_fog && !quality.skip_fog {
            entity.insert(Fog3d {
                mode: FogMode3d::ExponentialSquared {
                    density: climate.fog_density,
                },
                color: climate.fog_color,
                base_height: 16.0,
                height_falloff: 0.021,
                sun_scattering: rgb(as_vec3(climate.sun_color) * (climate.sun_intensity * 0.023)),
            });
        } else {
            entity.remove::<Fog3d>();
        }
    });
}

fn light_state(climate: &SeasonClimate) -> Vec3 {
    Vec3::new(
        climate.season_t,
        climate.lantern_intensity,
        climate.surface_targets.snow,
    )
}

fn rgb(v: Vec3) -> Color {
    Color::rgb(v.x, v.y, v.z)
}

fn as_vec3(color: Color) -> Vec3 {
    LinearRgb::from(color).to_vec3()
}

fn tower(
    climate: &SeasonClimate,
    index: usize,
    radii: Vec3,
    quality: ShowcaseQuality,
) -> HeroCloudVolume3d {
    let [spring, summer, autumn, winter] = climate.weights;
    HeroCloudVolume3d {
        enabled: !quality.skip_clouds && !quality.skip_hero_clouds,
        radii: radii * Vec3::new(1.0 + 0.10 * summer, climate.hero_cloud_scale, 1.0),
        density: 1.00 * spring + 1.60 * summer + 0.67 * autumn + 1.26 * winter,
        billow_strength: 0.69 + 0.16 * summer - 0.18 * autumn,
        anvil_flatten: 0.21 + 0.29 * summer + 0.05 * (index % 3) as f32,
        silver_lining_boost: 0.62 + 0.33 * summer + 0.25 * autumn,
        ..Default::default()
    }
}

fn cloud_deck(climate: &SeasonClimate, quality: ShowcaseQuality) -> VolumetricClouds3d {
    let twilight_lift = match climate.time_of_day {
        TimeOfDay::Noon => Vec3::new(1.75, 1.82, 1.95),
        TimeOfDay::GoldenHour => Vec3::new(1.95, 1.38, 1.08),
        TimeOfDay::BlueHour => Vec3::new(1.05, 1.18, 1.68),
        TimeOfDay::Moonlight => Vec3::new(0.52, 0.68, 1.08),
    };
    let step_scale = quality.tier.cloud_step_scale();
    let res_scale = (0.5 * quality.tier.cloud_resolution_scale()).clamp(0.25, 1.0);
    VolumetricClouds3d {
        enabled: !quality.skip_clouds,
        base_altitude: 148.0,
        layer_thickness: 84.0,
        coverage: climate.cloud_coverage * 0.42,
        density: if quality.skip_cloud_deck { 0.0 } else { 0.022 },
        cloud_scale: 0.0085,
        weather_contrast: 1.48,
        anvil_bias: 0.32 + 0.28 * climate.weights[1],
        detail_erosion: 0.38,
        temporal_blend: 0.72,
        ray_steps: (36.0 * step_scale).round().clamp(16.0, 56.0) as u32,
        light_steps: (4.0 * step_scale).round().clamp(2.0, 8.0) as u32,
        shadow_extent: 1_200.0,
        shadow_strength: if quality.skip_shadows { 0.0 } else { 0.34 },
        ambient_tint: rgb(twilight_lift.lerp(climate.sky_shadow_tint * 2.3, 0.22)),
        resolution_scale: res_scale,
        ..Default::default()
    }
}

fn godrays(climate: &SeasonClimate, quality: ShowcaseQuality) -> VolumetricGodrays3d {
    let preset = VolumetricGodrays3d::default().with_quality_tier(quality.tier);
    VolumetricGodrays3d {
        enabled: preset.enabled && !quality.skip_fog && !quality.skip_godrays,
        intensity: 0.22,
        density: climate.fog_density * 3.6,
        dust_strength: 0.24,
        tint: climate.fog_color,
        ..preset
    }
}

fn volume_fog(climate: &SeasonClimate, quality: ShowcaseQuality) -> VolumetricFog3d {
    let tint = LinearRgb::from(climate.fog_color);
    let fog_scale = quality.tier.fog_grid_scale();
    let grid = [
        ((96.0 * fog_scale).round() as u32).clamp(32, 160),
        ((54.0 * fog_scale).round() as u32).clamp(18, 90),
        ((48.0 * fog_scale).round() as u32).clamp(16, 80),
    ];
    VolumetricFog3d {
        enabled: !quality.skip_fog && !quality.skip_froxel_fog,
        base_density: 0.65 * climate.fog_density,
        base_height: 5.0,
        height_falloff: 0.064,
        albedo: tint,
        ambient_inscatter: tint * (0.07 + climate.ambient_intensity * 0.055),
        anisotropy: 0.41,
        max_distance: 240.0,
        temporal_blend: 0.74,
        grid_dimensions: FogGridDimensions(grid),
        sky_coupling: 0.21,
        aerial_perspective: AerialPerspectiveSettings3d {
            enabled: true,
            horizon_blend_start: 0.0,
            horizon_blend_end: 0.14,
            horizon_blend_strength: 0.82,
            ..Default::default()
        },
        ..Default::default()
    }
}

fn weather_tile() -> DemoResult<ImageAsset> {
    const SIDE: u32 = 128;
    let mut pixels = Vec::with_capacity((SIDE * SIDE * 4) as usize);
    for y in 0..SIDE {
        for x in 0..SIDE {
            let x = x as f32 / SIDE as f32;
            let y = y as f32 / SIDE as f32;
            let dx = x * std::f32::consts::TAU;
            let billows = 0.5
                + 0.22 * (dx * 5.0 + y * 15.0).sin()
                + 0.16 * (dx * 9.0 - y * 21.0).cos()
                + 0.12 * (dx * 16.0 + y * 49.0).sin();
            let ridge = (-((y - 0.414 - 0.029 * (dx * 2.0).sin()) / 0.076).powi(2)).exp();
            let coverage = ridge * (0.52 + 0.46 * billows);
            pixels.extend(
                [
                    coverage,
                    0.41 + 0.34 * billows,
                    0.38 + 0.47 * ridge,
                    0.025 * ridge,
                ]
                .map(|channel| (channel * 255.0).round() as u8),
            );
        }
    }
    Ok(ImageAsset::new(
        ImageExtent::new(SIDE, SIDE),
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        pixels,
    )?)
}

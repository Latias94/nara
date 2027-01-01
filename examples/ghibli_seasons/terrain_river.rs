//! Shared height samples drive the visible clipmap, grass masks and GPU contact field.
use crate::{
    DemoResult,
    materials::ground_layer,
    seasons::{SeasonClimate, SeasonController},
    world_layout::*,
};
use nara::prelude::*;

#[derive(Resource)]
pub struct ValleyHydrologyRig {
    pub(crate) terrain: Entity,
    pond: Option<Entity>,
}

fn path_distance(p: Vec2) -> f32 {
    let bend = BRIDGE_XZ.y - 0.42 * (p.x - 1.0).max(0.0) + 0.65 * (p.x * 0.4).sin();
    (p.y - bend)
        .abs()
        .min((p - MILL_XZ - Vec2::Y * 5.8).length() - 3.5)
        .min(p.distance(DRYING_SHED_XZ) - 4.5)
}

fn mask(x: f32, z: f32) -> [u8; 4] {
    let p = Vec2::new(x, z);
    let bank = (x - river_center_x(z)).abs() - river_half_width(z);
    let clear = bank > 0.1
        && path_distance(p) > 1.8
        && p.distance(MILL_XZ) > 8.7
        && p.distance(DRYING_SHED_XZ) > 6.0;
    if !clear {
        return [0, 0, 0, 255];
    }
    let reed = 1.0 - smoothstep(0.1, 3.2, bank);
    let bloom = smoothstep(0.38, 1.0, (x * 0.55).cos() * (z * 0.83).sin());
    [
        (145.0 * (1.0 - reed)) as u8,
        (95.0 * bloom) as u8,
        (180.0 * reed) as u8,
        15,
    ]
}

fn splat(x: f32, z: f32) -> TerrainSplatTexel3d {
    let h = terrain_height(x, z);
    let slope = 1.0 - terrain_normal(x, z).y;
    let bank = (x - river_center_x(z)).abs() - river_half_width(z);
    let path = (1.0 - smoothstep(1.4, 5.8, path_distance(Vec2::new(x, z))))
        * (1.0 - smoothstep(22.0, 39.0, x.abs()));
    let forest = smoothstep(7.0, 54.0, h);
    let gravel = 1.0 - smoothstep(-2.0, 0.6, bank);
    let humus = 0.15 + 0.14 * (x * 0.16 + z * 0.12).sin();
    let mut layers = [
        (0, 1.0 - forest),
        (1, 1.0 - smoothstep(0.0, 5.0, bank)),
        (2, gravel * 5.0),
        (3, 3.3 * path),
        (4, smoothstep(0.11, 0.46, slope) * 1.6),
        (5, forest),
        (6, humus * (0.3 + forest)),
        (7, 2.3 * smoothstep(122.0, 228.0, h)),
    ];
    layers.sort_unstable_by(|a, b| b.1.total_cmp(&a.1));
    let scale = 255.0 / layers[0].1;
    TerrainSplatTexel3d {
        indices: std::array::from_fn(|i| layers[i].0),
        weights: std::array::from_fn(|i| (scale * layers[i].1).round() as u8),
    }
}

fn valley(tier: RenderQualityTier) -> DemoResult<Terrain3d> {
    // 1.5 m cells keep the wheel pool and far ridges on the same continuous clipmap.
    const N: usize = 801;
    let coord = |i: usize| VALLEY_SIZE_M * (i as f32 / (N - 1) as f32 - 0.5);
    let masks: Vec<_> = (0..N * N)
        .map(|i| mask(coord(i % N), coord(i / N)))
        .collect();
    let field = Heightfield3dAsset::from_fn(N, N, Vec2::splat(VALLEY_SIZE_M), 1.0, terrain_height)?
        .with_splat_weights(masks)?;
    // Spend more of the indexed grid's texel budget across the channel.
    let (nx, nz) = (253, 129);
    let coord = |i: u32, n: u32| VALLEY_SIZE_M * (i as f32 / (n - 1) as f32 - 0.5);
    let grid = TerrainMaterialSplat3d::try_new(
        nx,
        nz,
        (0..nx * nz).map(|i| splat(coord(i % nx, nx), coord(i / nx, nz))),
    )?;
    let set = TerrainMaterialSet3d {
        layers: (0..8).map(ground_layer).collect::<DemoResult<_>>()?,
        height_blend_sharpness: 3.4,
        splat: Some(grid),
    };
    set.validate()?;
    let mut terrain = Terrain3d::new(field).with_material_set(set);
    terrain.settings.slope_layer = Some(4);
    terrain.settings.slope_start = 0.32;
    terrain.settings.slope_end = 0.61;
    terrain.settings.steep_triplanar_start = 0.26;
    terrain.settings.steep_triplanar_end = 0.56;
    terrain.settings.macro_uv_scale = 0.008;
    terrain.settings.macro_blend_strength = 0.22;
    terrain.settings.far_shadow_steps = 16;
    terrain.settings.far_shadow_max_distance = 600.0;
    terrain.settings.lod_rings = 5;
    terrain.settings.ring_grid_resolution = tier.terrain_ring_resolution();
    terrain.settings.skirt_depth = 0.0;
    Ok(terrain)
}

fn vista_height(x: f32, z: f32) -> f32 {
    let rim = x.abs().max(z.abs()) - VALLEY_SIZE_M * 0.5;
    let base = terrain_height(x, z);
    if rim <= 0.0 {
        // Tuck the overlap under the valley, meeting it exactly at the perimeter.
        return base - 12.0 * smoothstep(0.0, 30.0, -rim);
    }

    // Offset the two crests independently so distant summits show through the nearer passes.
    let radius = x.hypot(z);
    let ridge = |center: f32, width: f32| (-((radius - center) / width).powi(2)).exp();
    let near = ridge(970.0 + 85.0 * (0.008 * x + 0.005 * z).sin(), 175.0);
    let far = ridge(1_460.0 + 110.0 * (0.006 * x - 0.009 * z).cos(), 235.0);
    let foothills = 167.0 + 64.0 * (0.014 * x - 0.007 * z).sin();
    // Frame a high summit in the gap between the cherry and the mill's cedar stand.
    let peaks = 355.0 - 115.0 * (0.009 * x + 0.012 * z).cos();
    let folds =
        1.0 - 0.28 * (0.023 * x - 0.017 * z).sin().abs() + 0.11 * (0.035 * x + 0.026 * z).cos();
    let fade = smoothstep(0.0, 230.0, rim) * (1.0 - smoothstep(1_600.0, 1_800.0, radius));
    base + fade * folds * (near * foothills + far * peaks)
}

fn mountain_vista(valley: &Terrain3d) -> DemoResult<Terrain3d> {
    // 30 m cells put all four valley edges on grid lines in the finest ring.
    const N: usize = 121;
    let size = Vec2::splat(VALLEY_SIZE_M * 3.0);
    let field = Heightfield3dAsset::from_fn(N, N, size, 1.0, vista_height)?;
    let weights: Vec<_> = field
        .heights()
        .iter()
        .map(|&h| {
            let forest = (255.0 * (1.0 - smoothstep(95.0, 215.0, h))) as u8;
            let snow = (255.0 * smoothstep(265.0, 375.0, h)) as u8;
            [forest, 255 - forest - snow, snow, 0]
        })
        .collect();
    let mut vista = Terrain3d::new(field.with_splat_weights(weights)?);
    let settings = &mut vista.settings;
    // Share the valley's forest, stone and snow textures. Steep faces expose bare rock.
    settings.layers = [5, 4, 7].map(|i| valley.settings.layers[i].clone()).into();
    settings.slope_layer = Some(1);
    settings.is_vista = true;
    let inset = f64::from(VALLEY_SIZE_M * 0.5 - 12.0);
    settings.vista_cutout_rect = Some(WorldRectXz3d {
        min_x: -inset,
        max_x: inset,
        min_z: -inset,
        max_z: inset,
    });
    settings.lod_rings = 4;
    settings.ring_grid_resolution = 64;
    settings.cast_shadows = false;
    settings.far_shadow_steps = 12;
    settings.far_shadow_max_distance = 1_500.0;
    settings.validate()?;
    Ok(vista)
}

fn river() -> River3d {
    River3d {
        render_layers: RenderLayers::DEFAULT,
        hydrology_only: false,
        points: (-32..=32)
            .map(|i| {
                let z = i as f32 * 5.0;
                RiverControlPoint3d {
                    position: Vec3::new(river_center_x(z), river_water_y(z), z),
                    half_width: river_half_width(z),
                    bed_depth: river_depth_m(z),
                    flow_speed: river_flow_speed(z),
                    rapids: 0.04 + 0.72 * smoothstep(-28.0, -70.0, z),
                    shoreline_ice_bias: 0.97,
                    tint: Color::rgb(0.09, 0.42, 0.39),
                    clarity: 0.91,
                }
            })
            .collect(),
    }
}

fn tune(water: &mut Water3d, c: &SeasonClimate) {
    let ice = c.surface_targets.frost;
    water.shallow_color = c.water_shallow;
    water.deep_color = c.water_deep;
    water.wave_speed = 0.68 - 0.38 * ice;
    water.foam_depth = 0.13 - 0.07 * ice;
    water.roughness = 0.095 + 0.10 * ice;
    water.refraction_strength = 0.011 - 0.007 * ice;
    water.wave_model = WaterWaveModel::FftSpectrum(OceanSpectrumConfig {
        resolution: 64,
        patch_size: 14.0,
        wind_direction: Vec2::Y,
        wind_speed: 2.6,
        amplitude_scale: 0.12,
        choppiness: 0.27,
        foam_strength: 0.23 * (1.0 - ice),
        caustic_strength: c.caustic_strength,
        ..Default::default()
    });
}

pub fn spawn_terrain_and_river(
    world: &mut World,
    reflection_rig: Option<&mut WaterPlanarReflectionRig3d>,
    climate: &SeasonClimate,
) -> DemoResult<()> {
    let quality = *world.resource::<crate::ShowcaseQuality>();
    let land = valley(quality.tier)?;
    let vista = mountain_vista(&land)?;
    let terrain = world.spawn(land).id();
    world.spawn(vista);
    let ribbon = river();
    // Seed queries before the first fixed tick. World3dSimulationPlugin subsequently owns
    // field rebuilds, WaterPhase3d advection and flow attenuation from temperature and frost.
    world.init_resource::<HydrologyField3d>();
    world
        .resource_mut::<HydrologyField3d>()
        .rebuild([&ribbon], [], climate.to_environment_frame());
    let mut water = Water3d {
        size: Vec2::new(15.2, 70.8),
        subdivisions: 128,
        absorption: Vec3::new(0.51, 0.19, 0.135),
        ssr_strength: 0.12,
        fresnel_f0: 0.046,
        use_world_wind: false,
        ..Default::default()
    };
    tune(&mut water, climate);
    let binding = reflection_rig.map(|rig| {
        rig.reflection_layer_exclude = crate::MEADOW_LAYER;
        rig.bind_water(&mut water)
    });
    // Keep the middle reach active in both CPU and GPU hydrology fields (`hydrology_only: true`)
    // while letting the planar-reflected millpond sheet render its calm water surface cleanly.
    let head = ribbon.points.partition_point(|p| p.position.z < -30.0);
    let tail = ribbon.points.partition_point(|p| p.position.z < 40.0);
    for (points, hydrology_only) in [
        (&ribbon.points[..=head], false),
        (&ribbon.points[head..=tail], true),
        (&ribbon.points[tail..], false),
    ] {
        world.spawn(River3d {
            points: points.to_vec(),
            render_layers: ribbon.render_layers,
            hydrology_only: hydrology_only || quality.skip_water,
        });
    }
    let pond = (!quality.skip_water).then(|| {
        let mut pond_entity = world.spawn((
            water,
            Transform::from_xyz(river_center_x(5.0), BASIN_WATER_Y, 5.0)
                .with_rotation(Quat::from_rotation_y(-0.054)),
        ));
        if let Some(binding) = binding {
            pond_entity.insert(binding);
        }
        pond_entity.id()
    });
    let field = SurfaceAccumulation3d {
        cascade_extents_m: [48.0, 116.0, 240.0],
        resolution: 256,
        accumulation_seconds: Vec4::new(0.24, 0.22, 0.26, 0.22),
        melt_dry_seconds: Vec4::splat(0.28),
        litter_color: LinearRgb::new(0.57, 0.245, 0.048),
        ..Default::default()
    };
    field.validate()?;
    world.spawn((field, Transform::IDENTITY));
    for (p, y, half) in [
        (MILL_XZ, 6.9, Vec3::new(6.2, 0.3, 5.3)),
        (BRIDGE_XZ, 1.74, Vec3::new(5.3, 0.24, 1.56)),
        (DRYING_SHED_XZ, 4.92, Vec3::new(4.55, 0.22, 2.65)),
    ] {
        world.spawn((
            SurfaceAccumulationShelter3d {
                half_extents: half,
                feather: 0.36,
                wind_drift_bleed: 0.045,
                ..Default::default()
            },
            Transform::from_xyz(p.x, y, p.y),
        ));
    }
    world.insert_resource(ValleyHydrologyRig { terrain, pond });
    Ok(())
}

pub fn sync_terrain_and_river(
    world: &mut World,
    _ctrl: &SeasonController,
    climate: &SeasonClimate,
) {
    let pond = world.resource::<ValleyHydrologyRig>().pond;
    if let Some(pond) = pond
        && let Some(mut water) = world.get_mut::<Water3d>(pond)
    {
        let mut next = *water;
        tune(&mut next, climate);
        if *water != next {
            *water = next;
        }
    }
}

#[test]
fn winter_freezes_banks_before_midstream() {
    use crate::seasons::TimeOfDay;
    let c = SeasonController::at(3.0, TimeOfDay::Noon).climate();
    let mut field = HydrologyField3d::default();
    field.rebuild([&river()], [], c.to_environment_frame());
    let sample = |offset| {
        field
            .sample_river([f64::from(river_center_x(0.0) + offset), 0.0, 0.0])
            .unwrap()
    };
    assert_eq!(sample(0.0).ice_thickness, 0.0);
    assert!(sample(0.94 * river_half_width(0.0)).ice_thickness > 0.0);
}

use nara_core::Color;
use nara_render_data::{
    AtmosphereSettings, DofVolumeSettings, FogVolumeSettings, GodrayVolumeSettings, TiltShiftHook,
    VolumeDiagnostics,
};
use nara_render_data_3d::{
    DepthOfFieldSettings, ResolvedAtmosphere, ResolvedFog, ResolvedFogMode, VolumetricGodrays3d,
    blend_atmosphere,
};

#[test]
fn volume_arithmetic_preserves_live_baselines_and_lens() {
    let mut stats = VolumeDiagnostics::default();
    let region = AtmosphereSettings {
        fog: Some(Default::default()),
        godrays: Some(Default::default()),
        dof: Some(Default::default()),
        tilt_shift: Some(Default::default()),
        ..Default::default()
    };
    assert!(region.validate_schema().is_ok());
    let half = blend_atmosphere(&Default::default(), &[(0.5, &region)], false, &mut stats);
    assert_eq!(half.fog.unwrap().settings.density, 0.01);
    assert_eq!(half.godrays.unwrap().intensity, 0.21);
    assert_eq!(half.dof.unwrap().max_blur_px, 8.);
    let base = ResolvedAtmosphere {
        fog: Some(ResolvedFog {
            mode: ResolvedFogMode::Linear {
                start: 2.,
                end: 12.,
            },
            settings: FogVolumeSettings {
                density: 0.4,
                ..Default::default()
            },
        }),
        godrays: Some(VolumetricGodrays3d {
            enabled: false,
            ..Default::default()
        }),
        dof: Some(DepthOfFieldSettings {
            focus_distance: 12.,
            max_blur_px: 4.,
            ..Default::default()
        }),
        tilt_shift: None,
        tilt_shift_weight: 0.0,
    };
    let resolved = blend_atmosphere(&base, &[(0.5, &region)], true, &mut stats);
    assert_eq!(resolved.fog, base.fog);
    assert_eq!(stats.fog_mode_mismatches, 1);
    assert_eq!(resolved.godrays, base.godrays);
    assert_eq!(resolved.dof.unwrap().focus_distance, 12.);
    assert_eq!(resolved.dof.unwrap().max_blur_px, 10.);
    assert_eq!(blend_atmosphere(&base, &[], false, &mut stats), base);
    let invalid = AtmosphereSettings {
        fog: Some(FogVolumeSettings {
            color: Color::rgb(-1., 0., 0.),
            ..Default::default()
        }),
        ..region
    };
    assert!(invalid.validate_schema().is_err());
}

#[test]
fn invalid_atmosphere_groups_leave_residual_for_valid_channels() {
    let bad = AtmosphereSettings {
        fog: Some(FogVolumeSettings {
            density: f32::NAN,
            ..Default::default()
        }),
        godrays: Some(GodrayVolumeSettings {
            anisotropy: 1.,
            ..Default::default()
        }),
        dof: Some(DofVolumeSettings {
            focus_distance: -1.,
            ..Default::default()
        }),
        tilt_shift: Some(TiltShiftHook {
            feather: 1.2,
            ..Default::default()
        }),
        ..Default::default()
    };
    let valid = AtmosphereSettings {
        fog: Some(Default::default()),
        godrays: Some(Default::default()),
        dof: Some(Default::default()),
        tilt_shift: Some(Default::default()),
        ..Default::default()
    };
    let blend = |inputs: &[(f32, &AtmosphereSettings)]| {
        blend_atmosphere(&Default::default(), inputs, false, &mut Default::default())
    };
    assert_eq!(blend(&[(1., &bad), (0.5, &valid)]), blend(&[(0.5, &valid)]));
    let mixed = AtmosphereSettings {
        fog: valid.fog,
        ..bad
    };
    assert_eq!(blend(&[(1., &mixed)]).fog, blend(&[(1., &valid)]).fog);
}

#[cfg(feature = "runtime")]
#[test]
fn install_atmosphere_3d_freezes_and_commits_resolved_atmosphere_with_grading() {
    use nara_app::CoreStage;
    use nara_core::Vec3;
    use nara_ecs::{IntoScheduleConfigs, ResMut};
    use nara_render_data::{
        AtmosphereSet, ColorGradingSettings, ViewVolumeWeights, VolumeObserver, VolumeWeight,
    };
    use nara_render_data_3d::install_atmosphere_3d;
    use nara_render_frame::{
        RenderViewId,
        view_values::{MergedCameraViews, OverrideSnapshot, ViewOverrides},
    };

    let mut app = nara_app::App::new();
    install_atmosphere_3d(&mut app).unwrap();
    install_atmosphere_3d(&mut app).unwrap();
    let id = RenderViewId::try_acquire().unwrap();
    let expected = ResolvedAtmosphere {
        dof: Some(DepthOfFieldSettings {
            enabled: true,
            focus_distance: 8.0,
            max_blur_px: 6.0,
            ..Default::default()
        }),
        ..Default::default()
    };
    let expected_insert = expected.clone();
    app.add_systems(
        CoreStage::Extract,
        (move |mut pbr: ResMut<ViewOverrides<ResolvedAtmosphere>>| {
            pbr.insert(id, expected_insert.clone());
        })
        .in_set(AtmosphereSet::Pbr),
    )
    .unwrap();

    let world = app.world_mut().unwrap();
    let camera = world
        .spawn(ColorGradingSettings {
            exposure: 2.0,
            ..Default::default()
        })
        .id();
    let volume = world
        .spawn(AtmosphereSettings {
            exposure: Some(6.0),
            ..Default::default()
        })
        .id();
    world.insert_resource(MergedCameraViews {
        generation: 1,
        cameras: vec![(id, camera)],
    });
    let mut weights = world.resource_mut::<ViewVolumeWeights>();
    weights.begin(1);
    weights.insert(
        id,
        VolumeObserver::Eye {
            position: Vec3::ZERO,
            exempt: false,
        },
        vec![VolumeWeight {
            entity: volume,
            priority: 0,
            weight: 0.5,
        }],
    );

    app.update().unwrap();
    let world = app.world_mut().unwrap();
    let snapshot = world.resource::<OverrideSnapshot>().clone();
    assert_eq!(
        snapshot.get::<ColorGradingSettings>(id).unwrap().exposure,
        4.0
    );
    assert_eq!(snapshot.get::<ResolvedAtmosphere>(id), Some(&expected));
    assert!(
        world
            .resource::<ViewOverrides<ResolvedAtmosphere>>()
            .get(id)
            .is_none()
    );
    snapshot.finish(world, true);
    assert_eq!(
        world
            .resource::<ViewOverrides<ResolvedAtmosphere>>()
            .get_at(1, id),
        Some(&expected)
    );
    assert_eq!(
        world
            .resource::<ViewOverrides<ColorGradingSettings>>()
            .get_at(1, id)
            .unwrap()
            .exposure,
        4.0
    );
}

use nara_core::{Color, Mat4, Vec2, Vec3, ViewportRect};
use nara_ecs::World;
use nara_render_data::*;
use nara_render_frame::RenderViewId;
use nara_scene::{
    components::CameraSource,
    spatial::{GlobalTransform, Transform},
};
#[test]
fn defaults_validation_and_geometry() {
    assert_eq!(
        Camera::default(),
        Camera::from_source(&CameraSource::default(), None).unwrap()
    );
    assert_eq!(
        Camera::pbr_3d(),
        Camera::from_source(&CameraSource::pbr_3d(), None).unwrap()
    );
    assert!(
        Camera::default()
            .try_with_projection(CameraProjection::default())
            .is_err()
    );
    let viewport = ViewportRect::new(0, 0, 320, 180).unwrap();
    let flat = Camera::pixel_art(Default::default()).unwrap();
    let pose = GlobalTransform::from_transform(Transform::from_xyz(2., 3., 7.));
    assert_eq!(
        flat.screen_to_world(Vec2::new(160., 90.), &pose, viewport),
        Some(Vec2::new(2., 3.))
    );
    assert!(flat.mapping_3d(Mat4::IDENTITY, viewport).is_none());
    let pbr = Camera::pbr_3d()
        .try_with_projection(flat.projection)
        .unwrap();
    assert!(pbr.mapping_2d(&pose, viewport).is_none());
    assert!(pbr.mapping_3d(Mat4::ZERO, viewport).is_none());
    assert!(pbr.mapping_3d(Mat4::IDENTITY, viewport).is_some());
    let mut pipelines = CameraPipelines::default();
    pipelines.register(flat.kind());
    assert!(pipelines.require(pbr.kind()).is_err());
}
fn lut(v: u8) -> ColorGradingLut {
    ColorGradingLut::try_new(2, [[v, 0, 0, 255]; 8]).unwrap()
}
#[test]
fn grading_identity_dual_top_two_and_unavailable() {
    let mut stats = VolumeDiagnostics::default();
    let a = lut(1);
    let b = lut(2);
    let c = lut(3);
    let region = AtmosphereSettings {
        lut: Some(b.clone()),
        exposure: Some(10.),
        ..Default::default()
    };
    let inputs = [(0.25, &region)];
    let base = ColorGradingSettings::default();
    let id = blend_color_grading(&base, &inputs, |_| true, &mut stats);
    assert!(id.lut_identity_mix);
    assert_eq!(id.lut, Some(b.clone()));
    assert_eq!(id.lut_blend, 0.25);
    let one = ColorGradingSettings {
        lut: Some(a.clone()),
        ..base.clone()
    };
    let pair = blend_color_grading(&one, &inputs, |_| true, &mut stats);
    assert_eq!(
        (
            pair.lut,
            pair.secondary_lut,
            pair.lut_blend,
            pair.lut_identity_mix
        ),
        (Some(a.clone()), Some(b.clone()), 0.25, false)
    );
    let dual = ColorGradingSettings::with_lut_blend(a.clone(), c, 0.5);
    assert_eq!(blend_color_grading(&dual, &[], |_| true, &mut stats), dual);
    let top = blend_color_grading(&dual, &[(0.5, &region)], |_| true, &mut stats);
    assert_eq!(top.lut, Some(b.clone()));
    assert_eq!(top.secondary_lut, Some(a));
    assert_eq!(top.lut_blend, 1. / 3.);
    assert_eq!(stats.lut_truncations, 1);
    let pending = blend_color_grading(&dual, &inputs, |v| v != &b, &mut stats);
    assert_eq!(pending.exposure, 2.5);
    assert_eq!(pending.lut, dual.lut);
    assert_eq!(stats.unavailable_luts, 1);
    let off = ColorGradingSettings {
        enabled: false,
        ..dual
    };
    assert_eq!(
        blend_color_grading(&off, &inputs, |_| true, &mut stats),
        off
    );
}
#[test]
fn volume_arithmetic_preserves_live_baselines_and_lens() {
    assert_eq!(blend_volume_scalar(2., [(0.5, 10.), (0.5, 4.)]), 6.5);
    assert_eq!(blend_volume_scalar(2., [(0.5, 4.), (0.5, 10.)]), 5.);
    assert_eq!(blend_volume_scalar(-0., []).to_bits(), (-0.0f32).to_bits());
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
fn inheritance_is_single_hop_and_generation_local() {
    let mut w = ViewVolumeWeights::default();
    let mut world = World::new();
    let e = world.spawn_empty().id();
    let eye = RenderViewId::try_acquire().unwrap();
    let mirror = eye.subview(1);
    w.begin(2);
    w.insert(
        eye,
        VolumeObserver::Eye {
            position: Vec3::ZERO,
            exempt: false,
        },
        vec![VolumeWeight {
            entity: e,
            priority: 1,
            weight: 0.5,
        }],
    );
    w.insert(mirror, VolumeObserver::Inherit(eye), vec![]);
    w.insert(eye.subview(2), VolumeObserver::Inherit(mirror), vec![]);
    assert_eq!(w.get(mirror).len(), 1);
    assert!(w.get(eye.subview(2)).is_empty());
    w.begin(3);
    assert!(w.get(eye).is_empty());
}
#[cfg(feature = "runtime")]
#[test]
fn repeated_hydration_preserves_manual_edits_and_releases_ownership() {
    use nara_app::App;
    use nara_render_frame::CameraViewIdentity;
    let mut app = App::new();
    install_camera_sources(&mut app).unwrap();
    install_camera_sources(&mut app).unwrap();
    let world = app.world_mut().unwrap();
    let source = CameraSource {
        orthographic_height: Some(120.),
        ..Default::default()
    };
    let entity = world.spawn((source, RenderLayers::layer(4))).id();
    app.update_with_delta(std::time::Duration::ZERO).unwrap();
    let world = app.world_mut().unwrap();
    let camera = *world.get::<Camera>(entity).unwrap();
    assert_eq!(camera.render_layers, RenderLayers::layer(4));
    let target = RenderTarget::Window(nara_core::WindowId::new(8));
    {
        let mut c = world.get_mut::<Camera>(entity).unwrap();
        c.target = target;
        if let CameraProjection::Orthographic { height, .. } = &mut c.projection {
            *height = 75.;
        }
        c.enabled = false;
    }
    world.entity_mut(entity).insert(CameraSource {
        enabled: false,
        orthographic_height: Some(75.),
        ..source
    });
    app.update().unwrap();
    let world = app.world_mut().unwrap();
    world.entity_mut(entity).insert(CameraSource {
        order: -4,
        orthographic_height: Some(180.),
        clear_color: Some(Color::WHITE),
        ..source
    });
    app.update_with_delta(std::time::Duration::ZERO).unwrap();
    let world = app.world_mut().unwrap();
    let c = world.get::<Camera>(entity).unwrap();
    assert_eq!(
        (c.enabled, c.target, c.order, c.clear_color),
        (false, target, -4, Some(Color::WHITE))
    );
    assert!(matches!(
        c.projection,
        CameraProjection::Orthographic { height: 75., .. }
    ));
    app.update_with_delta(std::time::Duration::ZERO).unwrap();
    let world = app.world_mut().unwrap();
    let id = CameraViewIdentity::<Camera>::acquire(world.get_mut(entity).unwrap()).unwrap();
    world
        .entity_mut(entity)
        .remove::<Camera>()
        .insert(camera)
        .remove::<CameraSource>();
    app.update_with_delta(std::time::Duration::ZERO).unwrap();
    let world = app.world_mut().unwrap();
    assert!(world.get::<Camera>(entity).is_some());
    assert_ne!(
        CameraViewIdentity::<Camera>::acquire(world.get_mut(entity).unwrap()),
        Some(id)
    );
    let owned = world.spawn(CameraSource::pbr_3d()).id();
    app.update_with_delta(std::time::Duration::ZERO).unwrap();
    let world = app.world_mut().unwrap();
    world.entity_mut(owned).remove::<CameraSource>();
    app.update_with_delta(std::time::Duration::ZERO).unwrap();
    let world = app.world_mut().unwrap();
    assert!(world.get::<Camera>(owned).is_none());
}

#[cfg(feature = "runtime")]
#[test]
fn equal_replacement_releases_camera_and_pipeline_conflicts_are_atomic() {
    let mut app = nara_app::App::new();
    install_camera_sources(&mut app).unwrap();
    let e = app.world_mut().unwrap().spawn(CameraSource::default()).id();
    app.update().unwrap();
    let world = app.world_mut().unwrap();
    let replacement = *world.get::<Camera>(e).unwrap();
    world
        .entity_mut(e)
        .insert(replacement)
        .remove::<CameraSource>();
    app.update().unwrap();
    assert_eq!(app.world().get::<Camera>(e), Some(&replacement));
    app.world_mut()
        .unwrap()
        .entity_mut(e)
        .insert(CameraSource::default());
    app.update().unwrap();
    let world = app.world_mut().unwrap();
    world
        .get_mut::<Camera>(e)
        .unwrap()
        .flat_mut()
        .unwrap()
        .parallax = false;
    let before = *world.get::<Camera>(e).unwrap();
    world.entity_mut(e).insert(CameraSource {
        order: -4,
        enabled: false,
        ..CameraSource::pbr_3d()
    });
    app.update().unwrap();
    assert_eq!(app.world().get::<Camera>(e), Some(&before));
    assert!(before.is_active(app.world().get::<CameraBinding>(e), None, false));
    assert_eq!(
        app.world().resource::<CameraDiagnostics>().0.get(&e),
        Some(&CameraError::Conflict(e))
    );
    app.world_mut()
        .unwrap()
        .entity_mut(e)
        .insert(CameraSource::default());
    app.update().unwrap();
    assert!(app.world().resource::<CameraDiagnostics>().0.is_empty());
}

#[cfg(feature = "runtime")]
#[test]
fn grading_uses_only_the_current_merged_view_and_live_baseline() {
    use nara_render_frame::view_values::{MergedCameraViews, ViewOverrides};
    type Grading = ViewOverrides<ColorGradingSettings>;
    let mut app = nara_app::App::new();
    install_atmosphere(&mut app).unwrap();
    let world = app.world_mut().unwrap();
    let camera = world
        .spawn(ColorGradingSettings {
            exposure: 2.,
            ..Default::default()
        })
        .id();
    let volume = world
        .spawn(AtmosphereSettings {
            exposure: Some(10.),
            ..Default::default()
        })
        .id();
    let id = RenderViewId::try_acquire().unwrap();
    let other = RenderViewId::try_acquire().unwrap();
    world.insert_resource(MergedCameraViews {
        generation: 1,
        cameras: vec![(id, camera), (other, camera)],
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
    let snapshot = world
        .resource::<nara_render_frame::view_values::OverrideSnapshot>()
        .clone();
    assert!(world.resource::<Grading>().get(id).is_none());
    assert_eq!(
        snapshot.get::<ColorGradingSettings>(id).unwrap().exposure,
        6.
    );
    snapshot.finish(world, true);
    let out = world.resource::<Grading>();
    assert_eq!(out.get_at(1, id).unwrap().exposure, 6.);
    assert!(out.get(other).is_none());
    assert_eq!(
        world.get::<ColorGradingSettings>(camera).unwrap().exposure,
        2.
    );
    world
        .get_mut::<ColorGradingSettings>(camera)
        .unwrap()
        .exposure = 4.;
    // Failed merge keeps the previous generation. An old weight cannot affect the next one.
    app.update().unwrap();
    let world = app.world_mut().unwrap();
    assert_eq!(world.resource::<Grading>().get(id).unwrap().exposure, 6.);
    world.resource_mut::<MergedCameraViews>().generation = 2;
    app.update().unwrap();
    let snapshot = app
        .world()
        .resource::<nara_render_frame::view_values::OverrideSnapshot>()
        .clone();
    snapshot.finish(app.world_mut().unwrap(), true);
    assert!(app.world().resource::<Grading>().get(id).is_none());
    assert_eq!(
        app.world()
            .get::<ColorGradingSettings>(camera)
            .unwrap()
            .exposure,
        4.
    );
}

#[test]
fn atmosphere_schema_rejects_invalid_groups_and_non_product_luts() {
    use nara_reflect::Schema;
    let defaults = AtmosphereSettings::default();
    assert_eq!(AtmosphereSettings::COMPONENT_ID, "nara.AtmosphereSettings");
    let settings = AtmosphereSettings {
        tint: Some(-1.),
        exposure: Some(16.),
        fog: Some(Default::default()),
        godrays: Some(Default::default()),
        dof: Some(Default::default()),
        tilt_shift: Some(Default::default()),
        ..defaults.clone()
    };
    let value = settings.encode_component().unwrap();
    assert_eq!(
        AtmosphereSettings::decode_component((&value).into()).unwrap(),
        settings
    );
    for bad in [
        AtmosphereSettings {
            tint: Some(f32::NAN),
            ..defaults.clone()
        },
        AtmosphereSettings {
            exposure: Some(-16.1),
            ..defaults.clone()
        },
        AtmosphereSettings {
            lut: Some(lut(0)),
            ..defaults.clone()
        },
        AtmosphereSettings {
            fog: Some(FogVolumeSettings {
                density: -0.1,
                ..Default::default()
            }),
            ..defaults.clone()
        },
        AtmosphereSettings {
            godrays: Some(GodrayVolumeSettings {
                anisotropy: 0.96,
                ..Default::default()
            }),
            ..defaults.clone()
        },
        AtmosphereSettings {
            dof: Some(DofVolumeSettings {
                focus_distance: 0.05,
                ..Default::default()
            }),
            ..defaults.clone()
        },
        AtmosphereSettings {
            tilt_shift: Some(TiltShiftHook {
                feather: 1.01,
                ..Default::default()
            }),
            ..defaults.clone()
        },
    ] {
        assert!(bad.validate_schema().is_err(), "{bad:?}");
    }
}

#[cfg(feature = "runtime")]
#[test]
fn adopted_defaults_and_nested_manual_camera_leaves() {
    use nara_scene::components::{PixelCanvasSource, RasterRect, UnitRect};
    let mut app = nara_app::App::new();
    install_camera_sources(&mut app).unwrap();
    let mut camera = Camera::default();
    if let CameraProjection::Orthographic { zoom, .. } = &mut camera.projection {
        *zoom = 1.5;
    }
    let e = app
        .world_mut()
        .unwrap()
        .spawn((camera, CameraSource::default()))
        .id();
    app.update().unwrap();
    assert_eq!(
        app.world().get::<Camera>(e).unwrap().projection,
        camera.projection
    );
    let source = CameraSource {
        zoom: 2.,
        viewport: Some(RasterRect {
            x: 1,
            y: 1,
            width: 90,
            height: 80,
        }),
        pixel_art: Some(Default::default()),
        ..Default::default()
    };
    let set = |app: &mut nara_app::App, src| {
        app.world_mut().unwrap().entity_mut(e).insert(src);
        app.update().unwrap();
        *app.world().get::<Camera>(e).unwrap()
    };
    let active = set(&mut app, source);
    assert!(active.viewport.is_some() && active.flat().unwrap().pixel_art.is_some());
    let reset = set(&mut app, CameraSource::default());
    assert_eq!(reset, Camera::default());
    set(&mut app, source);
    {
        let mut cam = app.world_mut().unwrap().get_mut::<Camera>(e).unwrap();
        cam.viewport.as_mut().unwrap().physical_x = 8;
        cam.flat_mut()
            .unwrap()
            .pixel_art
            .as_mut()
            .unwrap()
            .pixel_snap = false;
    }
    let changed = set(
        &mut app,
        CameraSource {
            viewport: Some(RasterRect {
                x: 2,
                width: 71,
                ..source.viewport.unwrap()
            }),
            pixel_art: Some(PixelCanvasSource {
                width: 640,
                ..Default::default()
            }),
            ..source
        },
    );
    let rect = changed.viewport.unwrap();
    assert_eq!((rect.physical_x, rect.physical_width), (8, 71));
    let pixels = changed.flat().unwrap().pixel_art.unwrap();
    assert_eq!(
        (pixels.pixel_snap, pixels.virtual_resolution.x),
        (false, 640)
    );
    let unit = |left, right| CameraSource {
        normalized_viewport: Some(UnitRect {
            left,
            right,
            top: 0.,
            bottom: 1.,
        }),
        ..Default::default()
    };
    let e = app.world_mut().unwrap().spawn(unit(0., 1.)).id();
    app.update().unwrap();
    let world = app.world_mut().unwrap();
    world.get_mut::<Camera>(e).unwrap().normalized_viewport =
        NormalizedViewport::from_edges(0.2, 0., 1., 1.);
    world.entity_mut(e).insert(unit(0.1, 0.9));
    app.update().unwrap();
    assert_eq!(
        app.world().get::<Camera>(e).unwrap().normalized_viewport,
        NormalizedViewport::from_edges(0.2, 0., 0.9, 1.)
    );
}
#[cfg(feature = "runtime")]
#[test]
fn invalid_lens_never_inserts_or_changes_accepted_gate() {
    let mut app = nara_app::App::new();
    install_camera_sources(&mut app).unwrap();
    let base = CameraSource::pbr_3d();
    let accepted = app.world_mut().unwrap().spawn(base).id();
    app.update().unwrap();
    for bad in [
        CameraSource {
            enabled: false,
            fov_y: f32::from_bits(1),
            ..base
        },
        CameraSource {
            enabled: false,
            near: f32::MAX * 0.75,
            far: Some(f32::MAX),
            ..base
        },
    ] {
        assert!(bad.validate().is_err());
        assert!(Camera::from_source(&bad, None).is_err());
        let w = app.world_mut().unwrap();
        let first = w.spawn(bad).id();
        w.entity_mut(accepted).insert(bad);
        app.update().unwrap();
        let w = app.world();
        assert!(w.get::<Camera>(first).is_none());
        let c = w.get::<Camera>(accepted).unwrap();
        assert_eq!(*c, Camera::pbr_3d());
        assert!(c.is_active(w.get::<CameraBinding>(accepted), None, false));
    }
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
fn camera_lut_handle_and_product_share_mass_before_ranking() {
    use nara_asset::{AssetProductRef, AssetResolver, AssetServer, image::ImageAsset};
    let mut server = AssetServer::new();
    let product = AssetProductRef::from_bytes([12; 32]).unwrap();
    let handle = server.reserve_product::<ImageAsset>(product).unwrap();
    let a = ColorGradingLut::try_from_image(2, handle).unwrap();
    let b = ColorGradingLut::try_from_image(2, product).unwrap();
    let base = ColorGradingSettings::with_lut_blend(a, lut(3), 0.5);
    let region = AtmosphereSettings {
        lut: Some(b.clone()),
        ..Default::default()
    };
    let mut stats = VolumeDiagnostics::default();
    let result = blend_color_grading_resolved(
        &base,
        &[(0.5, &region)],
        |_| true,
        |l| AssetResolver::product_reference(l.image(), &server),
        &mut stats,
    );
    assert_eq!(result.lut, Some(b));
    assert_eq!(result.lut_blend, 0.25);
    assert_eq!(stats.lut_truncations, 0);
}

#[cfg(feature = "runtime")]
#[test]
fn camera_canvas_uses_visibility_propagated_in_this_extract() {
    use nara_ecs::{ChildOf, IntoScheduleConfigs, Query};
    use nara_render_frame::view_values::CameraCanvasInputs;
    use nara_scene::spatial::{SpatialExtractSet, SpatialPlugin, Visibility};
    let mut app = nara_app::App::new();
    app.add_plugins(SpatialPlugin).unwrap();
    install_camera_sources(&mut app).unwrap();
    let parent = app
        .world_mut()
        .unwrap()
        .spawn((Transform::IDENTITY, Visibility::Hidden))
        .id();
    app.world_mut().unwrap().spawn((
        Transform::IDENTITY,
        Visibility::Inherited,
        ChildOf(parent),
        CameraSource {
            pixel_art: Some(Default::default()),
            ..Default::default()
        },
    ));
    app.add_systems(
        nara_app::CoreStage::Extract,
        (move |mut rows: Query<&mut Visibility>| {
            let mut value = rows.get_mut(parent).unwrap();
            *value = if *value == Visibility::Hidden {
                Visibility::Visible
            } else {
                Visibility::Hidden
            };
        })
        .in_set(SpatialExtractSet::PrepareCamera),
    )
    .unwrap();
    for count in [1, 0, 1] {
        app.update().unwrap();
        assert_eq!(
            app.world()
                .resource::<CameraCanvasInputs>()
                .declarations
                .len(),
            count
        );
    }
}

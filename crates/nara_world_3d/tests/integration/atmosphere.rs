use nara_app::{App, CoreStage};
use nara_core::Vec3;
use nara_ecs::{IntoScheduleConfigs, Res, ResMut};
use nara_render_3d::{
    ActiveCameraLenses, Camera, DirectionalLight, Fog3d, FogMode3d, PbrViewSet, Render3dPlugins,
    RenderFeature3d,
};
use nara_render_core::{
    Extent2d, ExtractedViews, RenderFrameSourceGeneration, RenderImage2d, RenderImagePacket,
    RenderImageTargets, RenderTarget, ViewOverrides, build_image_render_frame_packet,
};
use nara_render_data::{
    AtmosphereSet, AtmosphereSettings, DofVolumeSettings, FogVolumeSettings, GodrayVolumeSettings,
    RenderLayers, TiltShiftHook, ViewVolumeWeights, VolumeDiagnostics, VolumeObserver,
    VolumeWeight,
};
use nara_render_data_3d::{
    DepthOfFieldSettings, ResolvedAtmosphere, ResolvedFogMode, VolumetricGodrays3d,
};

use nara_world_3d::VolumetricGodraysFeature3d;

#[test]
fn split_views_freeze_lens_fog_and_rays_and_publish_only_on_success() {
    let mut app = App::new();
    app.add_plugins(Render3dPlugins).unwrap();
    let image = RenderImagePacket::new(
        RenderImage2d::allocate_handle().unwrap(),
        Extent2d::new(64, 32).unwrap(),
    )
    .unwrap()
    .with_hdr();
    let world = app.world_mut().unwrap();
    world.resource_mut::<RenderImageTargets>().insert(image);
    let camera = Camera::pbr_3d().with_target(RenderTarget::Image(image.image()));
    let lens = DepthOfFieldSettings {
        focus_distance: 17.,
        max_blur_px: 8.,
        ..Default::default()
    };
    let fog = Fog3d {
        mode: FogMode3d::ExponentialSquared { density: 0.75 },
        base_height: 20.,
        ..Default::default()
    };
    let left = world
        .spawn((
            camera.with_viewport(nara_core::ViewportRect::new(0, 0, 32, 32).unwrap()),
            lens,
            fog,
        ))
        .id();
    let right = world
        .spawn(
            camera
                .with_order(1)
                .with_viewport(nara_core::ViewportRect::new(32, 0, 32, 32).unwrap())
                .with_render_layers(RenderLayers::layer(1)),
        )
        .id();
    let payload = world
        .spawn(AtmosphereSettings {
            fog: Some(FogVolumeSettings {
                base_height: 40.,
                density: 0.5,
                ..Default::default()
            }),
            godrays: Some(GodrayVolumeSettings {
                intensity: 4.,
                ..Default::default()
            }),
            dof: Some(DofVolumeSettings {
                focus_distance: 3.,
                max_blur_px: 20.,
                ..Default::default()
            }),
            tilt_shift: Some(TiltShiftHook::default()),
            ..Default::default()
        })
        .id();
    world.spawn(DirectionalLight {
        shadows_enabled: true,
        intensity: 1.,
        ..Default::default()
    });
    app.add_systems(
        CoreStage::Extract,
        (move |mut lenses: ResMut<ActiveCameraLenses>| {
            lenses.0.insert(left, lens);
        })
        .in_set(PbrViewSet::PrepareOverrides),
    )
    .unwrap();
    app.add_systems(
        CoreStage::Extract,
        (move |views: Res<ExtractedViews>, mut weights: ResMut<ViewVolumeWeights>| {
            let generation = weights.generation() + 1;
            weights.begin(generation);
            for view in views.as_slice() {
                let (id, camera) = (view.id, view.camera_entity);
                weights.insert(
                    id,
                    VolumeObserver::Eye {
                        position: Vec3::ZERO,
                        exempt: false,
                    },
                    vec![VolumeWeight {
                        entity: payload,
                        priority: 1,
                        weight: if camera == left { 0.5 } else { 0.25 },
                    }],
                );
            }
        })
        .in_set(AtmosphereSet::Weights),
    )
    .unwrap();
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let extract = |app: &mut App, index| {
        app.update().unwrap();
        build_image_render_frame_packet(
            generation,
            index,
            app.world().resource::<ExtractedViews>(),
            image,
        )
        .unwrap()
        .unwrap()
    };
    let first = extract(&mut app, 1);
    let [a, b] = first.views() else {
        panic!("expected two cameras")
    };
    let resolved = first.view_override::<ResolvedAtmosphere>(a.id).unwrap();
    assert_eq!(
        resolved.dof,
        Some(DepthOfFieldSettings {
            max_blur_px: 14.,
            ..lens
        })
    );
    assert_eq!(
        resolved.fog.unwrap().mode,
        ResolvedFogMode::ExponentialSquared
    );
    assert_eq!(resolved.fog.unwrap().settings.density, 0.75);
    assert_eq!(resolved.fog.unwrap().settings.base_height, 30.);
    assert_eq!(resolved.godrays.unwrap().intensity, 2.);
    assert!(resolved.tilt_shift.is_some());
    let other = first.view_override::<ResolvedAtmosphere>(b.id).unwrap();
    assert_eq!(other.dof.unwrap().max_blur_px, 5.);
    assert_eq!(other.dof.unwrap().focus_distance, 3.);
    assert_eq!(other.fog.unwrap().settings.density, 0.125);
    assert_eq!(other.godrays.unwrap().intensity, 1.);
    assert_eq!(
        app.world()
            .resource::<VolumeDiagnostics>()
            .fog_mode_mismatches,
        1
    );
    assert_eq!(app.world().get::<DepthOfFieldSettings>(left), Some(&lens));
    assert!(app.world().get::<DepthOfFieldSettings>(right).is_none());
    assert!(app.world().get::<VolumetricGodrays3d>(right).is_none());
    let mut feature = VolumetricGodraysFeature3d::default();
    feature.inspect_demand(app.world(), &[&first]);
    assert!(feature.is_active_for_view(a));
    assert!(feature.scratch_texture(a).is_some());
    assert!(!feature.is_active_for_view(b));
    assert!(feature.scratch_texture(b).is_none());
    first.finish_submission(app.world_mut().unwrap(), true);
    app.world_mut().unwrap().despawn(payload);
    let failed = extract(&mut app, 2);
    assert_eq!(
        failed
            .view_override::<ResolvedAtmosphere>(a.id)
            .unwrap()
            .dof,
        Some(lens)
    );
    failed.finish_submission(app.world_mut().unwrap(), false);
    assert_eq!(
        app.world()
            .resource::<ViewOverrides<ResolvedAtmosphere>>()
            .get(a.id),
        Some(resolved)
    );
    let retry = extract(&mut app, 3);
    retry.finish_submission(app.world_mut().unwrap(), true);
    let table = app.world().resource::<ViewOverrides<ResolvedAtmosphere>>();
    assert_eq!(table.get(b.id), Some(&ResolvedAtmosphere::default()));
    assert_eq!(table.get(a.id).unwrap().dof, Some(lens));
    assert_eq!(
        first
            .view_override::<ResolvedAtmosphere>(a.id)
            .unwrap()
            .dof
            .unwrap()
            .max_blur_px,
        14.
    );
    feature.inspect_demand(app.world(), &[&retry]);
    assert!(!feature.is_active_for_view(a));
}

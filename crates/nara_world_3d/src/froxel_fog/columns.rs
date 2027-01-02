use super::*;
use nara_render_data_3d::{CameraWaterlineEvaluator, WaterlineProbeView, WaterlineProfile3d};

#[derive(Default)]
pub(super) struct WaterColumns {
    evaluator: CameraWaterlineEvaluator,
}

impl WaterColumns {
    pub(super) fn has_demand(&mut self, world: &World) -> bool {
        self.evaluator.has_demand(world)
    }

    pub(super) fn capture(
        &mut self,
        world: &World,
        _frames: &[&RenderFramePacket],
        environment: EnvironmentSnapshot3d,
        elapsed: f64,
    ) {
        self.evaluator.capture(world, environment, elapsed);
    }

    pub(super) fn probe(
        &mut self,
        world: &World,
        view: &ExtractedView,
        eye: Vec3,
        forward: Vec3,
        visibility: &nara_render_3d::ViewVisibility,
    ) -> WaterlineProfile3d {
        let Some(mapping) = view.mapping_3d() else {
            return WaterlineProfile3d::default();
        };
        let Some(probe_view) = WaterlineProbeView::from_mapping(
            view.camera_entity,
            mapping,
            eye,
            forward,
            visibility.layers(),
        ) else {
            return WaterlineProfile3d::default();
        };
        self.evaluator
            .probe_near_plane(world, probe_view, |entity, layers| {
                visibility.sees(entity, layers)
            })
    }
}

#[test]
fn finite_swell_preparation_is_culled_cached_and_invalidated() {
    use nara_render_core::ViewportRect;
    use nara_render_data::CameraProjection;
    let mut world = World::new();
    let camera = world.spawn_empty().id();
    let mut fog = FogExtraction::default();
    let water = crate::Water3d {
        wave_model: nara_render_data_3d::WaterWaveModel::FftSpectrum(Default::default()),
        ..Default::default()
    };
    let id = world
        .spawn((
            water,
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
        ))
        .id();
    assert!(fog.has_demand(&world));
    let frame = |position| {
        crate::gpu::test_frame(
            &world,
            [(
                camera,
                CameraProjection::default()
                    .view_mapping(
                        Mat4::from_translation(position),
                        ViewportRect::new(0, 0, 32, 32).unwrap(),
                    )
                    .unwrap(),
            )],
        )
    };
    for dry in [Vec3::X * 10000., Vec3::Y * 10000.] {
        fog.capture(&world, &[&frame(dry)]);
        assert!(fog.views.is_empty());
        assert_eq!(fog.columns.evaluator.evaluator_preparations(), 0);
    }
    let wet = frame(-Vec3::Y * 2.);
    for _ in 0..3 {
        fog.capture(&world, &[&wet]);
        assert_eq!(fog.views.len(), 1);
        assert_eq!(
            fog.views.values().next().unwrap().waterline.state,
            SubmersionState3d::FullySubmerged
        );
    }
    assert_eq!(
        fog.columns.evaluator.evaluator_preparations(),
        1,
        "3 submerged frames must reuse cached FFT surface evaluator"
    );
    world.get_mut::<crate::Water3d>(id).unwrap().wave_speed *= 2.0;
    fog.capture(&world, &[&wet]);
    assert_eq!(
        fog.columns.evaluator.evaluator_preparations(),
        2,
        "changing wave_speed must invalidate and rebuild the cached FFT evaluator"
    );
    world.despawn(id);
    assert!(!fog.has_demand(&world));
    fog.capture(&world, &[&wet]);
    assert!(fog.views.is_empty());
    assert_eq!(
        fog.columns.evaluator.cached_evaluator_count(),
        0,
        "despawning water must clear cached surface evaluator"
    );
}

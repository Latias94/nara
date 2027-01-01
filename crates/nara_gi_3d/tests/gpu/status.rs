use std::sync::OnceLock;

use nara_core::{UVec3, Vec3};
use nara_ecs::{Resource, World};
use nara_gi_3d::{AmbientCubeGrid3d, SscsSettings};
use nara_render_3d::{
    FeatureDescriptor, FeatureFlags, Gi3dIssue, RenderFeature3d, RenderFeature3dStage,
};
use nara_render_core::{
    Extent2d, ExtractedView, RenderFramePacket,
    gpu::{PooledTextureDescriptor, ViewGraph},
};

use super::{ddgi::volume, screen_space::cornell, support::RenderTest};

#[test]
#[ignore = "requires a Vulkan WGPU adapter"]
fn gi_reports_missing_features_invalid_ambient_grids_and_capacity() {
    let mut scene = RenderTest::with_features(|_| {});
    cornell(&mut scene.world);
    scene
        .world
        .entity_mut(scene.camera)
        .insert((SscsSettings::default(), volume()));
    let empty = AmbientCubeGrid3d::default();
    let invalid_bounds = scene
        .world
        .spawn(AmbientCubeGrid3d {
            max: empty.min,
            ..empty.clone()
        })
        .id();
    let invalid_voxels = scene
        .world
        .spawn(AmbientCubeGrid3d {
            resolution: UVec3::splat(2),
            ..empty
        })
        .id();
    let mut grid = AmbientCubeGrid3d {
        min: Vec3::splat(-2.0),
        max: Vec3::splat(2.0),
        resolution: UVec3::ONE,
        ..Default::default()
    };
    grid.irradiance.0 = vec![0; 6];
    let grids = (0..17)
        .map(|_| scene.world.spawn(grid.clone()).id())
        .collect::<Vec<_>>();
    scene.draw();
    let degraded = scene.gi_status();
    assert!(!degraded.contact_shadows_active && !degraded.diffuse_probes_active);
    assert_eq!(degraded.ambient_cube_grids, 16);
    assert_eq!(
        degraded.issues,
        [
            Gi3dIssue::MissingContactShadowsFeature,
            Gi3dIssue::MissingDiffuseProbesFeature,
            Gi3dIssue::InvalidAmbientCubeGrid,
            Gi3dIssue::AmbientCubeBudget,
        ]
    );
    scene.draw();
    assert_eq!(scene.gi_status(), degraded);
    for entity in [invalid_bounds, invalid_voxels, grids[0]] {
        scene.world.despawn(entity);
    }
    scene
        .world
        .entity_mut(scene.camera)
        .remove::<(SscsSettings, nara_gi_3d::DdgiVolume3d)>();
    scene.draw();
    let recovered = scene.gi_status();
    assert_eq!(recovered.ambient_cube_grids, 16);
    assert!(recovered.issues.is_empty());
}

#[test]
#[ignore = "requires a Vulkan WGPU adapter"]
fn ddgi_degrades_and_recovers_when_probe_history_cannot_be_reserved() {
    let mut scene = RenderTest::new(|pass| pass.register_feature(RequiredHistories(false)));
    scene
        .world
        .entity_mut(scene.camera)
        .insert(nara_gi_3d::DdgiVolume3d {
            enabled: false,
            ..volume()
        });
    scene.draw();
    assert!(!scene.gi_status().diffuse_probes_active);
    scene.world.entity_mut(scene.camera).insert(volume());
    scene
        .world
        .insert_resource(nara_render_core::gpu::RenderMemoryBudget {
            max_history_pairs: Some(64),
            ..Default::default()
        });
    let status = nara_gi_3d::DdgiRuntimeStatus::default();
    scene.world.insert_resource(status.clone());
    scene.world.insert_resource(HistoryPressure);
    scene.draw();
    let degraded = scene.gi_status();
    assert_eq!(degraded.issues, [Gi3dIssue::DdgiHistoryBudget]);
    let fallback = nara_gi_3d::DdgiTracingBackend::ScreenAndProxyFallback {
        reason: "probe history unavailable",
    };
    assert_eq!(status.backend(), Some(fallback));
    assert!(!degraded.diffuse_probes_active);
    scene.world.remove_resource::<HistoryPressure>().unwrap();
    scene.draw();
    let recovered = scene.gi_status();
    assert!(recovered.diffuse_probes_active);
    assert_ne!(status.backend(), Some(fallback));
    assert!(recovered.issues.is_empty());
}

#[derive(Resource)]
struct HistoryPressure;

struct RequiredHistories(bool);

impl RenderFeature3d for RequiredHistories {
    fn descriptor(&self) -> FeatureDescriptor {
        FeatureDescriptor {
            flags: FeatureFlags::COMPUTE_ONLY,
            ..FeatureDescriptor::new(RenderFeature3dStage::AfterOpaque)
        }
    }

    fn extract(&mut self, world: &World, _: &[&RenderFramePacket]) {
        self.0 = world.contains_resource::<HistoryPressure>();
    }

    fn is_active_for_view(&self, _: &ExtractedView) -> bool {
        self.0
    }

    fn declare_history(&self, _: &ExtractedView, graph: &mut ViewGraph<'_>) {
        static SLOTS: OnceLock<[String; 61]> = OnceLock::new();
        let slots = SLOTS.get_or_init(|| std::array::from_fn(|i| format!("required history {i}")));
        let desc = PooledTextureDescriptor::target(
            Extent2d::new(1, 1).unwrap(),
            wgpu::TextureFormat::Rgba8Unorm,
        );
        graph.history_textures(slots.iter().map(|slot| (slot.as_str(), desc)), false);
    }
}

#[test]
#[ignore = "requires a Vulkan WGPU adapter"]
fn inactive_probes_resolve_without_opaque_history() {
    for (enabled, intensity) in [(false, 1.), (true, 0.)] {
        let mut scene = RenderTest::new(|_| {});
        scene
            .world
            .entity_mut(scene.camera)
            .insert(nara_gi_3d::DdgiVolume3d {
                enabled,
                intensity,
                ..volume()
            });
        let frame = scene.draw();
        assert_eq!(
            scene.active_textures(&frame),
            0,
            "no history slots after readback"
        );
        assert!(!frame.passes().contains(&"3d.opaque_history"));
        let status = scene.gi_status();
        assert!(
            !status.diffuse_probes_active && status.issues.is_empty(),
            "{status:?}"
        );
    }
}

use nara_asset::model::MeshTopology;
use nara_core::{Affine3A, Mat4, Vec2, Vec3};
use nara_ecs::World;
use nara_pbr_shader::{MaterialLayoutTier, PsoAlphaMode};
use nara_render_core::{
    Extent2d, ExtractedView, ExtractedViews, RenderFrameSourceGeneration, RenderImage2d,
    RenderImagePacket, RenderLayerMask, RenderTarget, RenderViewId, ViewLoadOp, ViewportRect,
    build_image_render_frame_packet,
};
use nara_scene::spatial::{Transform, propagate_spatial, register_spatial};

use super::*;
use crate::{
    DirectionalLight, MultiMesh3d, MultiMesh3dInstance, MultiMesh3dInstances, MultiMeshLod3d,
    StandardMaterial, geometry,
    gpu::{LodViews, MaterialRequests, batch::ViewDraws},
};

#[test]
fn prewarm_dithered_shadow_demand_covers_runtime_direct_and_indirect_requests() {
    let quad = geometry::quad(Vec2::ONE).unwrap();
    let mut world = World::new();
    let extent = Extent2d::new(32, 32).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let target = RenderTarget::Image(image.image());
    let camera = world
        .spawn((
            crate::Camera {
                target,
                ..crate::Camera::pbr_3d()
            },
            Transform::IDENTITY,
        ))
        .id();
    let mut multi = MultiMesh3d::from_mesh(
        std::sync::Arc::clone(&quad),
        MultiMesh3dInstances::new(vec![MultiMesh3dInstance {
            transform: Affine3A::from_translation(Vec3::NEG_Z * 5.0),
            ..Default::default()
        }])
        .unwrap(),
    );
    multi.lods = vec![MultiMeshLod3d {
        material: None,
        mesh: std::sync::Arc::clone(&quad).into(),
        min_distance: 8.0,
        max_screen_fraction: None,
    }];
    multi.lod_transition_width = 2.0;
    world.spawn((multi, StandardMaterial::default()));
    world.spawn((
        DirectionalLight {
            shadows_enabled: true,
            ..Default::default()
        },
        Transform::IDENTITY,
    ));
    register_spatial(&mut world);
    let mut schedule = nara_ecs::Schedule::default();
    schedule.add_systems(propagate_spatial);
    schedule.run(&mut world);

    let viewport = ViewportRect::from_extent(extent).unwrap();
    let projection = crate::CameraProjection::Orthographic {
        zoom: 1.0,
        height: 6.0,
        near: 0.1,
        far: 50.0,
    };
    let mut views = ExtractedViews::default();
    views.push(ExtractedView {
        view_layers: RenderLayerMask::DEFAULT,
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity: camera,
        target,
        order: 0,
        viewport,
        mapping: projection
            .view_mapping(Mat4::IDENTITY, viewport)
            .unwrap()
            .into(),
        load: ViewLoadOp::Clear(nara_core::Color::BLACK),
    });
    let frame = build_image_render_frame_packet(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &views,
        image,
    )
    .unwrap()
    .unwrap();

    let mut state = crate::gpu::scene::SceneWorld::default();
    let mut target = crate::gpu::scene::CapturedScene::default();
    state.instances.begin_extraction();
    state.capture(&mut target, &world, &frame, false, &LodViews::default());
    let scene = state.view(&target);
    let mut draws = ViewDraws::default();
    draws.prepare(&scene, &frame, None, 0.0);
    let view = draws.view(frame.views()[0].id).unwrap();
    let draw_index = view.opaque()[0].draw;

    let entry = PsoManifestEntry {
        tier: MaterialLayoutTier::LeanPbr,
        alpha: PsoAlphaMode::Opaque,
        topology: MeshTopology::TriangleList,
        double_sided: false,
        uses_scene_color: false,
        custom_shader: None,
        shader_digest: None,
        passes: PsoPassMask::SHADOW | PsoPassMask::DEPTH | PsoPassMask::MESH,
    };
    let prewarm_target = PsoPrewarmTarget {
        color_formats: vec![wgpu::TextureFormat::Rgba16Float],
        sample_counts: vec![MsaaSamples::Off],
    };

    for (shadow_demand, indirect_shadows) in [
        (ShadowDemand::Direct, false),
        (ShadowDemand::Both, false),
        (ShadowDemand::Both, true),
    ] {
        let mut requests = MaterialRequests::default();
        requests.concrete = Some(Default::default());
        requests.indirect_shadows = indirect_shadows;
        requests.add(
            &scene,
            draw_index,
            DrawPass::Shadow,
            (false, false, false),
            indirect_shadows,
        );
        let mut queue = nara_render_core::gpu::PsoPrewarmQueue::default();
        requests
            .concrete
            .unwrap()
            .enqueue(&mut WarmCapacity::default(), &mut queue);
        let runtime_shadows: HashSet<PassPipeline> = queue
            .begin()
            .drain(..)
            .map(|(_, pass)| pass)
            .filter(|pass| matches!(pass, PassPipeline::Shadow(..)))
            .collect();
        assert!(
            !runtime_shadows.is_empty(),
            "runtime shadow request set must be non-empty"
        );
        assert!(
            runtime_shadows
                .iter()
                .any(|p| matches!(p, PassPipeline::Shadow(k) if !k.dithered && !k.indirect)),
            "runtime direct shadow fallback must request the non-dithered direct shadow PSO"
        );

        let prewarmed = expand(
            &entry,
            &prewarm_target,
            true,
            false,
            Some(PsoPrewarmDemand {
                indirect: true,
                dithered: true,
                shadows: shadow_demand,
                ..Default::default()
            }),
            Default::default(),
        );
        for key in &runtime_shadows {
            assert!(
                prewarmed.contains(key),
                "prewarm ({shadow_demand:?}, indirect_shadows={indirect_shadows}) missed runtime shadow key"
            );
        }
        assert!(
            prewarmed
                .iter()
                .any(|p| matches!(p, PassPipeline::Shadow(k) if k.dithered && !k.indirect)),
            "prewarm ({shadow_demand:?}) must still cover inherently dithered direct shadow casters"
        );
    }
}

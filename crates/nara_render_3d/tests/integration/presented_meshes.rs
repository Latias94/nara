use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use nara_core::{Ray3d, Vec2, Vec3};
use nara_ecs::Entity;
use nara_render_3d::{PresentedMeshes3d, TargetMeshes};
use nara_render_core::{
    PresentedRay3d, RenderFrameSourceGeneration, RenderPresentationStamp, RenderTarget,
    RenderViewId,
};
use nara_window::WindowId;

#[test]
fn mesh_snapshots_reject_stale_stamps_and_retired_producer_leases() {
    let snapshots = PresentedMeshes3d::default();
    let view = RenderViewId::try_acquire().unwrap();
    let stamp = RenderPresentationStamp {
        source_generation: RenderFrameSourceGeneration::try_acquire().unwrap(),
        frame_index: 1,
        submission_id: Some(1.try_into().unwrap()),
    };
    let target = RenderTarget::Window(WindowId::PRIMARY);
    let lease = Arc::new(AtomicBool::new(true));
    let weak = Arc::downgrade(&lease);
    snapshots.publish(
        target,
        TargetMeshes::new(
            stamp,
            [120.0, -5.0, 38.0],
            HashMap::from([(view, Vec::new())]),
            move || {
                weak.upgrade()
                    .is_some_and(|lease| lease.load(Ordering::Acquire))
            },
        ),
    );
    let ray = PresentedRay3d {
        view_layers: nara_render_core::RenderLayerMask::DEFAULT,
        window: WindowId::PRIMARY,
        frame_index: stamp.frame_index,
        presentation: stamp,
        target,
        camera: Entity::PLACEHOLDER,
        view,
        ray: Ray3d::new(Vec3::ZERO, Vec3::NEG_Z).unwrap(),
        raster_position: Vec2::ZERO,
        far_distance: None,
    };
    assert_eq!(
        snapshots.with_view(ray, |draws, origin| (draws.len(), origin)),
        Some((0, [120.0, -5.0, 38.0]))
    );
    let stale = PresentedRay3d {
        presentation: RenderPresentationStamp {
            frame_index: 2,
            ..stamp
        },
        ..ray
    };
    assert_eq!(snapshots.with_view(stale, |draws, _| draws.len()), None);
    lease.store(false, Ordering::Release);
    assert_eq!(snapshots.with_view(ray, |draws, _| draws.len()), None);
}

use super::{
    OriginHistory, Stamp,
    receipts::Receipts,
    types::{Capture, CapturedView},
};
#[cfg(feature = "2d")]
use crate::picking2d::presented::TileCapture;
use nara_app::{FrameExecutionStart, RuntimeGeneration};
#[cfg(feature = "2d")]
use nara_ecs::Query;
use nara_ecs::{DetectChanges, Res, ResMut, SystemParam};
use nara_render_frame::{
    ExtractedViews, RenderTarget, ViewOverrides,
    view_values::{MergedCameraViews, OverrideSnapshot},
};
use std::{collections::HashMap, sync::Arc};

#[derive(SystemParam)]
pub(super) struct CaptureSource<'w> {
    runtime: Option<Res<'w, RuntimeGeneration>>,
    frame: Option<Res<'w, FrameExecutionStart>>,
    primary: Option<Res<'w, nara_window::PrimaryWindowId>>,
    #[cfg(feature = "2d")]
    origin: Option<Res<'w, nara_scene::WorldOriginOffset3d>>,
}

// The immutable override table owns each candidate. Only successful submission
// advances the committed table, independently of the presence of a sprite pass.
pub(super) fn mark_pending(
    mut history: ResMut<OriginHistory>,
    views: Option<Res<ExtractedViews>>,
    merged: Option<Res<MergedCameraViews>>,
    snapshot: Option<ResMut<OverrideSnapshot>>,
    source: CaptureSource,
    receipts: Receipts,
    #[cfg(feature = "2d")] (tiles, windows, prepared): (
        TileCapture,
        Query<&nara_window::Window>,
        Option<Res<nara_render_2d::PreparedFlatViews>>,
    ),
) {
    history.reconcile(&receipts);
    let (Some(views), Some(merged), Some(mut snapshot)) = (views, merged, snapshot) else {
        return;
    };
    if !merged.is_changed() || views.captured_time().is_none() {
        return;
    }
    let generation = merged.generation;
    if snapshot.generation() != generation {
        *snapshot = OverrideSnapshot::new(generation);
    }
    let mut pins = ViewOverrides::default();
    let mut captures = ViewOverrides::default();
    pins.begin(generation);
    captures.begin(generation);
    let mut targets: HashMap<_, Vec<_>> = HashMap::new();
    for view in views.as_slice() {
        let target = view
            .target
            .window_id(source.primary.as_ref().map(|p| p.0))
            .map_or(view.target, RenderTarget::Window);
        targets.entry(target).or_default().push(*view);
    }
    for (target, group) in targets {
        let visible = nara_render_frame::composited_views(&group);
        let capture = Arc::new(Capture {
            generation,
            lease: history.lease(),
            #[cfg(feature = "2d")]
            offset: source
                .origin
                .as_ref()
                .map_or([0.; 3], |origin| origin.accumulated_offset),
            #[cfg(feature = "2d")]
            canvas: target
                .window_id(source.primary.as_ref().map(|p| p.0))
                .and_then(|id| {
                    let window = windows.iter().find(|w| w.id == id)?;
                    nara_render_frame::WorldCanvasFrame::new(
                        views.world_canvas()?,
                        window.resolution,
                    )
                }),
            views: visible
                .iter()
                .map(|v| {
                    #[cfg(feature = "2d")]
                    let fixed = prepared
                        .as_ref()
                        .is_some_and(|p| p.views_without_parallax().contains(&v.id));
                    #[cfg(not(feature = "2d"))]
                    let fixed = false;
                    let view = CapturedView::new(v, !fixed);
                    #[cfg(feature = "2d")]
                    if let CapturedView::Flat(frame) = &view {
                        frame.freeze(&tiles);
                    }
                    (v.id, view)
                })
                .collect(),
            registration: match target {
                RenderTarget::Image(image) => views
                    .image_targets()
                    .get(image)
                    .and_then(|p| views.image_targets().registration(p)),
                _ => None,
            },
            gpu_epoch: None,
        });
        if let (Some(runtime), Some(frame)) = (&source.runtime, &source.frame) {
            let stamp = Stamp {
                source_generation: (**runtime).into(),
                frame_index: frame.frame(),
                submission_id: None,
            };
            history
                .candidates
                .insert((target, stamp), Arc::downgrade(&capture));
        }
        for v in group {
            pins.insert(v.id, capture.lease.clone());
            captures.insert(v.id, capture.clone());
        }
    }
    snapshot.capture(&pins);
    snapshot.capture(&captures);
}

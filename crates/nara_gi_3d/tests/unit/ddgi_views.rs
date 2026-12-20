use nara_core::Color;
use nara_render_3d::Projection3d;
use nara_render_core::{
    Extent2d, ExtractedViews, RenderFrameBuilder, RenderFrameSourceGeneration, RenderImage2d,
    RenderImagePacket, ViewportRect,
};

use super::*;

#[test]
fn camera_debug_flags_use_aligned_existing_uniform_lanes() {
    assert_eq!(GiDebugViewMode::default(), GiDebugViewMode::Off);
    assert_eq!(size_of::<Update>(), 416);
    assert_eq!(std::mem::offset_of!(Resolve, settings), 368);
    assert_eq!(std::mem::offset_of!(Resolve, environment), 384);
    assert_eq!(size_of::<Resolve>(), 384 + 16 + 16 * 64);
    for (index, mode) in [
        GiDebugViewMode::Off,
        GiDebugViewMode::SourceAttribution,
        GiDebugViewMode::ProbeIrradiance,
        GiDebugViewMode::FallbackOnly,
    ]
    .into_iter()
    .enumerate()
    {
        let settings = ViewSettings {
            mode,
            volume: DdgiVolume3d::default(),
            layers: RenderLayers::default(),
            environment: Environment::default(),
        };
        let active = settings.resolve_settings(true);
        assert_eq!(active[3], index as f32);
        assert_eq!(active[2], settings.volume.intensity);
        assert_eq!(settings.resolve_settings(false)[2..], [0., index as f32]);
    }
}

#[test]
fn ddgi_retires_replaced_and_empty_view_sets_on_commit() {
    let mut world = World::new();
    let camera = world.spawn(Camera3d::default()).id();
    let image = RenderImagePacket::new(
        RenderImage2d::allocate_handle().unwrap(),
        Extent2d::new(16, 16).unwrap(),
    )
    .unwrap();
    let target = RenderTarget::Image(image.image());
    let viewport = ViewportRect::from_extent(image.extent()).unwrap();
    let mapping = Projection3d::default()
        .view_mapping(Mat4::IDENTITY, viewport)
        .unwrap();
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let first = RenderViewId::try_acquire().unwrap();
    let replacement = RenderViewId::try_acquire().unwrap();
    let packet = |index, id| {
        let mut views = ExtractedViews::default();
        if let Some(id) = id {
            views.push(ExtractedView::from_camera(
                id,
                camera,
                target,
                viewport,
                mapping,
                0,
                Some(Color::BLACK),
            ));
        }
        let mut builder = RenderFrameBuilder::new(source, index, &views);
        builder.add_image(image);
        builder.build().unwrap().packets()[0].clone()
    };
    let states = Layout::pair(DdgiVolume3d::default())
        .map(|layout| State::advance(layout, [0.0; 3], Vec3::ZERO, Vec3::ZERO, None, 0.9).0);
    let mut feature = DiffuseProbes::default();
    let mut settle = |frame: &RenderFramePacket, complete: bool, submitted: bool| {
        feature.begin_frame_extraction(&world, &[frame], complete);
        let stamp = frame.presentation_stamp();
        for view in frame.views() {
            feature.committed.prepare(
                (target, view.id),
                stamp,
                |_| false,
                || Committed {
                    mode: GiDebugViewMode::Off,
                    camera,
                    stamp,
                    states,
                },
            );
        }
        if complete && !submitted {
            feature.finish_target(frame, false);
            feature.finish_frame_extraction(true);
        } else {
            feature.finish_frame_extraction(submitted);
            feature.finish_target(frame, submitted);
        }
        feature.committed.keys().copied().collect::<Vec<_>>()
    };
    assert_eq!(
        settle(&packet(0, Some(first)), false, true),
        [(target, first)]
    );
    assert_eq!(
        settle(&packet(1, Some(replacement)), false, false),
        [(target, first)]
    );
    assert_eq!(
        settle(&packet(2, Some(replacement)), true, false),
        [(target, first)]
    );
    assert_eq!(
        settle(&packet(3, Some(replacement)), false, true),
        [(target, replacement)]
    );
    assert_eq!(
        settle(&packet(4, None), false, false),
        [(target, replacement)]
    );
    assert!(settle(&packet(5, None), false, true).is_empty());
}

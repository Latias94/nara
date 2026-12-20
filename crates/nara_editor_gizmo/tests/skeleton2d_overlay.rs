use nara_core::{Affine2, Vec2};
use nara_editor_gizmo::{
    OverlayFrame, OverlayPrimitive, Skeleton2dOverlayConfig, Skeleton2dOverlayVertex,
    emit_skeleton2d_overlay,
};

#[test]
fn overlay_is_opt_in_and_preserves_mirrored_socket_axes() {
    let vertex = Skeleton2dOverlayVertex {
        position: Vec2::X,
        joints: [0, 1, 0, 0],
        weights: [0.25, 0.75, 0.0, 0.0],
        has_issue: false,
    };
    let emit = |frame: &mut OverlayFrame, config| {
        emit_skeleton2d_overlay(
            frame,
            config,
            &[Vec2::ZERO, Vec2::X * 5.0],
            &[None, Some(0)],
            &[Affine2::from_scale(Vec2::new(-3.0, 1.0))],
            &[
                vertex,
                Skeleton2dOverlayVertex {
                    has_issue: true,
                    position: Vec2::Y,
                    ..vertex
                },
            ],
            0.25,
        );
    };
    let mut frame = OverlayFrame::default();
    emit(&mut frame, Skeleton2dOverlayConfig::default());
    assert!(frame.primitives.is_empty());
    emit(
        &mut frame,
        Skeleton2dOverlayConfig {
            show_bones: true,
            show_joints: true,
            show_sockets: true,
            highlight_bone: Some(1),
            show_weight_issues: true,
        },
    );
    use OverlayPrimitive::{Circle, Line, Rect};
    let [
        Line { stroke: heat, .. },
        Line { stroke: issue, .. },
        Rect { .. },
        Circle { .. },
        Circle { .. },
        Line { from, to, .. },
        Line { .. },
    ] = frame.primitives.as_slice()
    else {
        panic!("unexpected skeleton primitives");
    };
    assert_eq!(heat.color.r, 0.75);
    assert!(issue.width_px > heat.width_px);
    assert!(from.x > to.x);
    emit(
        &mut frame,
        Skeleton2dOverlayConfig {
            show_weight_issues: true,
            ..Default::default()
        },
    );
    assert_eq!(frame.primitives.len(), 8);
}

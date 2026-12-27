use super::*;
use nara_editor_core::ToolMode;
use nara_editor_viewport_wgpu::{OverlaySettings2d, OverlayTool2d, ViewportGpu, ai_overlay::*};

pub(super) fn capture(gpu: &mut ViewportGpu, doc: &SceneDocument) {
    let mut scene = PreviewScene::new().unwrap();
    let size = PanelSize::new(512., 384.).unwrap();
    let extent = Extent2d::new(512, 384).unwrap();

    for spatial in [false, true] {
        let point = |x, y| if spatial { [x, 0., y] } else { [x, y, 0.] };
        let mut s = AiOverlaySnapshot {
            plane: if spatial {
                AiOverlayPlane::Xz
            } else {
                AiOverlayPlane::Xy
            },
            ..Default::default()
        };
        for i in -2..=2 {
            for j in -1..=1 {
                let (x, y) = (i as f32, j as f32);
                s.influence_cells.push(AiInfluenceCell {
                    center: point(x, y),
                    half_extents: [0.48; 2],
                    influence: x / 2.,
                });
                s.flow_arrows.push(AiFlowArrow {
                    start: point(x - 0.25, y - 0.12),
                    end: point(x + 0.25, y + 0.12),
                });
            }
        }
        for selected in [false, true] {
            s.eqs_candidates.push(AiEqsCandidate {
                position: point(if selected { 1. } else { -1. }, 1.75),
                selected,
                ..Default::default()
            });
        }
        s.target_lines.push(AiTargetLine {
            start: point(-1., -1.75),
            end: point(1., 1.75),
            ..Default::default()
        });
        scene.set_ai_overlay(&s);
        scene.ai = true;
        let input = if spatial {
            let camera =
                ViewportCamera3D::new(size, Vec3::new(2., 5., 4.), Vec3::ZERO, Default::default())
                    .unwrap();
            let input = scene
                .render_input_3d(camera, extent, CameraShading3d::Lit, &[])
                .unwrap();
            let mut snapshot = super::snapshot(doc, &scene);
            snapshot.camera = camera;
            let (overlay, _) = scene.overlay_3d(
                &snapshot,
                nara_editor_viewport_wgpu::OverlaySettings3d {
                    show_grid: false,
                    show_colliders: false,
                    drop_preview: None,
                    debug: &Default::default(),
                },
            );

            gpu.update_overlay(Default::default());
            gpu.update_spatial_overlay(Some(overlay));
            input
        } else {
            let camera = ViewportCamera2D::new(size, WorldPoint(Vec2::ZERO), 64.).unwrap();
            let input = scene.render_input(camera, extent).unwrap();
            gpu.update_overlay(scene.overlay_2d(
                camera,
                &[],
                OverlaySettings2d {
                    show_grid: false,
                    show_colliders: false,
                    framing_guide: Default::default(),
                    tool: OverlayTool2d::Gizmo(ToolMode::Move),
                },
            ));
            input
        };
        let frame = gpu.render(scene.world(), &input).unwrap();
        if let Some(dir) = std::env::var_os("NARA_AI_PREVIEW_CAPTURE") {
            let name = if spatial { "ai-3d.png" } else { "ai-2d.png" };
            gpu.save_viewport_png(&frame.output, &std::path::PathBuf::from(dir).join(name))
                .unwrap();
        }
        let pixels = gpu.read_pixels(&frame.output).unwrap();
        assert!(
            pixels
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|c| c[1] > 150 && c[2] > 180)
                .count()
                > 100
        );
    }
}

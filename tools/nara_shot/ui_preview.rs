use nara_dev_capture::shot::{UiPreviewRequest, capture_ui_preview};
use nara_dev_protocol::ui_inspect::{UiPreviewDiagnostic, UiPreviewEvidence, UiPreviewReport};

fn capture(
    args: UiPreviewRequest,
    diagnostics: &mut Vec<UiPreviewDiagnostic>,
) -> Result<UiPreviewEvidence, u8> {
    capture_ui_preview(args, diagnostics).map_err(|error| error.record(diagnostics))
}
use std::process::ExitCode;

pub fn run(args: UiPreviewRequest, output: crate::args::OutputFormat) -> ExitCode {
    let mut diagnostics = Vec::new();
    let (ui_preview, code) = match capture(args, &mut diagnostics) {
        Ok(frame) => (Some(frame), 0),
        Err(code) => (None, code),
    };
    let report = UiPreviewReport {
        schema_version: 1,
        ok: ui_preview.is_some(),
        ui_preview,
        diagnostics,
    };
    if output.machine() {
        return crate::write_json(serde_json::to_value(report), code, output);
    }
    if let Some(frame) = report.ui_preview {
        println!(
            "Captured {} x {} ({} nodes) to {}.",
            frame.physical_width, frame.physical_height, frame.inspect.total_nodes, frame.out
        );
    }
    for error in report.diagnostics {
        eprintln!(
            "{}[{}]: {}",
            error.severity.name(),
            error.code,
            error.message
        );
    }
    ExitCode::from(code)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::CaptureSeverity;
    use std::{fs, path::Path};
    fn options(root: &Path) -> UiPreviewRequest {
        UiPreviewRequest {
            file: "panel.fret".into(),
            project: Some(root.into()),
            out: root.join("panel.png"),
            summary_only: true,
            options: nara_dev_capture::UiPreviewOptions {
                width: 101,
                height: 40,
                scale_factor: 1.5,
                ..Default::default()
            },
        }
    }

    #[test]
    fn invalid_material_missing_image_and_atlas_fail_before_gpu() {
        let dir = tempfile::tempdir().unwrap();
        for item in [
            r#"frame(w: 20px) @material("glow.ui.wgsl")"#,
            r#"sprite(w: 20px, h: 20px, texture: asset("missing.png"))"#,
            r#"sprite(w: 20px, h: 20px, texture: asset("missing.atlas.json/icon"))"#,
        ] {
            fs::write(
                dir.path().join("panel.fret"),
                format!("@fret(1)\nexport component Hud() {{\n{item}\n}}"),
            )
            .unwrap();
            let mut diagnostics = Vec::new();
            assert_eq!(
                capture(options(dir.path()), &mut diagnostics).unwrap_err(),
                1
            );
            assert!(
                diagnostics
                    .iter()
                    .any(|d| matches!(d.severity, CaptureSeverity::Error) && !d.message.is_empty())
            );
            assert!(!dir.path().join("panel.png").exists());
        }
    }

    #[test]
    fn traversal_is_rejected_even_for_an_existing_sibling() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project");
        fs::create_dir(&root).unwrap();
        fs::write(
            dir.path().join("panel.fret"),
            "@fret(1)\nexport component Hud() { frame() }",
        )
        .unwrap();
        let mut args = options(&root);
        args.file = "../panel.fret".into();
        let mut diagnostics = Vec::new();
        assert_eq!(capture(args, &mut diagnostics).unwrap_err(), 1);
        assert!(diagnostics.iter().any(|d| d.message.contains("traversal")));
    }

    #[test]
    fn all_compile_errors_retain_locations() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("panel.fret"),
            r#"@fret(1)
export component Hud() {
    col {
        text(missing_first)
        text(missing_second)
    }
}"#,
        )
        .unwrap();
        let mut diagnostics = Vec::new();
        assert_eq!(
            capture(options(dir.path()), &mut diagnostics).unwrap_err(),
            1
        );
        let errors: Vec<_> = diagnostics
            .iter()
            .filter(|d| matches!(d.severity, CaptureSeverity::Error))
            .collect();
        assert!(errors.len() >= 2, "{errors:?}");
        assert!(
            errors
                .iter()
                .all(|d| d.path.as_deref() == Some("panel.fret")
                    && d.line.is_some()
                    && d.column.is_some()
                    && !d.code.is_empty())
        );
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn local_image_and_atlas_render_real_pixels_at_fractional_dpi() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for (name, color) in [
            ("red.png", [255, 0, 0, 255]),
            ("green.png", [0, 255, 0, 255]),
        ] {
            image::save_buffer(
                root.join(name),
                &color.repeat(64),
                8,
                8,
                image::ColorType::Rgba8,
            )
            .unwrap();
        }
        fs::write(root.join("hud.atlas.json"),r#"{"frames":{"go":{"frame":{"x":0,"y":0,"w":8,"h":8}}},"meta":{"image":"green.png","size":{"w":8,"h":8}}}"#).unwrap();
        fs::write(
            root.join("panel.fret"),
            r#"@fret(1)
export component Hud() {
    row(w: 100px, h: 40px, aspect_ratio: 2) {
        sprite(w: 40px, h: 40px, texture: asset("red.png"))
        sprite(w: 40px, h: 40px, texture: asset("hud.atlas.json/go"))
    }
}"#,
        )
        .unwrap();
        let mut diagnostics = Vec::new();
        let result = capture(options(root), &mut diagnostics);
        let frame = result.unwrap_or_else(|code| panic!("exit {code}: {diagnostics:?}"));
        assert!(
            diagnostics
                .iter()
                .any(|d| matches!(d.severity, CaptureSeverity::Warning)
                    && d.path.as_deref() == Some("panel.fret")
                    && d.line.is_some()),
            "{diagnostics:?}"
        );
        assert_eq!(frame.physical_width, 152);
        assert!((frame.logical_width - 152. / 1.5).abs() < 0.001);
        assert!(frame.inspect.nodes.is_empty() && frame.inspect.total_nodes >= 3);
        let png = image::open(&frame.out).unwrap().into_rgba8();
        assert_eq!(png.get_pixel(30, 30).0, [255, 0, 0, 255]);
        assert_eq!(png.get_pixel(90, 30).0, [0, 255, 0, 255]);
        if let Some(dir) = std::env::var_os("NARA_UI_INSPECT_VISUAL_DIR") {
            fs::create_dir_all(&dir).unwrap();
            fs::copy(frame.out, Path::new(&dir).join("sprites.png")).unwrap();
        }
    }
}

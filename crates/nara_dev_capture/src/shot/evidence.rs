use std::{collections::BTreeMap, path::Path};

use image::{ExtendedColorType, RgbaImage};
use nara_dev_protocol::visual_verification::{
    Aov, CameraTarget, CaptureViewOutput, VisualProbe, validate_png_output,
};
use nara_ecs::World;
use nara_render_core::gpu::{Renderer, WgpuImageOutput};
use nara_render_core::{ExtractedView, RenderFramePacket, ViewDimension};

use crate::shot::{
    Options,
    aov::{self, CapturePass},
    camera::{self, CameraBinding},
    capture::CaptureError,
    diagnostic, gi, pixels, probes, readback,
    scene_meshes::{MaterialProbePass, SceneMeshes},
    som,
    wire::{
        CaptureAovEncoding, CaptureAovEvidence, CaptureDiagnostic, CaptureImageEvidence,
        CaptureMissingMatProbe, CaptureProbes, CaptureSeverity, CaptureSomMapping,
        CaptureViewEvidence, CaptureZfightProbe,
    },
};

// Each optional attachment contains one tightly packed 32-bit value per pixel.
// Validate before chunking or indexing by the primary view's dimensions.
fn validate_attachments(
    width: u32,
    height: u32,
    attachments: [Option<&[u8]>; 3],
) -> Result<(), CaptureError> {
    let bytes = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(4))
        .filter(|n| *n > 0)
        .ok_or(CaptureError::MissingOutput)?;
    if attachments
        .into_iter()
        .flatten()
        .any(|data| data.len() != bytes)
    {
        return Err(CaptureError::MissingOutput);
    }
    Ok(())
}

#[test]
fn optional_attachments_must_match_the_view_exactly() {
    assert!(validate_attachments(3, 1, [Some(&[0; 12]), None, None]).is_ok());
    for len in [0, 11, 13, 256] {
        assert!(validate_attachments(3, 1, [None, None, Some(&vec![0; len])]).is_err());
    }
    assert!(validate_attachments(u32::MAX, u32::MAX, [None; 3]).is_err());
}

pub struct SubmittedView<'a> {
    pub packet: &'a RenderFramePacket,
    pub shots: &'a std::collections::HashMap<nara_render_core::RenderViewId, camera::PbrShot>,
    pub binding: &'a CameraBinding,
    pub image: &'a WgpuImageOutput,
    pub draw_calls: u64,
}

pub struct ViewWriter<'a> {
    pub batch: Option<pixels::PngBatch>,
    pub options: &'a Options,
    pub protected: &'a [&'a Path],
    pub reference: Option<&'a RgbaImage>,
    pub world: &'a World,
    pub meshes: Option<&'a SceneMeshes>,
    pub som_mapping: &'a [CaptureSomMapping],
    pub diagnostics: &'a mut Vec<CaptureDiagnostic>,
}

impl ViewWriter<'_> {
    pub fn finish(self) -> Result<(), CaptureError> {
        if let Some(batch) = self.batch {
            batch
                .commit()
                .map_err(|err| CaptureError::Output(err.into()))?;
        }
        Ok(())
    }

    pub fn write(
        &mut self,
        index: usize,
        paths: &CaptureViewOutput,
        renderer: &mut Renderer,
        submitted: SubmittedView<'_>,
    ) -> Result<CaptureViewEvidence, CaptureError> {
        let view_index = index + 1;
        let [view] = submitted.packet.views() else {
            return Err(CaptureError::NoCamera(view_index));
        };
        let shot = submitted.shots.get(&view.id);
        let camera = camera::describe(self.world, view, shot, submitted.binding.override_pose)
            .ok_or(CaptureError::NoCamera(view_index))?;
        let gi_status = gi::view_status(
            renderer,
            self.options,
            self.world,
            view,
            shot,
            view_index,
            self.diagnostics,
        );
        let buffers = renderer
            .passes_mut()
            .post_process_mut::<CapturePass>(aov::PASS)
            .and_then(|pass| pass.take(submitted.packet.target()))
            .unwrap_or_default();
        let gpu = renderer.context();
        let texture = submitted
            .image
            .native_texture()
            .ok_or(CaptureError::MissingOutput)?;
        let mut rgba = readback::readback_rgba8(gpu, texture)?;
        let raw_depth = buffers
            .depth
            .map(|readback| readback.read(gpu))
            .transpose()?;
        let normals = buffers
            .normals
            .map(|readback| readback.read(gpu))
            .transpose()?;
        let ids = buffers
            .entity_ids
            .map(|readback| readback.read(gpu))
            .transpose()?;
        renderer.check_errors()?;
        validate_attachments(
            self.options.width,
            self.options.height,
            [raw_depth.as_deref(), normals.as_deref(), ids.as_deref()],
        )?;
        let depth = raw_depth.as_deref().map(probes::depth_values);

        pixels::convert_view(
            &mut rgba,
            self.options.width,
            self.options.height,
            self.options.conversion,
        )
        .map_err(|error| CaptureError::EmptyView(view_index, error))?;
        let comparison = (index == 0)
            .then_some(self.reference.zip(self.options.compare.as_deref()))
            .flatten()
            .map(|(reference, path)| pixels::compare(&rgba, reference, path, self.options.budget));
        if comparison.as_ref().is_some_and(|result| !result.passed) {
            self.diagnostics.push(diagnostic(
                "nara.shot.visual_mismatch",
                CaptureSeverity::Error,
                "The first view exceeds one or more configured visual tolerances.",
            ));
        }
        let probes = CaptureProbes {
            zfight: self
                .options
                .probes
                .contains(&VisualProbe::Zfight)
                .then(|| self.zfight(view, shot, depth.as_deref())),
            missing_mat: self
                .options
                .probes
                .contains(&VisualProbe::MissingMat)
                .then(|| {
                    renderer
                        .passes_mut()
                        .view_pass_mut::<MaterialProbePass>(view.pipeline(self.world))
                        .and_then(|pass| pass.take(submitted.packet.target()))
                        .unwrap_or_else(|| CaptureMissingMatProbe {
                            unavailable_reason: Some(
                                "material inspection requires a submitted 3D mesh view".into(),
                            ),
                            ..CaptureMissingMatProbe::default()
                        })
                }),
            luma_hist: self
                .options
                .probes
                .contains(&VisualProbe::LumaHist)
                .then(|| probes::luminance(&rgba)),
        };
        if let Some(report) = &probes.missing_mat
            && report.truncated
        {
            let omitted = report.omitted_findings();
            self.diagnostics.push(diagnostic(
                "nara.shot.material_findings_truncated",
                CaptureSeverity::Warning,
                &format!("View {view_index} retained {} material findings and omitted {omitted}. Mesh totals include all findings.", report.findings.len()),
            ));
        }
        let depth_png = paths
            .aovs
            .contains_key(&Aov::Depth)
            .then(|| depth.as_deref().map(probes::depth_png))
            .flatten();
        let mut aovs = BTreeMap::new();
        for (&aov, path) in &paths.aovs {
            let (bytes, format, encoding) = match aov {
                Aov::Depth => (
                    depth_png.as_deref(),
                    ExtendedColorType::L16,
                    CaptureAovEncoding::ReverseZUnorm16,
                ),
                Aov::Normal => (
                    normals.as_deref(),
                    ExtendedColorType::Rgba8,
                    CaptureAovEncoding::ViewNormalRgbAlpha,
                ),
                Aov::EntityId => (
                    ids.as_deref(),
                    ExtendedColorType::Rgba8,
                    CaptureAovEncoding::EntityIdLeRgba8,
                ),
            };
            let evidence = if let Some(bytes) = bytes {
                let depth_summary = (aov == Aov::Depth)
                    .then(|| {
                        depth
                            .as_deref()
                            .zip(raw_depth.as_deref())
                            .map(|(values, raw)| probes::depth_summary(values, raw))
                    })
                    .flatten();
                let (out, image_blake3) = self.publish(path, bytes, format, false)?;
                CaptureAovEvidence::Ready {
                    out,
                    image_blake3,
                    encoding,
                    depth: depth_summary,
                }
            } else {
                let reason = if view.dimension() == ViewDimension::TwoD {
                    "this AOV requires a 3D camera"
                } else {
                    "the submitted view did not publish the required 3D attachments"
                };
                self.diagnostics.push(diagnostic(
                    "nara.shot.aov_unavailable",
                    CaptureSeverity::Warning,
                    &format!("View {view_index}, {}: {reason}.", aov.name()),
                ));
                CaptureAovEvidence::Unavailable {
                    reason: reason.into(),
                }
            };
            aovs.insert(aov.name().into(), evidence);
        }
        let som_index = ids.as_deref().map_or_else(Vec::new, |pixels| {
            som::index(pixels, self.options.width, self.som_mapping)
        });
        let (out, image_blake3) = self.publish(
            &paths.out,
            &rgba,
            ExtendedColorType::Rgba8,
            self.options.strict,
        )?;
        Ok(CaptureViewEvidence {
            index: view_index as u32,
            selector: self.options.cameras.get(index).map(CameraTarget::argument),
            image: CaptureImageEvidence {
                out,
                image_blake3,
                camera,
                pixel_summary: pixels::summarize(&rgba),
                comparison,
            },
            draw_calls: submitted.draw_calls,
            aovs,
            som: buffers.som,
            som_index,
            probes,
            gi_status,
        })
    }

    fn zfight(
        &self,
        view: &ExtractedView,
        shot: Option<&camera::PbrShot>,
        depth: Option<&[f32]>,
    ) -> CaptureZfightProbe {
        let camera = shot.map(|shot| &shot.config);
        let geometry = self
            .meshes
            .and_then(|meshes| probes::coplanar(meshes, view));
        let depth = depth.zip(camera).map(|(values, camera)| {
            probes::depth_edges(
                values,
                self.options.width as usize,
                self.options.height as usize,
                camera.msaa.count(),
            )
        });
        let unavailable_reason = if camera.is_none() {
            Some("z-fighting inspection requires a 3D camera".into())
        } else if depth.is_none() {
            Some("the submitted view did not publish reverse-Z depth".into())
        } else {
            None
        };
        CaptureZfightProbe {
            geometry,
            depth,
            unavailable_reason,
        }
    }

    fn publish(
        &mut self,
        path: &Path,
        bytes: &[u8],
        format: ExtendedColorType,
        strict: bool,
    ) -> Result<(String, String), CaptureError> {
        let out = validate_png_output(path, self.protected)
            .map_err(|error| CaptureError::Output(error.into()))?;
        let hash = pixels::write_png(
            self.batch.as_mut(),
            &out,
            bytes,
            self.options.width,
            self.options.height,
            format,
            strict,
        )
        .map_err(|error| match error {
            pixels::PixelError::Io(_) => CaptureError::Output(error),
            _ if strict => CaptureError::Strict(error),
            _ => CaptureError::Output(error),
        })?;
        Ok((out.to_string_lossy().into_owned(), hash))
    }
}

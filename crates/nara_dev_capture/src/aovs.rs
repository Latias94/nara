use crate::{
    CaptureAovKind as Aov, CaptureError, ComposedContactSheet, ContactSheetTileInput,
    DiagnosticCameraSpec, DiagnosticProjection, FrozenCaptureSnapshot, SomCoverageStats,
    SomHitSummary, compose_contact_sheet,
    som::{self, Raster},
    why::Lens,
};
use nara_core::{Color, Mat3, Vec2};
use nara_ecs::{Entity, World};
use nara_render_core::{
    Extent2d, ExtractedView, ExtractedViews, PostProcessMode, RenderFrameBuilder,
    RenderFrameSourceGeneration, RenderImage2d, RenderImagePacket, RenderTarget, RenderViewId,
    ViewLoadOp, ViewMapping2d, ViewMapping3d, ViewPipelineId, ViewportRect,
    gpu::{FrameReadback, Renderer},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

#[derive(Debug, Clone)]
pub struct CapturePlan {
    pub cameras: Vec<DiagnosticCameraSpec>,
    pub aovs: BTreeSet<Aov>,
    /// None skips the sheet. The column count must otherwise be positive.
    pub contact_sheet_columns: Option<u32>,
}
impl CapturePlan {
    pub fn all(cameras: Vec<DiagnosticCameraSpec>) -> Self {
        Self {
            cameras,
            aovs: BTreeSet::from([Aov::Color, Aov::Depth, Aov::Normal, Aov::EntityId]),
            contact_sheet_columns: Some(4),
        }
    }
}
#[derive(Debug)]
pub struct CaptureBundle {
    pub views: Vec<CapturedView>,
    pub contact_sheet: Option<ComposedContactSheet>,
}
#[derive(Debug, PartialEq)]
pub struct CapturedView {
    pub camera: DiagnosticCameraSpec,
    /// Straight sRGB base color and display-ready diagnostic visualizations.
    pub rgba: BTreeMap<Aov, Vec<u8>>,
    /// Opaque and masked device depth, near = 0 and far = 1. Empty when omitted.
    pub depth: Vec<f32>,
    pub entity_ids: Vec<u32>,
    pub hits: Vec<SomHitSummary>,
    pub coverage: SomCoverageStats,
}

fn check(cancel: &AtomicBool) -> Result<(), CaptureError> {
    if cancel.load(Ordering::Acquire) {
        Err(CaptureError::Cancelled)
    } else {
        Ok(())
    }
}

/// The game renderer only lends its GPU. Pass registry, image pool, frame source,
/// camera IDs and histories belong exclusively to the diagnostic renderer.
pub fn capture_diagnostic_views(
    world: &World,
    renderer: &mut Renderer,
    snapshot: &FrozenCaptureSnapshot,
    plan: &CapturePlan,
    cancel: &AtomicBool,
) -> Result<CaptureBundle, CaptureError> {
    capture_with_progress(world, renderer, snapshot, plan, cancel, |_| {})
}

/// Calls the observer immediately after each GPU submission, before mapping buffers.
pub fn capture_with_progress(
    _world: &World,
    renderer: &mut Renderer,
    snapshot: &FrozenCaptureSnapshot,
    plan: &CapturePlan,
    cancel: &AtomicBool,
    mut submitted: impl FnMut(&DiagnosticCameraSpec),
) -> Result<CaptureBundle, CaptureError> {
    check(cancel)?;
    if plan.cameras.is_empty() || plan.aovs.is_empty() || plan.contact_sheet_columns == Some(0) {
        return Err(CaptureError::Invalid("empty capture plan"));
    }
    // The frame machinery also reads resources such as clear color and time. Do
    // not consult mutable game resources after extraction, even between calls.
    plan.preflight(snapshot, &renderer.context().device().limits())?;
    let isolated = World::new();
    let mut views = Vec::new();
    for camera in &plan.cameras {
        check(cancel)?;
        let lens = Lens::new(camera).ok_or(CaptureError::Invalid("invalid diagnostic camera"))?;
        let gpu = renderer.context();
        let extent = Extent2d {
            width: camera.width,
            height: camera.height,
        };
        if camera.width.max(camera.height) > gpu.device().limits().max_texture_dimension_2d {
            return Err(CaptureError::Invalid("target exceeds device limits"));
        }
        let viewport =
            ViewportRect::from_extent(extent).ok_or(CaptureError::Invalid("empty target"))?;
        let image =
            RenderImage2d::allocate_handle().map_err(|e| CaptureError::Setup(e.to_string()))?;
        let target = RenderImagePacket::new(image, extent)
            .map_err(|e| CaptureError::Setup(e.to_string()))?
            .with_post_process_mode(PostProcessMode::Disabled);
        let mapping = match camera.projection {
            DiagnosticProjection::Flat2d {
                center,
                half_extents,
            } => ViewMapping2d::from_orthographic_half_extents(
                Mat3::from_translation(Vec2::from_array(center)),
                Vec2::from_array(half_extents),
            )
            .ok_or(CaptureError::Invalid("invalid 2D mapping"))?
            .into(),
            _ => ViewMapping3d::new(lens.clip)
                .ok_or(CaptureError::Invalid("singular view"))?
                .into(),
        };
        let view = ExtractedView {
            id: RenderViewId::try_acquire().ok_or(CaptureError::Invalid("view IDs exhausted"))?,
            camera_entity: Entity::PLACEHOLDER,
            view_layers: nara_core::RenderLayerMask::from_bits(
                camera.layer_mask.unwrap_or(u64::MAX),
            ),
            target: RenderTarget::Image(image),
            viewport,
            mapping,
            order: 0,
            load: ViewLoadOp::Clear(Color::TRANSPARENT),
        };
        let pipeline = view.pipeline(&isolated);
        let mut extracted = ExtractedViews::default();
        extracted.push(view);
        let source = RenderFrameSourceGeneration::try_acquire()
            .ok_or(CaptureError::Invalid("frame IDs exhausted"))?;
        let mut builder = RenderFrameBuilder::new(source, 1, &extracted);
        builder.add_image(target);
        let frame = builder
            .build()
            .map_err(|e| CaptureError::Setup(e.to_string()))?;
        // Native wgpu validation scopes must be popped even on cancellation or setup failure.
        let result = nara_render_core::gpu::validate_custom_pipeline(
            gpu.device(),
            || -> Result<_, CaptureError> {
                let (pass, coverage) = Raster::prepare(
                    gpu.device(),
                    snapshot,
                    lens,
                    &plan.aovs,
                    wgpu::Extent3d {
                        width: camera.width,
                        height: camera.height,
                        depth_or_array_layers: 1,
                    },
                )?;
                let mut guard = DiagnosticFrame {
                    renderer: Renderer::new(gpu.clone()),
                    pipeline,
                    target,
                    world: &isolated,
                };
                guard
                    .renderer
                    .passes_mut()
                    .register_view_pass(pipeline, pass)?;
                check(cancel)?;
                let output = guard.renderer.render_frame(&isolated, &frame, &[])?;
                submitted(camera);
                check(cancel)?;
                let (_, color) = output
                    .images
                    .first()
                    .ok_or(CaptureError::Invalid("missing diagnostic output"))?;
                let pass = guard
                    .renderer
                    .passes_mut()
                    .view_pass_mut::<Raster>(pipeline)
                    .ok_or(CaptureError::Invalid("missing diagnostic pass"))?;
                let mut result = CapturedView {
                    camera: camera.clone(),
                    rgba: BTreeMap::new(),
                    depth: Vec::new(),
                    entity_ids: Vec::new(),
                    hits: Vec::new(),
                    coverage,
                };
                let mut read = FrameReadback::default();
                let timeout = Duration::from_secs(15);
                for &aov in &plan.aovs {
                    check(cancel)?;
                    let pixels = match aov {
                        Aov::Color => {
                            let mut pixels = read.read_image_rgba8(gpu, color, timeout)?;
                            for p in pixels.as_chunks_mut::<4>().0 {
                                let [r, g, b, a] = *p;
                                if a == 0 {
                                    *p = [0; 4]
                                } else if a < 255 {
                                    let c = Color::from_srgb_u8(r, g, b, a);
                                    *p = Color::rgba(c.r / c.a, c.g / c.a, c.b / c.a, c.a)
                                        .to_srgb_u8()
                                }
                            }
                            pixels
                        }
                        Aov::Normal => read.read_texture_rgba8(
                            gpu,
                            pass.normals
                                .as_ref()
                                .ok_or(CaptureError::Invalid("missing requested attachment"))?,
                            timeout,
                        )?,
                        Aov::Depth => {
                            let bytes = read.read_texture(gpu, &pass.depth, timeout)?;
                            result.depth = bytes
                                .as_chunks::<4>()
                                .0
                                .iter()
                                .copied()
                                .map(f32::from_le_bytes)
                                .collect();
                            result
                                .depth
                                .iter()
                                .flat_map(|&z| {
                                    let linear = match camera.projection {
                                        DiagnosticProjection::Perspective3d {
                                            near, far, ..
                                        } => near * z / (far - z * (far - near)),
                                        _ => z,
                                    };
                                    let v = ((1. - linear) * 255.).round() as u8;
                                    [v, v, v, 255]
                                })
                                .collect()
                        }
                        Aov::EntityId => {
                            let bytes = read.read_texture(
                                gpu,
                                pass.ids
                                    .as_ref()
                                    .ok_or(CaptureError::Invalid("missing requested attachment"))?,
                                timeout,
                            )?;
                            result.entity_ids = bytes
                                .as_chunks::<4>()
                                .0
                                .iter()
                                .copied()
                                .map(u32::from_le_bytes)
                                .collect();
                            result.hits =
                                som::summarize(snapshot, &mut result.entity_ids, camera.width);
                            result
                                .entity_ids
                                .iter()
                                .flat_map(|&id| {
                                    let [r, g, b, _] = id.wrapping_mul(0x9e3779b9).to_le_bytes();
                                    [r, g, b, 255]
                                })
                                .collect()
                        }
                    };
                    result.rgba.insert(aov, pixels);
                }
                Ok(result)
            },
        )??;
        views.push(result);
    }
    check(cancel)?;
    let contact_sheet = plan
        .contact_sheet_columns
        .map(|columns| {
            let tiles: Vec<_> = views
                .iter()
                .flat_map(|v| {
                    v.rgba
                        .iter()
                        .map(move |(&aov, rgba)| ContactSheetTileInput {
                            camera_name: &v.camera.name,
                            aov,
                            width: v.camera.width,
                            height: v.camera.height,
                            rgba,
                        })
                })
                .collect();
            compose_contact_sheet(&tiles, columns)
        })
        .transpose()?;
    check(cancel)?;
    Ok(CaptureBundle {
        views,
        contact_sheet,
    })
}
struct DiagnosticFrame<'a> {
    renderer: Renderer,
    pipeline: ViewPipelineId,
    target: RenderImagePacket,
    world: &'a World,
}
impl Drop for DiagnosticFrame<'_> {
    fn drop(&mut self) {
        self.renderer
            .on_image_invalidated(self.world, self.target.image());
        self.renderer.passes_mut().remove_view_pass(self.pipeline);
    }
}

impl CapturePlan {
    fn preflight(
        &self,
        snapshot: &FrozenCaptureSnapshot,
        limits: &wgpu::Limits,
    ) -> Result<(), CaptureError> {
        use crate::contact_sheet::{BORDER, HEADER};
        const CPU: u64 = 1024 * 1024 * 1024;
        const GPU: u64 = 512 * 1024 * 1024;
        const OVER: CaptureError = CaptureError::Invalid("diagnostic memory budget exceeded");
        let has = |a| u64::from(self.aovs.contains(&a));
        let layers = self.aovs.len() as u64;
        let mut resident = 0u64;
        let mut scratch = 0;
        let mut cell = [0u64; 2];
        for camera in &self.cameras {
            let lens =
                Lens::new(camera).ok_or(CaptureError::Invalid("invalid diagnostic camera"))?;
            if camera.width.max(camera.height) > limits.max_texture_dimension_2d {
                return Err(CaptureError::Invalid("target exceeds device limits"));
            }
            let (w, h) = (u64::from(camera.width), u64::from(camera.height));
            let plane = w
                .checked_mul(h)
                .and_then(|n| n.checked_mul(4))
                .ok_or(OVER)?;
            let read = (4 * w).next_multiple_of(256).checked_mul(h).ok_or(OVER)?;
            if read > limits.max_buffer_size || read > GPU {
                return Err(OVER);
            }
            let mut geometry = 0u64;
            let mut textures = 0u64;
            let mut images = std::collections::HashSet::new();
            for d in snapshot.draws.iter().filter(|d| lens.submitted(d)) {
                geometry = geometry
                    .checked_add(
                        (d.geometry.vertex_count() as u64)
                            .checked_mul(som::STRIDE)
                            .ok_or(OVER)?,
                    )
                    .ok_or(OVER)?;
                if let Some(img) = &d.surface.image
                    && images.insert((
                        img.content_hash(),
                        d.surface.sampler,
                        d.surface.alpha.is_blended(),
                    ))
                {
                    let e = img.extent();
                    if e.width.max(e.height) > limits.max_texture_dimension_2d {
                        return Err(OVER);
                    }
                    textures = textures
                        .checked_add(
                            (e.width as u64 * e.height as u64)
                                .checked_mul(8)
                                .ok_or(OVER)?,
                        )
                        .ok_or(OVER)?;
                }
            }
            // Scene color and depth testing are required by the renderer for every pass.
            let attachments = plane * (4 + has(Aov::Normal) + has(Aov::EntityId));
            if geometry > limits.max_buffer_size
                || geometry
                    .checked_add(textures)
                    .and_then(|n| n.checked_add(attachments + read))
                    .is_none_or(|n| n > GPU)
            {
                return Err(OVER);
            }
            resident = resident
                .checked_add(plane * (layers + has(Aov::Depth) + has(Aov::EntityId)))
                .ok_or(OVER)?;
            scratch = scratch.max(geometry + read + plane);
            if resident + scratch > CPU {
                return Err(OVER);
            }
            cell[0] = cell[0]
                .max(w)
                .max((camera.name.chars().count() as u64 + 12) * 6);
            cell[1] = cell[1].max(h);
        }
        if let Some(cols) = self.contact_sheet_columns {
            let n = (self.cameras.len() as u64)
                .checked_mul(layers)
                .ok_or(OVER)?;
            let cols = n.min(cols.into());
            if cols == 0 {
                return Err(OVER);
            }
            let dim = |size: u64, count: u64| {
                (size + u64::from(BORDER))
                    .checked_mul(count)
                    .and_then(|n| n.checked_add(BORDER.into()))
                    .ok_or(OVER)
            };
            let width = dim(cell[0], cols)?;
            let height = dim(cell[1] + u64::from(HEADER), n.div_ceil(cols))?;
            // RGBA sheet, encoder scratch and encoded PNG.
            if width
                .checked_mul(height)
                .and_then(|n| n.checked_mul(12))
                .is_none_or(|n| n > CPU - resident)
            {
                return Err(OVER);
            }
        }
        Ok(())
    }
}
#[test]
fn oversized_views_rejected_without_device() {
    let camera = DiagnosticCameraSpec {
        name: "large".into(),
        width: 4096,
        height: 4096,
        projection: DiagnosticProjection::Flat2d {
            center: [0.; 2],
            half_extents: [1.; 2],
        },
        position: [0.; 3],
        target: [0.; 3],
        up: [0., 1., 0.],
        layer_mask: None,
    };
    let snapshot = FrozenCaptureSnapshot::extract(&World::new(), 1);
    assert!(matches!(
        CapturePlan::all(vec![camera; 16]).preflight(&snapshot, &wgpu::Limits::default()),
        Err(CaptureError::Invalid("diagnostic memory budget exceeded"))
    ));
}

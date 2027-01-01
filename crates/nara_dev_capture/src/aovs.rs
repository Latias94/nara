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

fn perspective_depth(near: f32, far: f32, z: f32) -> f32 {
    if !near.is_finite() || !far.is_finite() || !z.is_finite() {
        return 1.0;
    }
    let z = z.clamp(0.0, 1.0);
    let numerator = near * z;
    let denom = far * (1.0 - z) + numerator;
    if denom == 0.0 || !denom.is_finite() {
        return z;
    }
    (numerator / denom).clamp(0.0, 1.0)
}

#[test]
fn perspective_depth_preserves_endpoints_at_extreme_far_near_ratios() {
    let depth = |z| perspective_depth(0.01, 1e6, z);
    assert_eq!(depth(1.0), 1.0);
    assert_eq!(depth(1.01), 1.0);
    assert_eq!(depth(-0.01), 0.0);
    assert!((depth(0.5) - 1e-8).abs() < 1e-14);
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
    let isolated = World::new();
    let mut hit_budget = plan.preflight(
        snapshot,
        &renderer.context().device().limits(),
        // Each diagnostic pass owns a fresh Renderer with the target's default ring.
        nara_render_core::gpu::RenderMemoryBudget::for_target(),
    )?;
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
                                        } => perspective_depth(near, far, z),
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
                            result.hits = som::summarize(
                                snapshot,
                                &mut result.entity_ids,
                                camera.width,
                                &mut hit_budget,
                            )?;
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
        budget: nara_render_core::gpu::RenderMemoryBudget,
    ) -> Result<u64, CaptureError> {
        use crate::contact_sheet::{BORDER, HEADER};
        const CPU: u64 = 1024 * 1024 * 1024;
        const GPU: u64 = 512 * 1024 * 1024;
        const OVER: CaptureError = CaptureError::Invalid("diagnostic memory budget exceeded");
        let has = |a| u64::from(self.aovs.contains(&a));
        let layers = self.aovs.len() as u64;
        let mut resident = 0u64;
        let mut hit_budget = 0u64;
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
            let mut submitted = 0u64;
            let mut max_hit = 0;
            let mut textures = 0u64;
            let mut images = std::collections::HashSet::new();
            for d in snapshot.draws.iter().filter(|d| lens.submitted(d)) {
                submitted += 1;
                max_hit = max_hit.max(som::hit_bytes(d));
                geometry = geometry
                    .checked_add(
                        (d.geometry.vertex_count() as u64)
                            .checked_mul(som::STRIDE)
                            .ok_or(OVER)?,
                    )
                    .ok_or(OVER)?;
                if images.insert(som::texture_key(&d.surface)) {
                    let Some(img) = &d.surface.image else {
                        textures = textures.checked_add(8).ok_or(OVER)?;
                        continue;
                    };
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
            let uploads = upload_bytes(geometry, limits.max_buffer_size, budget).ok_or(OVER)?;
            // Readback is submitted while the draw can still be in flight. Its buffers
            // and textures need not have been released when the copy buffer is allocated.
            let peak = uploads
                .checked_add(textures)
                .and_then(|n| n.checked_add(attachments))
                .ok_or(OVER)?;
            if peak.checked_add(read).is_none_or(|bytes| bytes > GPU) {
                return Err(OVER);
            }
            let entries = submitted.min(plane / 4) * has(Aov::EntityId);
            let hits = entries.checked_mul(max_hit).ok_or(OVER)?;
            hit_budget = hit_budget.checked_add(hits).ok_or(OVER)?;
            // Per-view camera, owned name and one small BTreeMap root for the AOVs.
            let metadata = size_of::<CapturedView>() as u64 + camera.name.len() as u64 + 1024;
            resident = resident
                .checked_add(plane * (layers + has(Aov::Depth) + has(Aov::EntityId)) + metadata)
                .and_then(|v| v.checked_add(hits))
                .ok_or(OVER)?;
            // BTreeMap key, value and node slack, including a partially filled root.
            scratch = scratch.max(geometry + read + plane + entries * 256 + 1024);
            if resident > CPU.saturating_sub(scratch) || scratch > CPU {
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
        Ok(hit_budget)
    }
}
// FrameRingBuffer reserves a staging/destination pair, rounded only for poolable requests.
fn upload_bytes(
    bytes: u64,
    limit: u64,
    budget: nara_render_core::gpu::RenderMemoryBudget,
) -> Option<u64> {
    if bytes > limit {
        return None;
    }
    if bytes != 0
        && bytes <= budget.resolved_frame_ring_max_single_bytes()
        && budget.resolved_frame_ring_max_slots() > 0
    {
        let pair = bytes
            .checked_next_power_of_two()?
            .min(limit - limit % wgpu::COPY_BUFFER_ALIGNMENT)
            .checked_mul(2)?;
        if pair <= budget.resolved_frame_ring_budget_bytes() {
            return Some(pair);
        }
    }
    bytes.checked_mul(2)
}
#[test]
fn geometry_peak_exceeds_budget_even_without_textures() {
    let pair = |bytes| {
        upload_bytes(
            bytes,
            1 << 30,
            nara_render_core::gpu::RenderMemoryBudget::for_target(),
        )
        .unwrap()
    };
    assert_eq!(pair(192 << 20), 384 << 20);
    assert!(pair(192 << 20) + 4 * 3072 * 3072 * 4 > 512 << 20);
    assert_eq!(pair(192), 512);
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
        CapturePlan::all(vec![camera; 16]).preflight(
            &snapshot,
            &wgpu::Limits::default(),
            nara_render_core::gpu::RenderMemoryBudget::for_target()
        ),
        Err(CaptureError::Invalid("diagnostic memory budget exceeded"))
    ));
}

#[cfg(all(test, feature = "3d"))]
#[test]
fn retained_hits_exceed_budget_across_views() {
    use nara_render_data_3d::{MultiMesh3d, MultiMesh3dInstance, MultiMesh3dInstances};
    use nara_scene::{EntityIdentity, spatial::GlobalTransform};
    let mut world = World::new();
    world.spawn((
        EntityIdentity("b77b1875-a263-4fd1-b493-c73b4c69104a".parse().unwrap()),
        GlobalTransform::default(),
        MultiMesh3d::from_mesh(
            nara_render_3d::geometry::cuboid(nara_core::Vec3::ONE).unwrap(),
            MultiMesh3dInstances::new(vec![MultiMesh3dInstance::default(); 4096]).unwrap(),
        ),
    ));
    let mut snapshot = FrozenCaptureSnapshot::extract(&world, 1);
    for d in &mut snapshot.draws {
        d.name = Some("x".repeat(4096));
    }
    let camera = DiagnosticCameraSpec {
        name: "many".into(),
        width: 64,
        height: 64,
        projection: DiagnosticProjection::Perspective3d {
            fov_y_degrees: 90.,
            near: 1.,
            far: 10.,
        },
        position: [0., 0., 4.],
        target: [0.; 3],
        up: [0., 1., 0.],
        layer_mask: None,
    };
    let mut plan = CapturePlan {
        cameras: vec![camera.clone()],
        aovs: BTreeSet::from([Aov::EntityId]),
        contact_sheet_columns: None,
    };
    let check = |p: &CapturePlan| {
        p.preflight(
            &snapshot,
            &wgpu::Limits::default(),
            nara_render_core::gpu::RenderMemoryBudget::for_target(),
        )
    };
    assert!(check(&plan).unwrap() > 4096 * 100);
    plan.cameras = vec![camera; 128];
    assert!(matches!(
        check(&plan),
        Err(CaptureError::Invalid("diagnostic memory budget exceeded"))
    ));
}

#[cfg(all(test, feature = "3d"))]
#[test]
fn million_triangle_upload_rejects_3072_view_without_a_device() {
    use nara_asset::model::MeshAsset;
    use nara_core::Vec3;
    use nara_render_data_3d::{MultiMesh3d, MultiMesh3dInstance, MultiMesh3dInstances};
    use nara_scene::spatial::GlobalTransform;
    let mesh = MeshAsset::new(
        vec![Vec3::ZERO, Vec3::X, Vec3::Y],
        [0, 1, 2].repeat(1024),
        Default::default(),
    )
    .unwrap();
    let mut world = World::new();
    world.spawn((
        GlobalTransform::default(),
        MultiMesh3d::from_mesh(
            mesh,
            MultiMesh3dInstances::new(vec![MultiMesh3dInstance::default(); 1024]).unwrap(),
        ),
    ));
    let mut snapshot = FrozenCaptureSnapshot::extract(&world, 1);
    assert_eq!(
        snapshot
            .draws
            .iter()
            .map(|d| d.geometry.vertex_count())
            .sum::<usize>(),
        3 * 1_048_576
    );
    let mut plan = CapturePlan {
        cameras: vec![DiagnosticCameraSpec {
            name: "geometry".into(),
            width: 3072,
            height: 3072,
            projection: DiagnosticProjection::Perspective3d {
                fov_y_degrees: 90.,
                near: 1.,
                far: 10.,
            },
            position: [0., 0., 4.],
            target: [0.; 3],
            up: [0., 1., 0.],
            layer_mask: None,
        }],
        aovs: BTreeSet::from([Aov::Normal, Aov::EntityId]),
        contact_sheet_columns: None,
    };
    let check = |p: &CapturePlan, snapshot: &FrozenCaptureSnapshot| {
        p.preflight(
            snapshot,
            &wgpu::Limits::default(),
            nara_render_core::gpu::RenderMemoryBudget::for_target(),
        )
    };
    assert!(matches!(
        check(&plan, &snapshot),
        Err(CaptureError::Invalid("diagnostic memory budget exceeded"))
    ));
    plan.cameras[0].width = 1024;
    plan.cameras[0].height = 1024;
    assert!(check(&plan, &snapshot).is_ok());

    use nara_asset::{
        AlphaMode, BlendMode,
        image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat},
    };
    let texture = std::sync::Arc::new(
        ImageAsset::new(
            ImageExtent::new(1024, 1024),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            vec![255; 4 * 1024 * 1024],
        )
        .unwrap(),
    );
    for draw in &mut snapshot.draws {
        draw.surface.image = Some(texture.clone());
        draw.surface.alpha = AlphaMode::Blend(BlendMode::Straight);
    }
    // 384 MiB in uploads, 118.125 MiB in attachments and readback, 8 MiB per phase.
    plan.cameras[0].width = 2048;
    plan.cameras[0].height = 2160;
    assert!(check(&plan, &snapshot).is_ok());
    snapshot.draws[0].surface.alpha = AlphaMode::Blend(BlendMode::Additive);
    assert!(matches!(
        check(&plan, &snapshot),
        Err(CaptureError::Invalid("diagnostic memory budget exceeded"))
    ));
}

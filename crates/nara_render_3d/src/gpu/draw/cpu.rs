//! CPU visibility fallback uses the same vertex input as GPU compaction. No
//! indirect draw capability is needed for a regular indexed instanced draw.
use super::*;
use crate::gpu::{
    frame::PbrViewGroups,
    instances::{Draw, InstanceTable},
};
use nara_core::Aabb3d;

pub(in crate::gpu) fn supports_cpu_lod(table: &InstanceTable, draw: &Draw) -> bool {
    draw.multi
        .is_some_and(|m| !m.skinned && (m.lod_count > 0 || m.max_distance > 0.))
        && !draw.route.scene_color
        && table.materials.get(draw.material).alpha.blend().is_none()
        && draw.mesh.0.attributes().skin.is_none()
        && draw.mesh.0.morph_targets().is_empty()
        && !draw.mesh.0.indices().is_empty()
}

impl DrawPass {
    pub(in crate::gpu) fn cpu_slots(self, scene: &Scene, draw: &Draw) -> bool {
        matches!(
            self,
            Self::Scene(..)
                | Self::Depth(_, false)
                | Self::Motion(_, false)
                | Self::SurfaceReplay(..)
                | Self::MToonOutline(_, _, DrawLayer::Opaque)
                | Self::XRaySilhouette(..)
                | Self::BloomMask(..)
        ) && supports_cpu_lod(scene.instances, draw)
    }
}

type Choices = [Option<(usize, f32)>; 2];

#[derive(Clone, Copy)]
struct Sample {
    layout: (u64, usize, f32),
    distance: f32,
    choices: Choices,
}

/// A direct view and its depth, motion and presentation replays share one selection.
#[derive(Default)]
pub(in crate::gpu) struct LodHistory {
    view: Option<(nara_render_core::RenderViewId, Option<u64>)>,
    samples: std::collections::HashMap<(nara_ecs::Entity, usize), Sample>,
    scratch: std::collections::HashMap<(nara_ecs::Entity, usize), Sample>,
}

impl LodHistory {
    pub(in crate::gpu) fn prepare(
        &mut self,
        id: (nara_render_core::RenderViewId, Option<u64>),
        table: &InstanceTable,
        view: &crate::gpu::batch::ViewBatches,
        indices: &[u32],
        presentation: bool,
    ) {
        if self.view.replace(id) != Some(id) {
            self.samples.clear();
        }
        let mut next = std::mem::take(&mut self.scratch);
        next.clear();
        for batch in view
            .opaque()
            .iter()
            .filter(|batch| presentation || batch.indirect.is_none())
            .chain(view.xray_silhouettes.iter())
        {
            if !table.draws[batch.draw]
                .multi
                .is_some_and(|m| m.lod_count > 0 || m.max_distance > 0.)
            {
                continue;
            }
            for &slot in batch.slots(indices) {
                let draw = &table.draws[slot as usize];
                let Some(ordinal) = draw.instance_ordinal() else {
                    continue;
                };
                let Some(bounds) = draw.effective_bounds(&view.cull, view.camera.forward) else {
                    continue;
                };
                if !view.cull.frustum.intersects_aabb(bounds) {
                    continue;
                }
                let key = (draw.entity, ordinal);
                next.entry(key)
                    .or_insert_with(|| sample(table, draw, bounds, view, self.samples.get(&key)));
            }
        }
        self.scratch = std::mem::replace(&mut self.samples, next);
        self.scratch.clear();
    }
}

/// Signed fade uses positive for the outgoing mesh and negative for the incoming mesh.
pub(in crate::gpu) fn selection(
    table: &InstanceTable,
    draw: &Draw,
    bounds: Option<Aabb3d>,
    view: &crate::gpu::batch::ViewBatches,
) -> Choices {
    let (Some(ordinal), Some(bounds)) = (draw.instance_ordinal(), bounds) else {
        return [Some((0, 0.)), None];
    };
    view.lod_history
        .samples
        .get(&(draw.entity, ordinal))
        .map_or_else(
            || sample(table, draw, bounds, view, None).choices,
            |s| s.choices,
        )
}

fn sample(
    table: &InstanceTable,
    draw: &Draw,
    bounds: Aabb3d,
    view: &crate::gpu::batch::ViewBatches,
    previous: Option<&Sample>,
) -> Sample {
    let clip = view.cull.clip;
    let center = bounds.min() * 0.5 + bounds.max() * 0.5;
    let d = center.length();
    let (margin, width, generation) = table.multi_lod_params(draw.entity);
    let layout = (generation, view.lod_limit(draw), view.max_distance(draw));
    let previous = previous.filter(|s| s.layout == layout && margin > 0.);
    let distance = previous
        .filter(|_| width > 0.)
        .map_or(d, |s| s.distance.clamp((d - margin).max(0.), d + margin));
    let proj_scale = bounds.size().length() * clip.row(1).truncate().length() * 0.5;
    let footprint = proj_scale / (clip * center.extend(1.)).w.max(1e-6);
    let ortho = clip.row(3).truncate().length_squared() <= 1e-12;
    let mut weights = [0.; 4];
    let mut remaining = 1.;
    let mut n = 0;
    for level in table.multi_lods(draw.entity).take(view.lod_limit(draw)) {
        let [min, fraction] = level.transition;
        let t = if width == 0. {
            let (threshold, limit) = if let Some(last) = previous {
                let beyond = last.choices[0].is_some_and(|(lod, _)| lod > n);
                let scale = if ortho { 1. } else { 1. + margin / min.max(1.) };
                if beyond {
                    ((min - margin).max(0.), fraction * scale)
                } else {
                    (min + margin, fraction / scale)
                }
            } else {
                (min, fraction)
            };
            remaining * f32::from(d >= threshold && footprint <= limit)
        } else if ortho && footprint > fraction {
            0.
        } else {
            let projected = if ortho {
                0.
            } else if d > 1e-4 {
                d * (footprint / fraction.max(1e-6))
            } else {
                proj_scale / fraction.max(1e-6)
            };
            let c = min.max(projected);
            let start = c - width.min(c) * 0.5;
            ((distance - start) / (c + width * 0.5 - start).max(1e-6)).clamp(0., remaining)
        };
        weights[n] = remaining - t;
        remaining = t;
        n += 1;
    }
    weights[n] = remaining;
    Sample {
        layout,
        distance,
        choices: dominant_pair(weights, n, distance, layout.2, width),
    }
}

fn dominant_pair(
    weights: [f32; 4],
    n: usize,
    distance: f32,
    max: f32,
    width: f32,
) -> [Option<(usize, f32)>; 2] {
    let (mut a, mut b) = (0, 1);
    for i in 2..=n {
        if weights[i] >= weights[a].min(weights[b]) {
            if weights[b] > weights[a] {
                a = b;
            }
            b = i;
        }
    }
    let quantize = |t: f32| (t.clamp(0., 1.) * 65535.).round_ties_even() / 65535.;
    if max > 0. {
        let q = if width > 0. {
            let start = max - width.min(max) * 0.5;
            quantize((distance - start) / (max + width * 0.5 - start).max(1e-6))
        } else {
            f32::from(distance >= max)
        };
        if q == 1. {
            return [None, None];
        }
        if q > 0. {
            return [Some((if weights[b] > weights[a] { b } else { a }, q)), None];
        }
    }
    let q = quantize(weights[b] / (weights[a] + weights[b]));
    if q == 1. {
        return [Some((b, 0.)), None];
    }
    [Some((a, q)), (q > 0.).then_some((b, -q))]
}

#[derive(Default)]
pub(in crate::gpu) struct CpuSlotsScratch {
    grouped: [Vec<[u32; 4]>; 4],
    rows: Vec<[u32; 4]>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(in crate::gpu) struct CpuSlotsKey {
    pub(super) batch_draw: usize,
    pub(super) instances_start: u32,
    pub(super) instances_end: u32,
    pub(super) surface_overrides: [u32; 4],
}

#[derive(Clone)]
pub(in crate::gpu) struct CpuSlots {
    buffer: Option<(wgpu::Buffer, Range<u64>)>,
    ranges: [Range<u32>; 4],
}

fn upload(
    context: &mut RenderPassContext<'_>,
    rows: &[[u32; 4]],
) -> GpuResult<(wgpu::Buffer, Range<u64>)> {
    let bytes: &[u8] = bytemuck::cast_slice(rows);
    if bytes.len() as u64 > context.device.limits().max_buffer_size {
        return Err(WgpuRenderError::Capacity("3D direct LOD slots"));
    }
    context.upload_buffer_range(
        "nara_3d_direct_lod_slots",
        wgpu::BufferUsages::VERTEX,
        bytes,
    )
}

impl CpuSlots {
    pub(super) fn camera_filtered(
        context: &mut RenderPassContext<'_>,
        scratch: &mut CpuSlotsScratch,
        record: ViewRecord<'_>,
        batch: &DrawBatch,
        command: &DrawCommand,
        keep: impl Fn(u32) -> bool,
    ) -> GpuResult<Self> {
        for group in &mut scratch.grouped {
            group.clear();
        }
        let table = &record.scene.instances;
        let view = record.batches;
        for (instance, &slot) in batch
            .instances
            .clone()
            .zip(batch.slots(record.draw_indices))
        {
            if !keep(slot) {
                continue;
            }
            let draw = &table.draws[slot as usize];
            let bounds = draw.effective_bounds(&view.cull, view.camera.forward);
            for (level, fade) in selection(table, draw, bounds, view).into_iter().flatten() {
                scratch.grouped[level].push([
                    slot,
                    instance,
                    fade.to_bits(),
                    command.surface_override(level),
                ]);
            }
        }
        scratch.rows.clear();
        let ranges = std::array::from_fn(|level| {
            let start = scratch.rows.len() as u32;
            scratch.rows.extend_from_slice(&scratch.grouped[level]);
            start..scratch.rows.len() as u32
        });
        Ok(Self {
            buffer: (!scratch.rows.is_empty())
                .then(|| upload(context, &scratch.rows))
                .transpose()?,
            ranges,
        })
    }
    pub(in crate::gpu) fn draw<'a>(
        &'a self,
        command: &'a DrawCommand,
        state: &mut DrawState<'a>,
        pass: &mut wgpu::RenderPass<'_>,
        base: &nara_asset::model::MeshAsset,
        views: &PbrViewGroups,
    ) -> GpuResult<usize> {
        let Some((buffer, range_bytes)) = &self.buffer else {
            return Ok(0);
        };
        let mut count = 0;
        for (level, range) in self
            .ranges
            .iter()
            .enumerate()
            .filter(|(_, r)| !r.is_empty())
        {
            let Some(view_key) = command.view(level) else {
                continue;
            };
            state.bind_view(pass, views, view_key)?;
            if !command.bind_mesh_level(state, pass, level, None) {
                continue;
            }
            state.bind_indirect_slots_slice(pass, buffer, range_bytes.clone());
            for indices in index_ranges(command.geometry(level).map_or(base, |(_, mesh)| &mesh.0)) {
                pass.draw_indexed(indices, 0, range.clone());
                count += 1;
            }
        }
        command.unbind_aux(pass);
        state.stats.direct_draw_calls += count;
        Ok(count)
    }
}

#[test]
fn terminal_fade_quantizes_endpoints_and_never_emits_three_levels() {
    let lone = [1., 0., 0., 0.];
    assert_eq!(dominant_pair(lone, 0, 9., 10., 2.), [Some((0, 0.)), None]);
    assert_eq!(
        dominant_pair(lone, 0, 10., 10., 2.),
        [Some((0, 32768. / 65535.)), None]
    );
    assert_eq!(dominant_pair(lone, 0, 11., 10., 2.), [None, None]);
    assert_eq!(dominant_pair(lone, 0, 10., 10., 0.), [None, None]);
    assert_eq!(
        dominant_pair([0.4, 0.1, 0.1, 0.4], 3, 10., 0., 2.).map(|p| p.unwrap().0),
        [0, 3]
    );
    // Large fade width relative to max_distance must clamp the fade start cleanly,
    // never pre-fading an instance right at the camera (distance == 0).
    assert_eq!(dominant_pair(lone, 0, 0., 5., 20.), [Some((0, 0.)), None]);
    assert_eq!(dominant_pair(lone, 0, 2.5, 5., 20.), [Some((0, 0.)), None]);
    assert_eq!(dominant_pair(lone, 0, 15., 5., 20.), [None, None]);
}

pub(super) struct ShadowSlots {
    indices: Vec<u32>,
    buffer: wgpu::Buffer,
    range: Range<u64>,
}
impl ShadowSlots {
    pub(super) fn new(
        context: &mut RenderPassContext<'_>,
        scratch: &mut CpuSlotsScratch,
        slots: &[usize],
        surface: u32,
    ) -> GpuResult<Self> {
        if slots.is_empty() {
            return Err(WgpuRenderError::Validation(
                "direct shadow MultiMesh slots must be nonempty".into(),
            ));
        }
        let mut indices: Vec<u32> = slots.iter().map(|&slot| slot as u32).collect();
        indices.sort_unstable();
        scratch.rows.clear();
        scratch
            .rows
            .extend(indices.iter().map(|&slot| [slot, 0, 0, surface]));
        let (buffer, range) = upload(context, &scratch.rows)?;
        Ok(Self {
            indices,
            buffer,
            range,
        })
    }

    pub(super) fn resolve_range(&self, range: Range<u32>) -> GpuResult<Range<u32>> {
        let start = self.indices.partition_point(|&index| index < range.start);
        let len = range.len();
        let end = start
            .checked_add(len)
            .filter(|&end| end <= self.indices.len());
        let valid = end.is_some_and(|end| {
            self.indices[start..end]
                .iter()
                .enumerate()
                .all(|(offset, &slot)| slot == range.start + offset as u32)
        });
        if !valid {
            return Err(WgpuRenderError::Validation(format!(
                "direct shadow slot range {range:?} outside prepared MultiMesh shadow slots"
            )));
        }
        let start = start as u32;
        Ok(start..start + len as u32)
    }
}
impl DrawCommand {
    pub(in crate::gpu) fn direct_shadow_range<'a>(
        &'a self,
        state: &mut DrawState<'a>,
        pass: &mut wgpu::RenderPass<'_>,
        level: usize,
        range: Range<u32>,
    ) -> GpuResult<Range<u32>> {
        if let Some(slots) = self.level(level).and_then(|l| l.direct_shadow.as_ref()) {
            let resolved = slots.resolve_range(range)?;
            state.bind_indirect_slots_slice(pass, &slots.buffer, slots.range.clone());
            Ok(resolved)
        } else {
            state.clear_indirect_slots(pass);
            Ok(range)
        }
    }
}

#[cfg(all(test, not(target_family = "wasm")))]
mod cpu_slot_tests {
    use super::*;
    use nara_asset::{
        AssetSlot,
        model::{Material3dAsset, Material3dDescriptor},
    };
    use nara_core::{Affine3A, Color, Mat4, Quat, Vec2, Vec3};
    use nara_ecs::World;
    use nara_render_core::{
        Extent2d, ExtractedView, ExtractedViews, RenderFrameBuilder, RenderFrameSourceGeneration,
        RenderImage2d, RenderImagePacket, RenderTarget, RenderViewId, ViewLoadOp, ViewportRect,
        gpu::{GpuFrameResources, RenderTargetView, Renderer, WgpuNativeWorkStats},
    };
    use nara_render_data_3d::{
        MultiMesh3d, MultiMesh3dInstance, MultiMesh3dInstances, MultiMeshLod3d,
        OcclusionFadeViewPolicy, ViewOcclusionFades3d,
    };
    use nara_scene::spatial::{GlobalTransform, InheritedVisibility, Transform};
    use std::sync::Arc;

    #[test]
    fn shadow_slots_suballocate_ring_resolve_view_faded_ranges_and_reject_oob() {
        let gpu = crate::gpu::gpu_driven::noop_gpu(None);
        let mut resources = GpuFrameResources::new(&gpu);
        let mut work = WgpuNativeWorkStats::default();
        let extent = Extent2d::new(8, 8).unwrap();
        let tex = gpu.device().create_texture(&wgpu::TextureDescriptor {
            label: Some("test_target"),
            size: wgpu::Extent3d {
                width: 8,
                height: 8,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        let view = tex.create_view(&Default::default());
        let image = RenderImage2d::allocate_handle().unwrap();
        let views = ExtractedViews::default();
        let mut builder = RenderFrameBuilder::new(
            RenderFrameSourceGeneration::try_acquire().unwrap(),
            1,
            &views,
        );
        builder.add_image(RenderImagePacket::new(image, extent).unwrap());
        let packet = builder.build().unwrap().packets()[0].clone();
        let mut encoder = gpu.device().create_command_encoder(&Default::default());
        let mut ctx = RenderPassContext::new(
            &gpu,
            &mut encoder,
            RenderTargetView {
                view: &view,
                extent,
                format: wgpu::TextureFormat::Rgba8Unorm,
            },
            &packet,
            &mut work,
            &mut resources,
        );
        let mut scratch = CpuSlotsScratch::default();
        // Two ShadowSlots allocations pack into one shared FrameRingBuffer vertex arena.
        let a = ShadowSlots::new(&mut ctx, &mut scratch, &[12, 13, 14], 7).unwrap();
        let b = ShadowSlots::new(&mut ctx, &mut scratch, &[20, 21], 9).unwrap();
        assert_eq!(a.buffer, b.buffer);
        assert_eq!(a.range, 0..48);
        assert_eq!(b.range, 48..80);
        // Valid view-resolved suffix ranges map cleanly into 0..len.
        assert_eq!(a.resolve_range(12..15).unwrap(), 0..3);
        assert_eq!(a.resolve_range(13..15).unwrap(), 1..3);
        // Unfiltered base slots (0..3) are rejected with a typed validation error rather than
        // issuing an out-of-bounds vertex draw.
        assert!(matches!(
            a.resolve_range(0..3),
            Err(WgpuRenderError::Validation(_))
        ));
        assert!(matches!(
            a.resolve_range(14..16),
            Err(WgpuRenderError::Validation(_))
        ));
    }

    #[test]
    fn direct_shadow_multimesh_per_lod_override_with_view_occlusion_fades() {
        let gpu = crate::gpu::gpu_driven::noop_gpu(None);
        let mut world = World::new();
        // Force direct shadows so ShadowSlots::new & direct_shadow_range are exercised.
        world.insert_resource(
            crate::GpuDrivenConfig::new(nara_render_core::gpu::GpuDrivenMode::CpuDirect)
                .with_shadow_indirect(false),
        );
        let mesh0 = crate::geometry::quad(Vec2::ONE).unwrap();
        let mesh1 = crate::geometry::quad(Vec2::splat(0.5)).unwrap();
        let mat0 = Arc::new(Material3dAsset::new(Material3dDescriptor::default()).unwrap());
        let mat1 = Arc::new(
            Material3dAsset::new(Material3dDescriptor {
                base_color: Color::rgb(0.2, 0.8, 0.3),
                ..Default::default()
            })
            .unwrap(),
        );
        let instances = MultiMesh3dInstances::new(
            (0..4)
                .map(|i| MultiMesh3dInstance {
                    transform: Affine3A::from_translation(Vec3::new(i as f32 * 0.5, 0.0, -10.0)),
                    ..Default::default()
                })
                .collect::<Vec<_>>(),
        )
        .unwrap();
        let mut multi = MultiMesh3d::from_mesh(mesh0, instances);
        multi.material = Some(AssetSlot::inline(mat0));
        multi.lods.push(MultiMeshLod3d {
            mesh: AssetSlot::inline(mesh1),
            material: Some(AssetSlot::inline(mat1)),
            min_distance: 1.0,
            max_screen_fraction: None,
        });
        let host = world
            .spawn((
                multi,
                GlobalTransform::IDENTITY,
                InheritedVisibility::VISIBLE,
            ))
            .id();
        world.spawn((
            crate::DirectionalLight {
                shadows_enabled: true,
                ..Default::default()
            },
            GlobalTransform::from_transform(Transform::from_rotation(Quat::from_rotation_x(-0.8))),
            InheritedVisibility::VISIBLE,
        ));
        let camera = world
            .spawn((
                crate::Camera::pbr_3d(),
                GlobalTransform::IDENTITY,
                InheritedVisibility::VISIBLE,
            ))
            .id();

        let extent = Extent2d::new(64, 64).unwrap();
        let viewport = ViewportRect::from_extent(extent).unwrap();
        let image = RenderImage2d::allocate_handle().unwrap();
        let view_id = RenderViewId::try_acquire().unwrap();
        let mut fades = ViewOcclusionFades3d::default();
        fades.set_view_fade(view_id, host, 0.5);
        fades.set_view_policy(
            view_id,
            OcclusionFadeViewPolicy {
                affect_shadows: true,
                ..Default::default()
            },
        );
        world.insert_resource(fades);

        let mut views = ExtractedViews::default();
        views.push(ExtractedView {
            view_layers: Default::default(),
            id: view_id,
            camera_entity: camera,
            target: RenderTarget::Image(image),
            viewport,
            mapping: crate::CameraProjection::default()
                .view_mapping(Mat4::IDENTITY, viewport)
                .unwrap()
                .into(),
            order: 0,
            load: ViewLoadOp::Clear(Color::BLACK),
        });
        let mut builder = RenderFrameBuilder::new(
            RenderFrameSourceGeneration::try_acquire().unwrap(),
            1,
            &views,
        );
        builder.add_image(RenderImagePacket::new(image, extent).unwrap());
        let frame = builder.build().unwrap();

        let mut renderer = Renderer::new(gpu);
        crate::Gpu3dPass::default()
            .register(renderer.passes_mut())
            .unwrap();
        renderer.render_frame(&world, &frame, &[]).unwrap();

        let pass = renderer
            .passes_mut()
            .view_pass_mut::<crate::Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
            .unwrap();
        assert!(pass.scene.instances.has_shadow_fades(view_id));
        let base_draw = pass
            .scene
            .instances
            .draws
            .iter()
            .find(|d| d.entity == host)
            .unwrap();
        let unfiltered = pass.scene.instances.multi_slots(base_draw);
        let faded = pass.scene.instances.view_slots(view_id, unfiltered, true);
        assert_ne!(unfiltered, faded);
        assert!(faded.iter().all(|&s| s >= pass.scene.instances.order.len()));
    }

    #[test]
    fn lod_history_double_buffering_reuses_scratch_capacity() {
        let mut history = LodHistory::default();
        let entity = nara_ecs::Entity::from_bits(1);
        let sample = Sample {
            layout: (1, 3, 0.0),
            distance: 5.0,
            choices: [Some((0, 0.0)), None],
        };
        history.samples.insert((entity, 0), sample);
        history.scratch.reserve(16);
        let scratch_cap = history.scratch.capacity();
        assert!(scratch_cap >= 16);

        let id = (RenderViewId::try_acquire().unwrap(), None);
        history.view = Some(id);
        let table = InstanceTable::default();
        let extent = Extent2d::new(32, 32).unwrap();
        let viewport = ViewportRect::from_extent(extent).unwrap();
        let mapping = crate::CameraProjection::default()
            .view_mapping(Mat4::IDENTITY, viewport)
            .unwrap();
        let camera = crate::gpu::scene::ViewGeometry::new(mapping).unwrap();
        let cull = crate::gpu::batch::RelativeViewCull::new(camera, viewport, None, None).unwrap();
        let mut draws = crate::gpu::batch::ViewDraws::default();
        let image = RenderImage2d::allocate_handle().unwrap();
        let mut views = ExtractedViews::default();
        views.push(ExtractedView {
            view_layers: Default::default(),
            id: id.0,
            camera_entity: entity,
            target: RenderTarget::Image(image),
            viewport,
            mapping: mapping.into(),
            order: 0,
            load: ViewLoadOp::Clear(Color::BLACK),
        });
        let packet = nara_render_core::build_image_render_frame_packet(
            RenderFrameSourceGeneration::try_acquire().unwrap(),
            1,
            &views,
            RenderImagePacket::new(image, extent).unwrap(),
        )
        .unwrap()
        .unwrap();
        let scene_world = crate::gpu::scene::SceneWorld::default();
        let captured = crate::gpu::scene::CapturedScene::default();
        draws.prepare(&scene_world.view(&captured), &packet, None, 0.0);
        let _ = cull;
        if let Ok(vb) = draws.view(id.0) {
            history.prepare(id, &table, vb, &draws.instances, false);
            assert!(history.samples.capacity() >= scratch_cap);
            assert!(history.scratch.capacity() > 0);
        }
    }
}

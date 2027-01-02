//! CPU visibility fallback uses the same vertex input as GPU compaction. No
//! indirect draw capability is needed for a regular indexed instanced draw.
use super::*;
use crate::gpu::{
    frame::PbrViewGroups,
    instances::{Draw, InstanceTable},
};
use nara_core::Aabb3d;
use wgpu::util::DeviceExt;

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
        let mut next = std::collections::HashMap::new();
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
        self.samples = next;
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

pub(in crate::gpu) struct CpuSlots {
    buffer: Option<wgpu::Buffer>,
    ranges: [Range<u32>; 4],
}

fn upload(context: &RenderPassContext<'_>, rows: &[[u32; 4]]) -> GpuResult<wgpu::Buffer> {
    if std::mem::size_of_val(rows) as u64 > context.device.limits().max_buffer_size {
        return Err(WgpuRenderError::Capacity("3D direct LOD slots"));
    }
    Ok(context
        .device
        .create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("nara_3d_direct_lod_slots"),
            contents: bytemuck::cast_slice(rows),
            usage: wgpu::BufferUsages::VERTEX,
        }))
}

impl CpuSlots {
    pub(super) fn camera_filtered(
        context: &RenderPassContext<'_>,
        record: ViewRecord<'_>,
        batch: &DrawBatch,
        command: &DrawCommand,
        keep: impl Fn(u32) -> bool,
    ) -> GpuResult<Self> {
        let mut grouped: [Vec<[u32; 4]>; 4] = Default::default();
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
                grouped[level].push([
                    slot,
                    instance,
                    fade.to_bits(),
                    command.surface_override(level),
                ]);
            }
        }
        let mut rows = Vec::new();
        let ranges = grouped.map(|mut group| {
            let start = rows.len() as u32;
            rows.append(&mut group);
            start..rows.len() as u32
        });
        Ok(Self {
            buffer: (!rows.is_empty())
                .then(|| upload(context, &rows))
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
        let Some(buffer) = &self.buffer else {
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
            state.bind_indirect_slots(pass, buffer);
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
}
impl ShadowSlots {
    pub(super) fn new(
        context: &RenderPassContext<'_>,
        scene: &Scene,
        draw: &Draw,
        surface: u32,
    ) -> GpuResult<Self> {
        let mut indices: Vec<_> = scene
            .instances
            .multi_slots(draw)
            .iter()
            .map(|&slot| slot as u32)
            .collect();
        indices.sort_unstable();
        let rows: Vec<_> = indices.iter().map(|&slot| [slot, 0, 0, surface]).collect();
        Ok(Self {
            indices,
            buffer: upload(context, &rows)?,
        })
    }
}
impl DrawCommand {
    pub(in crate::gpu) fn direct_shadow_range<'a>(
        &'a self,
        state: &mut DrawState<'a>,
        pass: &mut wgpu::RenderPass<'_>,
        level: usize,
        range: Range<u32>,
    ) -> Range<u32> {
        if let Some(slots) = self.level(level).and_then(|l| l.direct_shadow.as_ref()) {
            state.bind_indirect_slots(pass, &slots.buffer);
            let start = slots.indices.partition_point(|&index| index < range.start) as u32;
            start..start + range.len() as u32
        } else {
            state.clear_indirect_slots(pass);
            range
        }
    }
}

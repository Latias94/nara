use super::{ARG_STRIDE, READ, UploadCache, WRITE, cull_buffer};
use crate::gpu::bindings;
use nara_render_core::gpu::{RenderPassContext, bind_group, binding, compute_pipeline};
use std::ops::Range;

#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub(in crate::gpu) enum CommandLayout {
    #[default]
    Raw,
    BatchCounts,
    RunCounts,
}

impl CommandLayout {
    pub(super) fn new(multi: bool, shared: bool) -> Self {
        match (multi, shared) {
            (false, _) => Self::Raw,
            (true, false) => Self::BatchCounts,
            (true, true) => Self::RunCounts,
        }
    }

    // One raw command, optionally a compacted command and at most one count slot.
    pub(super) fn stride(self) -> u64 {
        match self {
            Self::Raw => ARG_STRIDE,
            Self::BatchCounts => 2 * ARG_STRIDE,
            Self::RunCounts => 3 * ARG_STRIDE,
        }
    }
}

pub(in crate::gpu) struct MegaIndirectRun {
    pub(in crate::gpu) batch_range: Range<usize>,
    pub(in crate::gpu) command_range: Range<u32>,
    pub(in crate::gpu) level: usize,
    pub(super) slot_base: u32,
}

impl MegaIndirectRun {
    pub(in crate::gpu) fn append(
        runs: &mut Vec<Self>,
        batch: usize,
        level: usize,
        commands: Range<u32>,
        slot_base: u32,
        merge: bool,
    ) {
        if merge
            && let Some(last) = runs.last_mut()
            && last.batch_range.end == batch
            && last.command_range.end == commands.start
        {
            last.batch_range.end += 1;
            last.command_range.end = commands.end;
        } else {
            runs.push(Self {
                batch_range: batch..batch + 1,
                command_range: commands,
                level,
                slot_base,
            });
        }
    }
}

// Only native shared MDI constructs this layout. The culling layouts keep their
// original six storage bindings, even on devices with tighter limits than Core.
pub(super) struct RunPipeline {
    layout: wgpu::BindGroupLayout,
    main: wgpu::ComputePipeline,
    recovery: Option<wgpu::ComputePipeline>,
    shadow: bool,
}

impl RunPipeline {
    pub(super) fn entries(shadow: bool) -> [wgpu::BindGroupLayoutEntry; 3] {
        [
            cull_buffer(
                0,
                wgpu::BufferBindingType::Uniform,
                if shadow {
                    size_of::<super::ShadowCullParams>()
                } else {
                    size_of::<super::Params>()
                } as u64,
            ),
            cull_buffer(if shadow { 8 } else { 3 }, WRITE, ARG_STRIDE),
            cull_buffer(if shadow { 7 } else { 8 }, READ, 8),
        ]
    }
    pub(super) fn new(
        device: &wgpu::Device,
        shader: &wgpu::ShaderModule,
        cache: Option<&wgpu::PipelineCache>,
        shadow: bool,
    ) -> Self {
        let layout = bindings::layout(device, "nara_3d_compact_runs", &Self::entries(shadow));
        let make = |name| compute_pipeline(device, shader, &layout, name, cache);
        Self {
            main: make(if shadow {
                "compact_shadow_runs"
            } else {
                "compact_runs_main"
            }),
            recovery: (!shadow).then(|| make("compact_runs_recovered")),
            layout,
            shadow,
        }
    }
}

pub(super) struct RunBuffer {
    table: wgpu::Buffer,
    upload: UploadCache,
    group: wgpu::BindGroup,
    count: u32,
}

impl RunBuffer {
    pub(super) fn upload(
        slot: &mut Option<Self>,
        context: &mut RenderPassContext<'_>,
        pipeline: &RunPipeline,
        params: &wgpu::Buffer,
        args: &wgpu::Buffer,
        runs: &[MegaIndirectRun],
        rows: &mut Vec<[u32; 2]>,
    ) {
        rows.clear();
        rows.extend(
            runs.iter()
                .map(|run| [run.command_range.start, run.command_range.len() as u32]),
        );
        let bytes = bytemuck::cast_slice(rows);
        if rows.is_empty() {
            *slot = None;
            return;
        }
        let buffer = if let Some(buffer) = slot.as_mut().filter(|b| b.count as usize == rows.len())
        {
            buffer
        } else {
            // Retain the allocation across changing run counts, while exposing
            // only the active prefix to arrayLength in the main shader.
            let size = bytes.len() as u64;
            let table = slot
                .take()
                .map(|old| old.table)
                .filter(|t| t.size() >= size)
                .unwrap_or_else(|| {
                    bindings::buffer(
                        context,
                        "nara_3d_run_table",
                        size.next_power_of_two(),
                        bindings::STORAGE_UPLOAD,
                    )
                });
            let group = bind_group(
                context.device,
                "nara_3d_compact_runs",
                &pipeline.layout,
                &[
                    binding(0, params.as_entire_binding()),
                    binding(
                        if pipeline.shadow { 8 } else { 3 },
                        args.as_entire_binding(),
                    ),
                    binding(
                        if pipeline.shadow { 7 } else { 8 },
                        wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                            buffer: &table,
                            offset: 0,
                            size: std::num::NonZeroU64::new(size),
                        }),
                    ),
                ],
            );
            slot.insert(Self {
                table,
                group,
                upload: UploadCache::default(),
                count: rows.len() as u32,
            })
        };
        buffer.upload.write(context, &buffer.table, bytes);
    }

    pub(super) fn dispatch(
        &self,
        pass: &mut wgpu::ComputePass<'_>,
        pipeline: &RunPipeline,
        recover: bool,
        layers: u32,
        max: u32,
    ) {
        let Some([x, y]) = dispatch_grid(self.count, layers, max) else {
            return;
        };
        pass.set_pipeline(if recover {
            let Some(recovery) = &pipeline.recovery else {
                return;
            };
            recovery
        } else {
            &pipeline.main
        });
        pass.set_bind_group(0, &self.group, &[]);
        pass.dispatch_workgroups(x, y, 1);
    }
}

fn dispatch_grid(runs: u32, layers: u32, max: u32) -> Option<[u32; 2]> {
    let count = runs.saturating_mul(layers);
    if count == 0 || max == 0 {
        return None;
    }
    let x = count.min(max);
    Some([x, count.div_ceil(x)])
}

#[test]
fn empty_runs_skip_dispatch() {
    assert_eq!(dispatch_grid(0, 2, 64), None);
    assert_eq!(dispatch_grid(3, 0, 64), None);
    assert_eq!(dispatch_grid(33, 2, 64), Some([64, 2]));
}

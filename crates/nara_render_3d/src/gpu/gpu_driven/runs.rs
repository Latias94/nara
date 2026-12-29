use super::{ARG_STRIDE, READ, UploadCache, WRITE, cull_buffer};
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
    pub(super) fn new(
        device: &wgpu::Device,
        shader: &wgpu::ShaderModule,
        cache: Option<&wgpu::PipelineCache>,
        shadow: bool,
    ) -> Self {
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nara_3d_compact_runs"),
            entries: &[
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
            ],
        });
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
        if slot.as_ref().is_none_or(|b| b.count as usize != rows.len()) {
            // Retain the allocation across changing run counts, while exposing
            // only the active prefix to arrayLength in the main shader.
            let size = bytes.len() as u64;
            let table = slot
                .take()
                .map(|old| old.table)
                .filter(|t| t.size() >= size)
                .unwrap_or_else(|| {
                    context.create_buffer(&wgpu::BufferDescriptor {
                        label: Some("nara_3d_run_table"),
                        size: size.next_power_of_two(),
                        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                        mapped_at_creation: false,
                    })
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
            *slot = Some(Self {
                table,
                group,
                upload: UploadCache::default(),
                count: rows.len() as u32,
            });
        }
        let buffer = slot.as_mut().unwrap();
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
        let count = self.count * layers;
        let x = count.min(max);
        pass.set_pipeline(if recover {
            pipeline.recovery.as_ref().unwrap()
        } else {
            &pipeline.main
        });
        pass.set_bind_group(0, &self.group, &[]);
        pass.dispatch_workgroups(x, count.div_ceil(x), 1);
    }
}

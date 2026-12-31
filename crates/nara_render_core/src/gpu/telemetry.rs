use std::collections::HashMap;

use nara_app::{App, PluginError};
use nara_asset::Handle;
use nara_ecs::{Entity, Resource};

use crate::{RenderTarget, RenderViewId, shader::PostProcessShaderAsset};

#[cfg(feature = "timestamp-support")]
use super::{GpuCounterSample, GpuFrameTiming, GpuPassTimings, GpuProfilerConfig, GpuScopeTimings};
use super::{
    PostProcessShaderDiagnostic, PostProcessStage, SubmissionTicket, WgpuNativeWorkStats,
    WgpuRenderError,
};

pub use nara_render_settings::{GpuDrivenMode, GpuDrivenStats};
/// GPU observations published by the desktop and offscreen hosts. GPU readbacks can arrive
/// after submission. Each sample retains its original frame or submission identity.
#[derive(Debug, Default, Resource)]
pub struct GpuTelemetry {
    #[cfg(feature = "gpu-resource-stats")]
    pub threading_status: nara_render_settings::RenderThreadingStatus,
    #[cfg(feature = "gpu-resource-stats")]
    pub material_submission: nara_render_settings::MaterialSubmissionStats,
    /// Explicit profile captures, isolated from the host's latest raw readback.
    #[cfg(feature = "gpu-resource-stats")]
    pub profiles: nara_telemetry::ProfileTicketCorrelator,
    #[cfg(feature = "gpu-resource-stats")]
    pub(super) profile_owner: Option<u64>,
    /// CPU-side work and its submission identity, available before GPU timings settle.
    pub native_work: Option<(SubmissionTicket, WgpuNativeWorkStats)>,
    #[cfg(feature = "timestamp-support")]
    pub timing_ticket: Option<SubmissionTicket>,
    #[cfg(feature = "timestamp-support")]
    pub frame_timing: Option<GpuFrameTiming>,
    #[cfg(feature = "timestamp-support")]
    pub pass_timings: Option<GpuPassTimings>,
    #[cfg(feature = "timestamp-support")]
    pub counters: Option<GpuCounterSample>,
    #[cfg(not(feature = "gpu-resource-stats"))]
    pub gpu_driven_stats: DisabledGpuDrivenStats,
    #[cfg(feature = "gpu-resource-stats")]
    pub gpu_driven_stats: HashMap<(RenderTarget, RenderViewId), GpuDrivenStats>,
}

/// Keeps shader diagnostics live without materializing the optional stats iterator.
#[cfg(not(feature = "gpu-resource-stats"))]
#[derive(Debug, Default)]
pub struct DisabledGpuDrivenStats;
#[cfg(not(feature = "gpu-resource-stats"))]
impl DisabledGpuDrivenStats {
    pub fn clear(&mut self) {}
    pub fn extend(
        &mut self,
        _: impl IntoIterator<Item = ((RenderTarget, RenderViewId), GpuDrivenStats)>,
    ) {
    }
}
impl GpuTelemetry {
    #[cfg(feature = "timestamp-support")]
    pub(super) fn publish_completed(
        &mut self,
        timing: Option<(SubmissionTicket, GpuFrameTiming, Option<&GpuPassTimings>)>,
        counters: Option<GpuCounterSample>,
    ) {
        self.timing_ticket = timing.map(|t| t.0);
        self.frame_timing = timing.map(|t| t.1);
        self.pass_timings = timing.and_then(|t| t.2.cloned());
        self.counters = counters;
    }
    #[cfg(feature = "timestamp-support")]
    pub fn scope_timings(&self) -> Option<&GpuScopeTimings> {
        Some(self.pass_timings.as_ref()?.scopes())
    }

    /// Converts the latest scope tree to hierarchical trace spans on this recorder's clock.
    #[cfg(feature = "timestamp-support")]
    pub fn trace_spans(
        &self,
        recorder: &nara_app::profiling::ChromeTraceRecorder,
    ) -> Vec<nara_app::profiling::GpuTraceSpan> {
        self.scope_timings()
            .map_or_else(Vec::new, |scopes| scopes.to_trace_spans(recorder))
    }
}

/// Shader validation errors currently observed by the host's render passes.
#[derive(Debug, Default, Resource)]
pub struct RenderShaderErrors {
    pub material_pipeline_errors: HashMap<Entity, WgpuRenderError>,
    pub custom_post_process_errors: Vec<PostProcessShaderDiagnostic>,
}

impl RenderShaderErrors {
    pub fn material_pipeline_error(&self, entity: Entity) -> Option<&WgpuRenderError> {
        self.material_pipeline_errors.get(&entity)
    }

    pub fn custom_post_process_error(
        &self,
        view: RenderViewId,
        stage: PostProcessStage,
        shader: Handle<PostProcessShaderAsset>,
    ) -> Option<&WgpuRenderError> {
        self.custom_post_process_errors
            .iter()
            .find(|error| {
                error.view == view && error.stage == stage && error.shader == Some(shader)
            })
            .map(|error| &error.error)
    }
}

/// Initializes telemetry resources published by desktop and offscreen render hosts.
pub fn init_resources(app: &mut App) -> Result<(), PluginError> {
    app.init_resource::<GpuTelemetry>()?
        .init_resource::<RenderShaderErrors>()?;
    #[cfg(feature = "timestamp-support")]
    app.init_resource::<GpuProfilerConfig>()?;
    Ok(())
}

#[cfg(feature = "gpu-resource-stats")]
pub(super) mod profile {
    use super::*;
    use nara_render_settings::{
        MaterialSubmissionStats, RenderThreadingConfig, RenderThreadingFallback,
        RenderThreadingMode, RenderThreadingStatus,
    };
    use nara_telemetry::{
        ProfileBindlessStats, ProfileSnapshotV1, ProfileSubmissionStats, ProfileThreadingSnapshot,
    };

    pub fn serial_status(world: &nara_ecs::World) -> RenderThreadingStatus {
        let requested = world
            .get_resource::<RenderThreadingConfig>()
            .copied()
            .unwrap_or_default()
            .mode;
        let fallback = match requested {
            RenderThreadingMode::SingleThreaded => None,
            _ if cfg!(target_family = "wasm") => Some(RenderThreadingFallback::UnsupportedPlatform),
            RenderThreadingMode::SameFrameParallel => {
                Some(RenderThreadingFallback::MainThreadPassRequired)
            }
            RenderThreadingMode::Pipelined => {
                Some(RenderThreadingFallback::RenderThreadUnavailable)
            }
        };
        RenderThreadingStatus::single_threaded(requested, fallback)
    }

    /// Draw commands belong to views. The surface table and bindless admission
    /// are shared by all views of a target and must only be counted once.
    pub fn add_target(
        total: &mut MaterialSubmissionStats,
        views: impl Iterator<Item = MaterialSubmissionStats>,
    ) {
        for (index, view) in views.enumerate() {
            total.direct_draw_calls += view.direct_draw_calls;
            total.indirect_draw_calls += view.indirect_draw_calls;
            total.indirect_slot_binds += view.indirect_slot_binds;
            total.native_mdi_calls += view.native_mdi_calls;
            total.pipeline_binds += view.pipeline_binds;
            total.material_group_binds += view.material_group_binds;
            total.custom_group_binds += view.custom_group_binds;
            total.mesh_page_binds += view.mesh_page_binds;
            total.draw_batches += view.draw_batches;
            if index == 0 {
                total.surface_upload_bytes += view.surface_upload_bytes;
                let (a, b) = (&mut total.bindless, view.bindless);
                a.admitted += b.admitted;
                a.active_textures += b.active_textures;
                a.texture_capacity += b.texture_capacity;
                a.active_samplers += b.active_samplers;
                a.sampler_capacity += b.sampler_capacity;
                a.fallback_unsupported_device += b.fallback_unsupported_device;
                a.fallback_non_lean += b.fallback_non_lean;
                a.fallback_render_target += b.fallback_render_target;
                a.fallback_texture_overflow += b.fallback_texture_overflow;
                a.fallback_sampler_overflow += b.fallback_sampler_overflow;
            }
        }
    }

    pub fn submission(s: MaterialSubmissionStats) -> ProfileSubmissionStats {
        let b = s.bindless;
        ProfileSubmissionStats {
            direct_draw_calls: s.direct_draw_calls as u64,
            indirect_draw_calls: s.indirect_draw_calls as u64,
            indirect_slot_binds: s.indirect_slot_binds as u64,
            native_mdi_calls: s.native_mdi_calls as u64,
            pipeline_binds: s.pipeline_binds as u64,
            material_group_binds: s.material_group_binds as u64,
            custom_group_binds: s.custom_group_binds as u64,
            mesh_page_binds: s.mesh_page_binds as u64,
            draw_batches: s.draw_batches as u64,
            surface_upload_bytes: s.surface_upload_bytes,
            bindless: ProfileBindlessStats {
                admitted: b.admitted as u64,
                active_textures: b.active_textures,
                texture_capacity: b.texture_capacity,
                active_samplers: b.active_samplers,
                sampler_capacity: b.sampler_capacity,
                fallback_unsupported_device: b.fallback_unsupported_device as u64,
                fallback_non_lean: b.fallback_non_lean as u64,
                fallback_render_target: b.fallback_render_target as u64,
                fallback_texture_overflow: b.fallback_texture_overflow as u64,
                fallback_sampler_overflow: b.fallback_sampler_overflow as u64,
            },
        }
    }

    pub fn threading(s: RenderThreadingStatus) -> ProfileThreadingSnapshot {
        ProfileThreadingSnapshot {
            requested: format!("{:?}", s.requested),
            effective: format!("{:?}", s.effective),
            fallback_reason: s.fallback_reason.map(|r| format!("{r:?}")),
            parallel_encoders: s.parallel_encoders,
            pipelined_depth: s.pipelined_depth,
        }
    }

    #[cfg(feature = "timestamp-support")]
    pub fn passes(timings: &GpuPassTimings) -> Vec<nara_telemetry::ProfilePassTiming> {
        let scopes = timings.scopes().flat();
        scope_paths(
            scopes
                .iter()
                .map(|s| (s.label, s.parent.map(usize::from), u32::from(s.depth))),
        )
        .into_iter()
        .zip(scopes)
        .filter_map(|(path, scope)| {
            let path = path?;
            Some(nara_telemetry::ProfilePassTiming {
                parent: path.iter().rev().nth(1).map(|p| p.0.clone()),
                name: scope.label.into(),
                path,
                depth: u32::from(scope.depth),
                gpu_ns: scope.gpu_duration?.as_nanos().try_into().ok()?,
            })
        })
        .collect()
    }
    #[cfg(feature = "timestamp-support")]
    type ScopePath = Vec<(String, usize)>;
    #[cfg(feature = "timestamp-support")]
    fn scope_paths<'a>(
        scopes: impl Iterator<Item = (&'a str, Option<usize>, u32)>,
    ) -> Vec<Option<ScopePath>> {
        let mut paths: Vec<Option<ScopePath>> = Vec::new();
        let mut occurrences = std::collections::BTreeMap::new();
        for (name, parent, depth) in scopes {
            let prefix = match parent {
                None => Some(Vec::new()),
                Some(i) => paths.get(i).cloned().flatten(),
            };
            paths.push(
                prefix
                    .filter(|p| p.len() == depth as usize)
                    .map(|mut path| {
                        let n = occurrences.entry((parent, name)).or_insert(0);
                        path.push((name.to_owned(), *n));
                        *n += 1;
                        path
                    }),
            );
        }
        paths
    }
    #[cfg(feature = "timestamp-support")]
    #[test]
    fn unmeasured_parents_still_count_and_invalid_depths_do_not_inherit_paths() {
        let paths = scope_paths(
            [
                ("View", None, 0),
                ("Draw", Some(0), 1),
                ("View", None, 0),
                ("Draw", Some(2), 1),
                ("Jump", Some(0), 3),
                ("Missing", Some(90), 1),
            ]
            .into_iter(),
        );
        assert_eq!(paths[1], Some(vec![("View".into(), 0), ("Draw".into(), 0)]));
        assert_eq!(paths[3], Some(vec![("View".into(), 1), ("Draw".into(), 0)]));
        assert_eq!(paths[4..], [None, None]);
    }

    impl GpuTelemetry {
        /// Prefer completed work, reporting the latest CPU status until the first match.
        pub fn latest_profile(&self) -> Option<ProfileSnapshotV1> {
            self.profiles
                .latest_matched()
                .or_else(|| self.profiles.latest_with_status())
        }
    }

    #[test]
    fn counts_shared_tables_per_target_and_draws_per_view() {
        let mut view = MaterialSubmissionStats {
            direct_draw_calls: 3,
            surface_upload_bytes: 32,
            ..Default::default()
        };
        view.bindless.fallback_non_lean = 2;
        view.bindless.admitted = 4;
        let mut total = MaterialSubmissionStats::default();
        add_target(&mut total, [view, view].into_iter());
        add_target(&mut total, [view].into_iter());
        let stats = submission(total);
        assert_eq!(stats.direct_draw_calls, 9);
        assert_eq!(stats.surface_upload_bytes, 64);
        assert_eq!(stats.bindless.admitted, 8);
        assert_eq!(stats.bindless.fallback_non_lean, 4);
    }
}

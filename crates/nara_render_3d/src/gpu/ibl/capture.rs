use std::ops::Range;

use nara_core::Vec3;
use nara_render_data::ReflectionCaptureMode;

use super::{
    Arc, BakePass, Baker, CUBE_LAYERS, CUBE_SIZE, CacheEntry, CacheKey, CaptureKey,
    EnvironmentViews, FORMAT, HashSet, IblBindings, IblCache, RenderPassContext, SAMPLED,
    SamplerDescriptor, WgpuRenderError, bake_shader, fallback, sampler_entry, square, storage_view,
    texture_entry,
};
use crate::gpu::{pipeline::DEPTH_FORMAT, reflections::CaptureRequest};

#[derive(Clone)]
pub(super) struct CaptureProgress {
    request: CaptureRequest,
    targets: Arc<CaptureTargets>,
    next_face: u32,
    published_origin: Option<Vec3>,
}

pub(in crate::gpu) struct CaptureWork {
    pub(in crate::gpu) faces: Range<u32>,
    pub(in crate::gpu) targets: Arc<CaptureTargets>,
    key: CaptureKey,
    slot: u32,
}

pub(in crate::gpu) struct CaptureTargets {
    pub(in crate::gpu) color: [wgpu::TextureView; CUBE_LAYERS as usize],
    pub(in crate::gpu) depth: wgpu::TextureView,
    source: wgpu::TextureView,
}

impl CaptureTargets {
    fn new(context: &mut RenderPassContext<'_>, resolution: u32) -> Self {
        let attachment = wgpu::TextureUsages::RENDER_ATTACHMENT;
        let descriptor = wgpu::TextureDescriptor {
            label: Some("nara_3d_probe_capture"),
            size: square(resolution, CUBE_LAYERS),
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: FORMAT,
            usage: attachment | SAMPLED,
            view_formats: &[],
        };
        let cube = context.create_texture(&descriptor);
        let color = std::array::from_fn(|face| {
            cube.create_view(&wgpu::TextureViewDescriptor {
                dimension: Some(wgpu::TextureViewDimension::D2),
                base_array_layer: face as u32,
                array_layer_count: Some(1),
                usage: Some(attachment),
                ..Default::default()
            })
        });
        let source = cube.create_view(&wgpu::TextureViewDescriptor {
            dimension: Some(wgpu::TextureViewDimension::D2Array),
            usage: Some(SAMPLED),
            ..Default::default()
        });
        let depth = context
            .create_texture(&wgpu::TextureDescriptor {
                label: Some("nara_3d_probe_capture_depth"),
                size: square(resolution, 1),
                format: DEPTH_FORMAT,
                usage: attachment,
                ..descriptor
            })
            .create_view(&Default::default());
        Self {
            color,
            depth,
            source,
        }
    }
}

impl IblCache {
    pub(in crate::gpu) fn capture_slot(&self, request: CaptureRequest) -> Option<u32> {
        self.recorded.entries.iter().find_map(|entry| {
            (entry.key == CacheKey::Capture(request.key)
                && entry
                    .capture
                    .as_ref()
                    .and_then(|capture| capture.published_origin)
                    == Some(request.origin))
            .then_some(entry.maps.slot)
        })
    }

    pub(in crate::gpu) fn capture_bindings(
        &mut self,
        context: &mut RenderPassContext<'_>,
    ) -> Result<IblBindings, WgpuRenderError> {
        let mut bindings = self.bindings(context, None)?;
        bindings.specular = self
            .fallback
            .get_or_insert_with(|| fallback(context))
            .specular
            .clone();
        Ok(bindings)
    }

    pub(in crate::gpu) fn prepare_capture(
        &mut self,
        context: &mut RenderPassContext<'_>,
        request: CaptureRequest,
        keep: &HashSet<CacheKey>,
    ) -> Result<Option<CaptureWork>, WgpuRenderError> {
        let key = CacheKey::Capture(request.key);
        self.restore_key(context, &key, keep)?;
        if self.captured.iter().any(|&(_, probe)| probe == request.key) {
            return Ok(None);
        }
        let existing = self
            .recorded
            .entries
            .iter()
            .position(|entry| entry.key == key);
        let previous = existing.and_then(|index| self.recorded.entries[index].capture.as_ref());
        let revision = request.settings.refresh_revision();
        let budget = match request.settings.mode {
            ReflectionCaptureMode::RealtimeAmortized { faces_per_frame } => faces_per_frame,
            ReflectionCaptureMode::OnDemand
                if revision != 0
                    && previous.is_none_or(|capture| {
                        capture.request.settings.refresh_revision() != revision
                    }) =>
            {
                CUBE_LAYERS
            }
            _ => return Ok(None),
        };
        let first = previous
            .filter(|capture| capture.request == request)
            .map_or(0, |capture| capture.next_face);
        let end = (first + budget).min(CUBE_LAYERS);
        let targets = previous
            .filter(|capture| capture.request.settings.resolution == request.settings.resolution)
            .map_or_else(
                || Arc::new(CaptureTargets::new(context, request.settings.resolution)),
                |capture| Arc::clone(&capture.targets),
            );
        let capture = Some(CaptureProgress {
            request,
            targets: Arc::clone(&targets),
            next_face: end % CUBE_LAYERS,
            published_origin: previous.and_then(|capture| capture.published_origin),
        });
        let slot = if let Some(index) = existing {
            let entry = &mut self.stage(context.frame).entries[index];
            entry.capture = capture;
            entry.maps.slot
        } else {
            let slot = self.reserve_slot(context, keep)?;
            let irradiance = self
                .fallback
                .get_or_insert_with(|| fallback(context))
                .irradiance
                .clone();
            self.stage(context.frame).entries.push_back(CacheEntry {
                key,
                maps: EnvironmentViews { irradiance, slot },
                atmosphere: None,
                capture,
            });
            slot
        };
        self.captured
            .push((Self::target_stamp(context.frame), request.key));
        Ok(Some(CaptureWork {
            faces: first..end,
            targets,
            key: request.key,
            slot,
        }))
    }

    pub(in crate::gpu) fn finish_capture(
        &mut self,
        context: &mut RenderPassContext<'_>,
        work: &CaptureWork,
        radiance: &wgpu::Texture,
    ) -> Result<(), WgpuRenderError> {
        if work.faces.end != CUBE_LAYERS {
            return Ok(());
        }
        let atlas = self
            .recorded
            .atlas
            .as_ref()
            .ok_or(WgpuRenderError::InvalidTarget(
                "3D reflection capture requires a specular atlas",
            ))?;
        let sampler = context.image_sampler(SamplerDescriptor::LINEAR_CLAMP);
        let baker = self.baker.get_or_insert_with(|| Baker::new(context.device));
        let project = baker.project_capture.get_or_insert_with(|| {
            let shader = bake_shader(context.device);
            BakePass::new(context.device, &shader, "project_capture")
        });
        let base = storage_view(radiance, wgpu::TextureViewDimension::D2Array, 0);
        project.record(
            context,
            square(CUBE_SIZE, CUBE_LAYERS),
            &[
                texture_entry(0, &base),
                sampler_entry(4, &sampler),
                texture_entry(8, &work.targets.source),
            ],
        );
        baker.downsample(context, radiance, &sampler);
        baker.prefilter(context, radiance, &atlas.texture, work.slot, &sampler);
        let capture = self
            .stage(context.frame)
            .entries
            .iter_mut()
            .find(|entry| entry.key == CacheKey::Capture(work.key))
            .and_then(|entry| entry.capture.as_mut())
            .ok_or(WgpuRenderError::InvalidTarget(
                "3D reflection capture lost its atlas slot",
            ))?;
        capture.published_origin = Some(capture.request.origin);
        Ok(())
    }
}

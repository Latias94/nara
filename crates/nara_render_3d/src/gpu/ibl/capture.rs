use std::ops::Range;

use nara_render_data::ReflectionCaptureMode;

use super::{
    Arc, BakePass, Baker, CUBE_LAYERS, CUBE_SIZE, CacheEntry, CacheKey, CaptureKey,
    EnvironmentViews, FORMAT, HashSet, IblBindings, IblCache, RenderPassContext, SAMPLED,
    SamplerDescriptor, SpecularAtlas, WgpuRenderError, bake_shader, fallback, sampler_entry,
    square, storage_view, texture_entry,
};
use crate::gpu::{pipeline::DEPTH_FORMAT, reflections::CaptureRequest};

#[derive(Clone)]
pub(super) struct CaptureProgress {
    request: CaptureRequest,
    targets: Arc<CaptureTargets>,
    next_face: u32,
    completed: Option<CompletedCapture>,
}

#[derive(Clone)]
struct CompletedCapture {
    absolute_origin: [f64; 3],
    cube: SpecularAtlas,
}

pub(in crate::gpu) struct CaptureWork {
    pub(in crate::gpu) request: CaptureRequest,
    pub(in crate::gpu) faces: Range<u32>,
    pub(in crate::gpu) targets: Arc<CaptureTargets>,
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
    pub(in crate::gpu) fn has_capture(&self, key: CaptureKey) -> bool {
        self.recorded
            .captures
            .get(&key)
            .is_some_and(|state| state.completed.is_some())
    }

    pub(in crate::gpu) fn capture_slot(&self, key: CaptureKey) -> Option<(u32, [f64; 3])> {
        let capture = self.recorded.captures.get(&key)?.completed.as_ref()?;
        let entry = self
            .recorded
            .entries
            .iter()
            .find(|entry| entry.key == CacheKey::Capture(key))?;
        Some((entry.maps.slot, capture.absolute_origin))
    }

    pub(in crate::gpu) fn plan_capture(
        cache: Option<&Self>,
        request: CaptureRequest,
    ) -> Option<(CaptureRequest, Range<u32>)> {
        let previous = cache.and_then(|cache| cache.recorded.captures.get(&request.key));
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
            _ => return None,
        };
        let (locked, first) = previous
            .filter(|capture| {
                capture.next_face != 0 && capture.request.settings == request.settings
            })
            .map_or((request, 0), |capture| (capture.request, capture.next_face));
        Some((locked, first..(first + budget).min(CUBE_LAYERS)))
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
    ) -> Option<CaptureWork> {
        if self.captured.iter().any(|&(_, probe)| probe == request.key) {
            return None;
        }
        let (request, faces) = Self::plan_capture(Some(self), request)?;
        let previous = self.recorded.captures.get(&request.key);
        let targets = previous
            .filter(|capture| capture.request.settings.resolution == request.settings.resolution)
            .map_or_else(
                || Arc::new(CaptureTargets::new(context, request.settings.resolution)),
                |capture| Arc::clone(&capture.targets),
            );
        let capture = CaptureProgress {
            request,
            targets: Arc::clone(&targets),
            next_face: faces.end % CUBE_LAYERS,
            completed: previous.and_then(|capture| capture.completed.clone()),
        };
        self.stage(context.frame)
            .captures
            .insert(request.key, capture);
        self.captured
            .push((Self::target_stamp(context.frame), request.key));
        Some(CaptureWork {
            request,
            faces,
            targets,
        })
    }

    pub(in crate::gpu) fn restore_capture(
        &mut self,
        context: &mut RenderPassContext<'_>,
        capture: CaptureKey,
        keep: &HashSet<CacheKey>,
    ) -> Result<(), WgpuRenderError> {
        if self.capture_slot(capture).is_some() {
            return Ok(());
        }
        let Some(completed) = self
            .recorded
            .captures
            .get(&capture)
            .and_then(|capture| capture.completed.clone())
        else {
            return Ok(());
        };
        let slot = self.reserve_slot(context, keep)?;
        self.recorded
            .atlas
            .as_ref()
            .expect("reserved atlas slot")
            .copy_from(context, &completed.cube, 0, slot);
        let irradiance = self
            .fallback
            .get_or_insert_with(|| fallback(context))
            .irradiance
            .clone();
        self.stage(context.frame).entries.push_back(CacheEntry {
            key: CacheKey::Capture(capture),
            maps: EnvironmentViews { irradiance, slot },
            atmosphere: None,
        });
        Ok(())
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
        let key = work.request.key;
        let cube = match self.recorded.captures[&key].completed.as_ref() {
            Some(completed) => completed.cube.clone(),
            None => SpecularAtlas::grow(context, None, 1, std::iter::empty())?,
        };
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
        baker.prefilter(context, radiance, &cube.texture, 0, &sampler);
        if let Some((slot, _)) = self.capture_slot(key) {
            self.recorded
                .atlas
                .as_ref()
                .expect("resident atlas slot")
                .copy_from(context, &cube, 0, slot);
        }
        self.stage(context.frame)
            .captures
            .get_mut(&key)
            .expect("recorded capture")
            .completed = Some(CompletedCapture {
            absolute_origin: work.request.absolute_origin,
            cube,
        });
        Ok(())
    }
}

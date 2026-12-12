use std::error::Error;

use nara::{
    asset::web::{wasm_bindgen, wasm_bindgen_futures},
    ecs::{Local, Single, With},
    prelude::*,
    render_core::{RenderFrameTarget, ViewDimension, image::ImagePreparePlugin},
    render_wgpu::{
        GpuDeviceRequirements, RenderPassRegistry, RenderReport, WgpuRenderError,
        post_process::{HdrSettings, ToneMapping},
        wgpu,
    },
    render2d::sprite_render::SpriteRenderPlugin,
    render3d::{Gpu3dPass, ViewJitters3d},
};

use super::{canvas, gallery::Gallery, panel::Hinge};

#[wasm_bindgen::prelude::wasm_bindgen(inline_js = r#"
export function rebase_requested() { return globalThis.__nara_e2e?.rebase ?? true; }
export function neutral_ior() { return globalThis.__nara_e2e?.neutralIor ?? false; }
export function report_scene(passes, views, instances, buffers, textures, generation, offset, delta, ior, spinner) {
    globalThis.__nara_e2e?.wave11Scene(passes, views, instances, buffers, textures, generation, offset, delta, ior, spinner);
}
export function report_view(index, reset, eye, prev_eye, clip, prev_clip, jitter, prev_jitter, csm) {
    globalThis.__nara_e2e?.wave11View(index, reset, eye, prev_eye, clip, prev_clip, jitter, prev_jitter, csm);
}
"#)]
extern "C" {
    fn rebase_requested() -> bool;
    fn neutral_ior() -> bool;
    fn report_scene(
        passes: &str,
        views: u32,
        instances: u32,
        buffers: u64,
        textures: u64,
        generation: u64,
        offset: &[f64],
        delta: &[f32],
        ior: f32,
        spinner: &[f32],
    );
    fn report_view(
        index: u32,
        reset: bool,
        eye: &[f32],
        prev_eye: &[f32],
        clip: &[f32],
        prev_clip: &[f32],
        jitter: &[f32],
        prev_jitter: &[f32],
        csm: bool,
    );
}

#[wasm_bindgen::prelude::wasm_bindgen]
pub async fn nara_segmented_start() -> Result<(), wasm_bindgen::JsValue> {
    async {
        let mut app = crate::boot::app(DefaultPlugins::headless()).await?;
        app.add_plugins(RenderPlugin::default())?
            .add_plugins(ImagePreparePlugin)?
            .add_plugins(SpriteRenderPlugin)?;
        let manifest = nara::render3d::load_web_pso_manifest()
            .await
            .map_err(|error| error.as_string().unwrap_or_else(|| format!("{error:?}")))?;
        let source = app.world().resource::<RuntimeAssetSource>().clone();
        let world = app.world_mut()?;
        nara::render3d::configure_pso_prewarm(world, manifest, &source)?;
        world
            .resource_mut::<GpuDeviceRequirements>()
            .required_limits = wgpu::Limits {
            max_sampled_textures_per_shader_stage: 16,
            max_samplers_per_shader_stage: 16,
            max_storage_buffers_per_shader_stage: 8,
            max_bind_groups: 4,
            ..Default::default()
        };
        crate::gallery::populate(world)?;
        crate::panel::populate(world)?;
        let jitters = world.resource::<ViewJitters3d>().clone();
        world
            .non_send_mut::<RenderPassRegistry>()
            .view_pass_mut::<Gpu3dPass>(nara::render_core::ViewPipelineId::RENDER_3D)
            .ok_or("missing 3D renderer")?
            .register_feature(ViewWitness { jitters },
            );
        app.insert_resource(HdrSettings {
            tone_mapping: ToneMapping::AgX,
            ..Default::default()
        })?
        .add_systems(Update, animate)?;
        canvas::start(
            app,
            canvas::Playback {
                title: "Wave 11 Prism Observatory",
                paired_frames: &[],
                grade_pass: None,
                observe_frame: Some(observe_scene),
            },
        )
        .await
    }
    .await
    .map_err(|error| wasm_bindgen::JsValue::from_str(&error.to_string()))
}

fn animate(
    mut frame: Local<u32>,
    gallery: Res<Gallery>,
    mut origin: ResMut<FloatingOriginSettings3d>,
    mut spinners: Query<&mut Transform3d>,
    mut materials: Query<&mut StandardMaterial>,
    mut hinge: Single<&mut Transform2d, With<Hinge>>,
) {
    origin.enabled = rebase_requested() && *frame >= 48;
    if let Ok(mut spinner) = spinners.get_mut(gallery.spinner) {
        spinner.rotation = Quat::from_rotation_z(0.18 + (*frame).min(32) as f32 * 0.105);
    }
    if let Ok(mut glass) = materials.get_mut(gallery.crystal) {
        let material = if neutral_ior() {
            &gallery.neutral
        } else {
            &gallery.refracting
        };
        if !std::sync::Arc::ptr_eq(&glass.0, &material.0) {
            *glass = material.clone();
        }
    }
    hinge.rotation = (*frame as f32 * 0.083 - 0.6).sin() * 1.1;
    *frame = frame.saturating_add(1);
}

fn observe_scene(
    world: &World,
    report: &RenderReport,
    target: RenderFrameTarget,
) -> Result<(), Box<dyn Error>> {
    let origin = world.resource::<WorldOriginOffset3d>();
    let gallery = world.resource::<Gallery>();
    let glass = world
        .get::<StandardMaterial>(gallery.crystal)
        .ok_or("missing crystal material")?;
    let spinner = world
        .get::<Transform3d>(gallery.spinner)
        .ok_or("missing spinner pose")?;
    report_scene(
        &report
            .pass_ids(target)
            .iter()
            .map(|pass| pass.0)
            .collect::<Vec<_>>()
            .join(","),
        report.view_count(target) as u32,
        report.world_instances(target) as u32,
        report.work.created_buffer_calls,
        report.work.created_texture_calls,
        origin.generation,
        &origin.accumulated_offset,
        &origin.last_delta.to_array(),
        glass.0.descriptor().ior,
        &spinner.rotation.to_array(),
    );
    Ok(())
}

struct ViewWitness {
    jitters: ViewJitters3d,
}

impl RenderFeature3d for ViewWitness {
    fn descriptor(&self) -> nara::render3d::FeatureDescriptor {
        nara::render3d::FeatureDescriptor {
            flags: nara::render3d::FeatureFlags::SHADOW_CASCADES,
            ..nara::render3d::FeatureDescriptor::new(nara::render3d::RenderFeature3dStage::AfterTransparent)
        }
    }

    fn draw(
        &mut self,
        _frame: &nara::render3d::ViewFrameContext3d,
        _: &mut wgpu::RenderPass<'_>,
        board: &mut nara::render3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let view = board.attachments();
        let temporal = view.temporal;
        let jitter = self
            .jitters
            .get(view.view.id)
            .ok_or(WgpuRenderError::InvalidTarget("missing jitter sample"))?;
        report_view(
            temporal.frame_index,
            temporal.reset_geometry,
            &view.camera_position.to_array(),
            &temporal.prev_origin.to_array(),
            &view.raster_relative_world_to_clip.to_cols_array(),
            &view.prev_raster_relative_world_to_clip.to_cols_array(),
            &jitter.current_pixels.to_array(),
            &jitter.previous_pixels.to_array(),
            view.shadow_cascades
                .as_ref()
                .is_some_and(|cascades| cascades.is_dominant),
        );
        Ok(())
    }
}

use nara::{
    asset::{
        add_asset,
        web::{wasm_bindgen, wasm_bindgen_futures},
    },
    ecs::{Local, Single, With, Without},
    prelude::*,
    render_core::{
        RenderFramePacket, ViewDimension, graph::PassId, shader::PostProcessShaderAsset,
        view::CameraViewIdentity,
    },
    render_data::gpu_particles3d::GpuParticleSpawnClock,
    render_wgpu::{
        CustomPostProcess, PostProcessStage, PostProcessViewScope, RenderPassRegistry,
        WgpuRenderError,
        post_process::{BloomMode, HdrSettings, ToneMapping},
        wgpu,
    },
    render3d::{
        Gpu3dPass, RenderFeature3d, RenderFeature3dStage, RenderFeature3dView,
    },
    world3d::Terrain3d,
};

pub(super) const CAMERA_CUT_FRAME: u32 = 30;
pub(super) const AMBER_PASS: PassId = PassId("coast.amber");
pub(super) const SUNLIT_HOURS: f32 = 16.1;
const LIGHT_STEP_TICK: u32 = 65;
const NIGHT_HOURS: f32 = 22.0;

#[derive(Component)]
pub(super) struct Boat;

#[derive(Component)]
pub(super) struct Walker;

#[wasm_bindgen::prelude::wasm_bindgen(inline_js = r#"
export function grade_enabled() { return globalThis.__nara_e2e?.grade ?? true; }
export function view_sample(side, frame, reset, current, previous, shadow, wind) {
    globalThis.__nara_e2e?.view(side, frame, reset, current, previous, shadow, wind);
}
export function particle_sample(enabled, rate, capacity, current, total) {
    globalThis.__nara_e2e?.particles(enabled, rate, capacity, current, total);
}
export function light_sample(hours, sun_elevation) {
    globalThis.__nara_e2e?.light(hours, sun_elevation);
}
"#)]
extern "C" {
    fn grade_enabled() -> bool;
    fn view_sample(
        side: u32,
        frame: u32,
        reset: bool,
        current: &[f32],
        previous: &[f32],
        shadow: bool,
        wind: bool,
    );
    fn particle_sample(enabled: bool, rate: f32, capacity: u32, current: u32, total: u32);
    fn light_sample(hours: f32, sun_elevation: f32);
}

#[wasm_bindgen::prelude::wasm_bindgen]
pub async fn nara_segmented_start() -> Result<(), wasm_bindgen::JsValue> {
    async {
        let mut app = crate::boot::app(DefaultPlugins::headless()).await?;
        app.add_plugins(RenderPlugin::default())?;
        let manifest = nara::render3d::load_web_pso_manifest()
            .await
            .map_err(|error| error.as_string().unwrap_or_else(|| format!("{error:?}")))?;
        let source = app.world().resource::<RuntimeAssetSource>().clone();
        let world = app.world_mut()?;
        nara::render3d::configure_pso_prewarm(world, manifest, &source)?;
        let (left, emitter) = crate::coast::populate(world)?;
        let identity = world
            .get_mut::<CameraViewIdentity<Camera3d>>(left)
            .ok_or("missing camera identity")?;
        let view = CameraViewIdentity::acquire(identity).ok_or("exhausted view identities")?;
        let shader = add_asset(
            world,
            PostProcessShaderAsset::from_wgsl(include_str!("amber.wgsl"))?,
        )?;
        let mut registry = world.non_send_mut::<RenderPassRegistry>();
        registry.register_post_process(
            AMBER_PASS,
            PostProcessStage::AfterBloom,
            CustomPostProcess::new(shader)
                .with_view_scope(PostProcessViewScope::Views(vec![view]))
                // Admit the async browser pipeline before the baseline/grade comparison.
                .with_target_filter(|packet| packet.frame_index() < 8 || grade_enabled()),
        )?;
        registry
            .view_pass_mut::<Gpu3dPass>(nara::render_core::ViewPipelineId::RENDER_3D)
            .ok_or("missing 3D renderer")?
            .register_feature(HistoryWitness { left, emitter },
            );
        app.insert_resource(HdrSettings {
            tone_mapping: ToneMapping::AgX,
        })?
        .insert_resource(nara::render_wgpu::PostProcessSettings {
            bloom: Some(nara::render_wgpu::BloomSettings {
                mode: BloomMode::MipChain,
                threshold: 0.8,
                intensity: 0.19,
                radius: 5.0,
            }),
            ..Default::default()
        })?
        .add_systems(Update, animate)?;
        app.add_systems(Update, walk)?;
        crate::canvas::start(
            app,
            crate::canvas::Playback {
                title: "Coastal WebGPU Qualification",
                paired_frames: &[CAMERA_CUT_FRAME - 1, 49],
                grade_pass: Some(AMBER_PASS),
                observe_frame: None,
            },
        )
        .await?;
        Ok::<(), Box<dyn std::error::Error>>(())
    }
    .await
    .map_err(|error| wasm_bindgen::JsValue::from_str(&error.to_string()))
}

pub(super) fn camera_pose(frame: u32, left: bool) -> Transform3d {
    let t = frame as f32 * 0.027;
    let eye = if left {
        let offset = if frame >= CAMERA_CUT_FRAME {
            Vec3::new(-6.0, 1.1, -2.0)
        } else {
            Vec3::ZERO
        };
        Vec3::new(12.0 + 3.0 * t.sin(), 8.0 + 0.6 * t.cos(), 30.0) + offset
    } else {
        let phase = t + 1.0;
        Vec3::new(16.5 + 2.2 * phase.sin(), 9.4 + 0.55 * phase.cos(), 31.0)
    };
    Transform3d::looking_at(eye, Vec3::new(-3.0, 1.8, -7.0), Vec3::Y).unwrap()
}

fn animate(
    mut frame: Local<u32>,
    time: Res<VirtualTime>,
    mut cameras: Query<(&mut Camera3d, &mut Transform3d, &mut DayNightCycle3d)>,
    mut boat: Single<&mut Transform3d, (With<Boat>, Without<Camera3d>)>,
) {
    for (mut camera, mut pose, mut cycle) in &mut cameras {
        let left = camera.order == 0;
        *pose = camera_pose((*frame).min(LIGHT_STEP_TICK - 1), left);
        if left && *frame == CAMERA_CUT_FRAME {
            camera.reset_history();
        }
        if *frame == LIGHT_STEP_TICK {
            cycle.time_of_day_hours = NIGHT_HOURS;
        }
    }
    *frame += 1;
    let t = time.elapsed.as_secs_f32() * 0.8;
    boat.translation.x = 9.0 + 3.1 * t.sin();
    boat.translation.y = 0.34 + 0.14 * (2.7 * t).sin();
    boat.translation.z = 1.0 + 2.5 * t.cos();
    boat.rotation = Quat::from_rotation_y((-2.5 * t.sin()).atan2(3.1 * t.cos()));
}

fn walk(
    time: Res<VirtualTime>,
    terrain: Single<&Terrain3d>,
    mut walker: Single<&mut Transform3d, With<Walker>>,
) {
    let t = time.elapsed.as_secs_f32();
    let x = -8.0 + 3.0 * t.sin();
    let z = 7.0 + 1.5 * t.cos();
    if let Some(y) = terrain.heightfield.sample_height(x, z) {
        walker.translation = Vec3::new(x, y, z);
    }
}

struct HistoryWitness {
    left: Entity,
    emitter: Entity,
}

impl RenderFeature3d for HistoryWitness {
    fn descriptor(&self) -> nara::render3d::FeatureDescriptor {
        nara::render3d::FeatureDescriptor {
            shared_reads: &[nara::world3d::CLOUD_LIGHT_MASK],
            ..nara::render3d::FeatureDescriptor::new(nara::render3d::RenderFeature3dStage::AfterTransparent)
        }
    }

    fn extract(&mut self, world: &World, _: &RenderFramePacket) {
        if let (Some(emitter), Some(clock)) = (
            world.get::<GpuParticleEmitter3d>(self.emitter),
            world.get::<GpuParticleSpawnClock>(self.emitter),
        ) {
            particle_sample(
                emitter.enabled,
                emitter.spawn_rate,
                emitter.capacity(),
                clock.current,
                clock.total,
            );
        }
        if let Some(cycle) = world.get::<DayNightCycle3d>(self.left) {
            light_sample(cycle.time_of_day_hours, cycle.evaluate().sun_elevation_rad);
        }
    }



    fn draw(
        &mut self,
        _frame: &nara::render3d::ViewFrameContext3d,
        _: &mut wgpu::RenderPass<'_>,
        board: &mut nara::render3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let view = board.attachments();
        let wind = board.get::<nara::render3d::WindField3d>().expect("wind field published for the view");
        let temporal = view.temporal;
        view_sample(
            u32::from(view.view.viewport.physical_x > 0),
            temporal.frame_index,
            temporal.reset_geometry,
            &view.view_proj.to_cols_array(),
            &temporal.prev_world_to_clip.to_cols_array(),
            board.texture(nara::world3d::CLOUD_LIGHT_MASK).is_some() && board.get::<nara::render3d::ProjectedLightMask>().copied().is_some(),
            wind.noise_residency.is_live() && wind.params.speed == 11.0,
        );
        Ok(())
    }
}

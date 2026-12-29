use nara_app::App;
use nara_core::{Color, Vec2};
use nara_ecs::{Entity, World};
use nara_render_2d::{
    gpu::SpriteTilePass,
    lighting::{Lighting2d, LightingDefaults2d},
    material::AlphaMode,
    sprite::Sprite,
};
use nara_render_core::{
    Extent2d, ExtractedViews, PostProcessMode, RenderImage2d, RenderImagePacket, RenderTarget,
    ViewPipelineId,
    gpu::{DEFAULT_GPU_TIMEOUT, FrameReadback, WgpuImageOutput},
};
use nara_scene::spatial::Transform;

use super::{HEIGHT, PIXELS_PER_UNIT, Probe, VIEW_HEIGHT, WIDTH, fixture_for};

mod compatibility;
mod fusion;
mod influence;
mod materials;
mod raster;
mod shadows;
mod showcase;
mod tileset_maps;

const PIXEL_CENTER: Vec2 = Vec2::new(0.025, -0.025);
const TOLERANCE: f32 = 0.004;

fn scene(ambient: Color) -> (App, RenderImagePacket, Entity) {
    let image = RenderImagePacket::new(
        RenderImage2d::allocate_handle().unwrap(),
        Extent2d::new(WIDTH, HEIGHT).unwrap(),
    )
    .unwrap()
    .with_post_process_mode(PostProcessMode::Disabled)
    .with_hdr();
    let (mut app, camera) = fixture_for(image, VIEW_HEIGHT);
    app.world_mut()
        .unwrap()
        .insert_resource(LightingDefaults2d(Lighting2d { ambient }));
    (app, image, camera)
}

fn rectangle(world: &mut World, position: Vec2, size: Vec2, color: Color) -> Entity {
    world
        .spawn((
            Sprite::from_color(size, color).with_alpha_mode(AlphaMode::Opaque),
            Transform::from_translation(position.extend(0.0)),
        ))
        .id()
}

struct HdrFrame(Vec<u8>);

impl HdrFrame {
    fn read(probe: &mut Probe) -> Self {
        Self::read_report(probe).0
    }

    fn read_report(probe: &mut Probe) -> (Self, nara_render_core::gpu::RenderReport) {
        let (output, report) = probe.render_report();
        assert_eq!(
            output.target().unwrap().format,
            WgpuImageOutput::HDR_FORMAT,
            "lighting arithmetic requires linear HDR readback"
        );
        let bytes = FrameReadback::default()
            .read_image(probe.renderer.context(), &output, DEFAULT_GPU_TIMEOUT)
            .unwrap();
        (Self(bytes), report)
    }

    fn at(&self, position: Vec2) -> [f32; 4] {
        let column = (WIDTH as f32 * 0.5 + position.x * PIXELS_PER_UNIT).floor() as usize;
        let row = (HEIGHT as f32 * 0.5 - position.y * PIXELS_PER_UNIT).floor() as usize;
        assert!(column < WIDTH as usize && row < HEIGHT as usize);
        let offset = (row * WIDTH as usize + column) * 8;
        std::array::from_fn(|channel| {
            let offset = offset + channel * 2;
            let bits = u16::from_le_bytes([self.0[offset], self.0[offset + 1]]);
            let exponent = i32::from((bits >> 10) & 31);
            let fraction = f32::from(bits & 1023);
            assert!(exponent != 31, "nonfinite pixel at {position:?}");
            let magnitude = if exponent == 0 {
                fraction / 16_777_216.0
            } else {
                (1.0 + fraction / 1024.0) * 2.0_f32.powi(exponent - 15)
            };
            magnitude.copysign(if bits & 0x8000 == 0 { 1.0 } else { -1.0 })
        })
    }
}

#[track_caller]
fn assert_pixel(actual: [f32; 4], expected: [f32; 4], tolerance: f32, context: &str) {
    assert!(
        actual
            .into_iter()
            .zip(expected)
            .all(|(actual, expected)| (actual - expected).abs() <= tolerance),
        "{context}: actual {actual:?}, expected {expected:?} ± {tolerance}"
    );
}

fn finish(mut probe: Probe) {
    probe.renderer.check_errors().unwrap();
    probe.runtime.finish().unwrap();
}

fn assert_raster_settings(
    probe: &mut Probe,
    camera: Entity,
    samples: u32,
    downgraded: bool,
    raster_lighting: bool,
) {
    let view = probe
        .runtime
        .world()
        .resource::<ExtractedViews>()
        .as_slice()
        .iter()
        .find(|view| view.camera_entity == camera)
        .unwrap()
        .id;
    let target = RenderTarget::Image(probe.image.image());
    let diagnostics = probe
        .renderer
        .passes_mut()
        .view_pass_mut::<SpriteTilePass>(ViewPipelineId::RENDER_2D)
        .unwrap()
        .view_raster_diagnostics(target, view)
        .expect("a rendered view reports its raster settings");
    assert_eq!(diagnostics.sample_count, samples, "{diagnostics:?}");
    assert_eq!(
        diagnostics.msaa_downgrade.is_some(),
        downgraded,
        "{diagnostics:?}"
    );
    assert_eq!(
        diagnostics.raster_lighting, raster_lighting,
        "{diagnostics:?}"
    );
    assert!(!diagnostics.unlit_fallback, "{diagnostics:?}");
}

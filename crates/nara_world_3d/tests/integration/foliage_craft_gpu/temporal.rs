use super::*;
use nara_render_3d::{MotionVectors3d, Render3dShared};
use nara_render_core::{
    gpu::{GraphPass, PostProcessPass, PostProcessStage, RenderPassContext},
    graph::PassId,
};

// Both the R8 mask and RG16F velocity rows are aligned for direct Metal copies.
const WIDTH: u32 = 256;
const HEIGHT: u32 = 128;
const PIXELS: usize = (WIDTH * HEIGHT) as usize;
struct Probe(wgpu::Buffer);

impl PostProcessPass for Probe {
    fn required_view_transients(&self) -> &[&'static str] {
        &[
            Render3dShared::VELOCITY_LABEL,
            Render3dShared::REACTIVE_MASK_LABEL,
        ]
    }

    fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        graph: GraphPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        for (index, format, offset, stride) in [
            (1, wgpu::TextureFormat::Rg16Float, 0, 4 * WIDTH),
            (2, wgpu::TextureFormat::R8Unorm, 4 * PIXELS, WIDTH),
        ] {
            let texture = graph.read(index)?.texture.unwrap();
            assert_eq!(texture.format(), format);
            context.encoder.copy_texture_to_buffer(
                texture.as_image_copy(),
                wgpu::TexelCopyBufferInfo {
                    buffer: &self.0,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: offset as u64,
                        bytes_per_row: Some(stride),
                        ..Default::default()
                    },
                },
                texture.size(),
            );
        }
        Ok(())
    }
}

fn run_world_surfaces_probe(msaa: MsaaSamples, snapshot_env: &str) {
    let mut capture = Capture::new(WIDTH, HEIGHT);
    let buffer = capture.gpu.device().create_buffer(&wgpu::BufferDescriptor {
        label: Some("world surface probe"),
        size: (5 * PIXELS) as u64,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    capture
        .renderer
        .passes_mut()
        .register_post_process(
            PassId("test.world_surfaces"),
            PostProcessStage::BeforeToneMapping,
            Probe(buffer.clone()),
        )
        .unwrap();
    let mut world = base_world(false);
    let camera = spawn_camera(&mut world, msaa);
    world.entity_mut(camera).insert((
        MotionVectors3d { enabled: true },
        nara_render_3d::TemporalJitter3d::default(),
    ));
    world.spawn(nara_scene::WorldWind3d {
        speed: 5.0,
        turbulence: 0.8,
        noise_scale: 2.0,
        ..Default::default()
    });
    let field = Arc::new(Heightfield3dAsset::flat(17, 17, Vec2::splat(8.0), 0.0).unwrap());
    let at = |x| GlobalTransform::from_transform(Transform::from_translation(Vec3::X * x));
    world.spawn((
        FoliageField3d::new(field).with_settings(FoliageSettings3d {
            spacing: 0.15,
            min_elevation: -1.0,
            use_world_wind: true,
            wind_strength: 0.65,
            ..Default::default()
        }),
        at(-4.5),
        InheritedVisibility::VISIBLE,
    ));
    world.spawn((
        nara_world_3d::Water3d {
            size: Vec2::splat(8.0),
            infinite_ocean: false,
            wave_amplitude: 0.2,
            ..Default::default()
        },
        at(4.5),
        InheritedVisibility::VISIBLE,
    ));
    let image = capture.image();
    let view = make_view(
        image,
        camera,
        Vec3::new(0.0, 4.0, 8.0),
        Vec3::ZERO,
        Color::BLACK,
    );
    for frame in 0..3 {
        extract_interactors(
            &mut world,
            Duration::from_millis(frame.min(1) * 50),
            Duration::from_millis(if frame == 2 { 0 } else { 50 }),
        );
        capture.draw(&world, &[image], &[view]);
        let (tx, rx) = std::sync::mpsc::channel();
        let slice = buffer.slice(..);
        slice.map_async(wgpu::MapMode::Read, move |result| tx.send(result).unwrap());
        let timeout = Duration::from_secs(10);
        capture
            .gpu
            .device()
            .poll(wgpu::PollType::Wait {
                submission_index: None,
                timeout: Some(timeout),
            })
            .unwrap();
        rx.recv_timeout(timeout).unwrap().unwrap();
        let bytes = slice.get_mapped_range().unwrap();
        let (velocity, mask) = bytes.split_at(PIXELS * 4);
        let mut moving = 0;
        let mut reactive = 0;
        let mut rgba = Vec::with_capacity(4 * PIXELS);
        for (i, (&response, xy)) in mask.iter().zip(velocity.as_chunks::<4>().0).enumerate() {
            let x = i % WIDTH as usize;
            let speed = xy
                .as_chunks::<2>()
                .0
                .iter()
                .map(|&v| u16::from_le_bytes(v) & 0x7fff)
                .max()
                .unwrap();
            assert!(speed < 0x7c00);
            if x < 120 {
                assert_eq!(response, 0, "msaa={msaa:?} pixel={i}");
            }
            if frame == 0 {
                assert_eq!(speed, 0, "msaa={msaa:?} pixel={i}");
            }
            // Ignore half-float rounding noise when only the subpixel jitter changes.
            if x > 140 || frame == 2 {
                assert!(
                    speed < 0x0800,
                    "unexpected motion (msaa={msaa:?}) at pixel {i} on frame {frame}: {speed}"
                );
            }
            moving += usize::from(speed > 0x0800);
            reactive += usize::from(response > 0);
            rgba.extend_from_slice(&[0, (speed / 48).min(255) as u8, response, 255]);
        }
        if frame == 1 {
            if let Some(path) = std::env::var_os(snapshot_env) {
                write_rgba8_png(Path::new(&path), WIDTH, HEIGHT, &rgba).unwrap();
            }
            assert!(
                moving > 100,
                "moving foliage pixels (msaa={msaa:?}): {moving}"
            );
        }
        assert!(
            reactive > 100,
            "reactive water pixels (msaa={msaa:?}): {reactive}"
        );
        drop(bytes);
        buffer.unmap();
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn foliage_velocity_and_water_reactive_mask_are_visible_only_on_covered_pixels() {
    run_world_surfaces_probe(MsaaSamples::Off, "NARA_WORLD_SURFACES_SNAPSHOT");
    run_world_surfaces_probe(MsaaSamples::X4, "NARA_WORLD_SURFACES_MSAA_SNAPSHOT");
}

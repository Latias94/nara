use super::*;
use nara_render_3d::{MotionVectors3d, Render3dShared};
use nara_render_core::{
    gpu::{GraphPass, PostProcessPass, PostProcessStage, RenderPassContext},
    graph::PassId,
};

// Both the R8 mask and RGBA16F velocity rows are aligned for direct Metal copies.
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
            (1, wgpu::TextureFormat::Rgba16Float, 0, 8 * WIDTH),
            (2, wgpu::TextureFormat::R8Unorm, 8 * PIXELS, WIDTH),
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

fn probe_capture() -> (Capture, wgpu::Buffer) {
    let mut capture = Capture::new(WIDTH, HEIGHT);
    let buffer = capture.gpu.device().create_buffer(&wgpu::BufferDescriptor {
        label: Some("world surface probe"),
        size: (9 * PIXELS) as u64,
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
    (capture, buffer)
}

fn run_world_surfaces_probe(msaa: MsaaSamples, snapshot_env: &str, mrt: bool) {
    let (mut capture, buffer) = probe_capture();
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
    if mrt {
        // Seed an opaque MRT behind the animated water. The final feature replay
        // must invalidate the static depth reprojection on every covered pixel.
        world.spawn((
            Mesh3d::from_mesh(geometry::plane(Vec2::splat(20.)).unwrap()),
            StandardMaterial::default(),
            GlobalTransform::from_transform(Transform::from_xyz(0., -1., 0.)),
            InheritedVisibility::VISIBLE,
        ));
    }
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
        let (_, report) = capture.draw(&world, &[image], &[view]);
        assert_eq!(
            report
                .pass_ids(nara_render_core::RenderFrameTarget::Image(image))
                .contains(&PassId("3d.feature_depth_surfaces")),
            mrt
        );
        let bytes = probe_bytes(&capture, &buffer);
        let (velocity, mask) = bytes.split_at(PIXELS * 8);
        let mut moving = 0;
        let mut reactive = 0;
        let mut rgba = Vec::with_capacity(4 * PIXELS);
        for (i, (&response, xy)) in mask.iter().zip(velocity.as_chunks::<8>().0).enumerate() {
            let x = i % WIDTH as usize;
            let speed = xy[..4]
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
            if x > 140 && response > 0 {
                assert_eq!(
                    &xy[4..],
                    &[0; 4],
                    "animated water must reject history: {msaa:?} {i}"
                );
            }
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
    run_world_surfaces_probe(MsaaSamples::Off, "NARA_WORLD_SURFACES_SNAPSHOT", false);
    run_world_surfaces_probe(MsaaSamples::Off, "NARA_WORLD_SURFACES_MRT_SNAPSHOT", true);
    run_world_surfaces_probe(MsaaSamples::X4, "NARA_WORLD_SURFACES_MSAA_SNAPSHOT", false);
}

fn probe_bytes(capture: &Capture, buffer: &wgpu::Buffer) -> wgpu::BufferView {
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
    slice.get_mapped_range().unwrap()
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn e14_cloud_coverage_contributes_to_reactive_and_disabling_restores_zero() {
    let (mut capture, buffer) = probe_capture();
    let mut world = base_world(false);
    let camera = spawn_camera(&mut world, MsaaSamples::X4);
    world
        .entity_mut(camera)
        .insert(MotionVectors3d { enabled: true });
    let clouds = world
        .spawn(nara_world_3d::VolumetricClouds3d::default())
        .id();
    let image = capture.image();
    let eye = Vec3::new(0., 2., 0.);
    let focus = Vec3::new(0., 6.5, -10.);
    let mut view = make_view(image, camera, eye, focus, Color::BLACK);
    let pose = Transform::from_translation(eye)
        .try_looking_at(focus, Vec3::Y)
        .unwrap();
    // The cloud deck is beyond the foliage fixture's 150 m far plane.
    view.mapping = CameraProjection::Perspective {
        fov_y: 52.0_f32.to_radians(),
        near: 0.1,
        far: None,
    }
    .view_mapping(pose.affine().into(), view.viewport)
    .unwrap()
    .into();
    for enabled in [false, true, true, false] {
        world
            .get_mut::<nara_world_3d::VolumetricClouds3d>(clouds)
            .unwrap()
            .enabled = enabled;
        capture.draw(&world, &[image], &[view]);
        let bytes = probe_bytes(&capture, &buffer);
        let covered = bytes[PIXELS * 8..].iter().filter(|v| **v > 0).count();
        if enabled {
            assert!(covered > 100, "coverage={covered}");
        } else {
            assert_eq!(covered, 0);
        }
        drop(bytes);
        buffer.unmap();
    }
}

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

fn f16_to_f32(bits: u16) -> f32 {
    let sign = u32::from(bits >> 15) << 31;
    let exp = u32::from((bits >> 10) & 0x1f);
    let mant = u32::from(bits & 0x3ff);
    if exp == 0 {
        if mant == 0 {
            f32::from_bits(sign)
        } else {
            let sign_f = if sign != 0 { -1.0_f32 } else { 1.0_f32 };
            sign_f * (mant as f32) * 2.0_f32.powi(-24)
        }
    } else if exp == 31 {
        f32::from_bits(sign | (0xff << 23) | (mant << 13))
    } else {
        f32::from_bits(sign | ((exp + 112) << 23) | (mant << 13))
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn foliage_velocity_under_wind_and_view_tilt_yaw_crossing_has_no_spikes() {
    let (mut capture, buffer) = probe_capture();
    let mut world = base_world(false);
    let camera = spawn_camera(&mut world, MsaaSamples::Off);
    world.entity_mut(camera).insert((
        MotionVectors3d { enabled: true },
        nara_render_3d::TemporalJitter3d::default(),
    ));
    world.spawn(nara_scene::WorldWind3d {
        speed: 4.5,
        turbulence: 0.7,
        noise_scale: 1.8,
        ..Default::default()
    });
    let field = Arc::new(Heightfield3dAsset::flat(17, 17, Vec2::splat(10.0), 0.0).unwrap());
    world.spawn((
        FoliageField3d::new(field).with_settings(FoliageSettings3d {
            spacing: 0.14,
            blade_width: 0.09,
            min_elevation: -1.0,
            use_world_wind: true,
            wind_strength: 0.55,
            blade_arch: 0.68,
            view_tilt: 0.65,
            width_compensation: 0.90,
            wind_wave_sheen: 0.70,
            ..Default::default()
        }),
        GlobalTransform::IDENTITY,
        InheritedVisibility::VISIBLE,
    ));
    let image = capture.image();
    let view_id = RenderViewId::try_acquire().unwrap();
    // Orbit slightly across multiple tiny yaw steps so edge-on blades straddle the 90° sign flip.
    for step in 0..4u64 {
        let yaw = (step as f32 - 1.5) * 0.012;
        let eye = Vec3::new(yaw.sin() * 6.0, 2.0, yaw.cos() * 6.0);
        let view = make_view_with_id(
            view_id,
            image,
            camera,
            eye,
            Vec3::new(0.0, 0.3, 0.0),
            Color::BLACK,
            nara_render_core::RenderLayerMask::DEFAULT,
        );
        extract_interactors(
            &mut world,
            Duration::from_millis((step + 1) * 33),
            Duration::from_millis(33),
        );
        capture.draw(&world, &[image], &[view]);
        if step >= 1 {
            let bytes = probe_bytes(&capture, &buffer);
            let (velocity, _) = bytes.split_at(PIXELS * 8);
            let mut moving = 0usize;
            for (i, row) in velocity.as_chunks::<8>().0.iter().enumerate() {
                let u = f16_to_f32(u16::from_le_bytes([row[0], row[1]]));
                let v = f16_to_f32(u16::from_le_bytes([row[2], row[3]]));
                assert!(
                    u.is_finite() && v.is_finite(),
                    "non-finite foliage velocity at step={step} pixel={i}: ({u}, {v})"
                );
                let mag = u.hypot(v);
                assert!(
                    mag < 0.20,
                    "view-tilt velocity spike at step={step} pixel={i}: mag={mag} ({u}, {v})"
                );
                if mag > 1.0e-3 {
                    moving += 1;
                }
            }
            assert!(
                moving > 400,
                "expected active foliage motion vectors at step={step}, got {moving}"
            );
            drop(bytes);
            buffer.unmap();
        }
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn foliage_ortho_topdown_crossing_and_radial_translation_velocity_stay_bounded() {
    let (mut capture, buffer) = probe_capture();
    let mut world = base_world(false);
    let camera = spawn_camera(&mut world, MsaaSamples::Off);
    world
        .entity_mut(camera)
        .insert(MotionVectors3d { enabled: true });
    let field = Arc::new(Heightfield3dAsset::flat(17, 17, Vec2::splat(20.0), 0.0).unwrap());
    let grass_entity = world
        .spawn((
            FoliageField3d::new(field).with_settings(FoliageSettings3d {
                spacing: 0.16,
                blade_width: 0.085,
                min_elevation: -1.0,
                use_world_wind: false,
                wind_strength: 0.0,
                view_tilt: 0.65,
                width_compensation: 0.90,
                ..Default::default()
            }),
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
        ))
        .id();

    let image = capture.image();
    let viewport = ViewportRect::from_extent(image.extent()).unwrap();
    let ortho_view_id = RenderViewId::try_acquire().unwrap();
    let ortho_proj =
        nara_core::camera::rh::proj::directx::orthographic(-5.0, 5.0, -2.5, 2.5, 0.1, 40.0);
    // 1. Orthographic top-down crossing: forward.z crosses from -0.01 to +0.01 with zero wind.
    //    `tilt_weight == 0` in both frames so no edge-swap motion spike may appear!
    for (step, fz) in [-0.01_f32, 0.01_f32].into_iter().enumerate() {
        let pose = Transform::from_translation(Vec3::new(0.0, 10.0, 0.0))
            .with_looking_to(Vec3::new(0.0, -1.0, fz).normalize(), Vec3::NEG_Z);
        let view_mat = nara_core::Mat4::from(pose.affine().inverse());
        let view = ExtractedView {
            view_layers: nara_render_core::RenderLayerMask::DEFAULT,
            id: ortho_view_id,
            camera_entity: camera,
            target: RenderTarget::Image(image.image()),
            order: 0,
            viewport,
            mapping: nara_core::ViewMapping3d::new(ortho_proj * view_mat)
                .unwrap()
                .into(),
            load: ViewLoadOp::Clear(Color::BLACK),
        };
        extract_interactors(
            &mut world,
            Duration::from_millis((step as u64 + 1) * 16),
            Duration::from_millis(16),
        );
        capture.draw(&world, &[image], &[view]);
        if step == 1 {
            let bytes = probe_bytes(&capture, &buffer);
            let (velocity, _) = bytes.split_at(PIXELS * 8);
            let mut max_mag = 0.0_f32;
            for row in velocity.as_chunks::<8>().0 {
                let u = f16_to_f32(u16::from_le_bytes([row[0], row[1]]));
                let v = f16_to_f32(u16::from_le_bytes([row[2], row[3]]));
                assert!(u.is_finite() && v.is_finite());
                max_mag = max_mag.max(u.hypot(v));
            }
            // Genuine 0.02-radian top-down tilt at y=10m shifts ~0.2m = 0.02 NDC (<0.05 UV);
            // a bogus edge swap would add a sharp lateral spike across blades.
            assert!(
                max_mag < 0.06,
                "orthographic top-down crossing produced false edge-swap motion: max_mag={max_mag}"
            );
            drop(bytes);
            buffer.unmap();
        }
    }

    // 2. Radial camera translation through the LOD width-compensation band (45m -> 47m).
    world
        .get_mut::<FoliageField3d>(grass_entity)
        .unwrap()
        .settings
        .lod_distance = 30.0;
    let rad_view_id = RenderViewId::try_acquire().unwrap();
    for (step, z) in [45.0_f32, 47.0_f32].into_iter().enumerate() {
        let view = make_view_with_id(
            rad_view_id,
            image,
            camera,
            Vec3::new(0.0, 6.0, z),
            Vec3::new(0.0, 0.2, 0.0),
            Color::BLACK,
            nara_render_core::RenderLayerMask::DEFAULT,
        );
        extract_interactors(
            &mut world,
            Duration::from_millis((step as u64 + 1) * 16),
            Duration::from_millis(16),
        );
        capture.draw(&world, &[image], &[view]);
        if step == 1 {
            let bytes = probe_bytes(&capture, &buffer);
            let (velocity, _) = bytes.split_at(PIXELS * 8);
            let mut max_mag = 0.0_f32;
            for row in velocity.as_chunks::<8>().0 {
                let u = f16_to_f32(u16::from_le_bytes([row[0], row[1]]));
                let v = f16_to_f32(u16::from_le_bytes([row[2], row[3]]));
                assert!(u.is_finite() && v.is_finite());
                max_mag = max_mag.max(u.hypot(v));
            }
            assert!(
                max_mag < 0.08,
                "radial translation velocity spike: max_mag={max_mag}"
            );
            drop(bytes);
            buffer.unmap();
        }
    }
}

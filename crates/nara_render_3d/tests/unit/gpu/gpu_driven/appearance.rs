use super::*;
use crate::{MotionVectors3d, MultiMesh3dUpdateMetrics};

#[test]
#[ignore = "requires native Vulkan WGPU"]
fn multi_mesh_50000_color_updates_skip_geometry_and_motion() {
    const COUNT: usize = 50_000;
    let mut probe = Probe::new();
    assert_eq!(
        probe.gpu.adapter().get_info().backend,
        if cfg!(target_os = "macos") {
            wgpu::Backend::Metal
        } else {
            wgpu::Backend::Vulkan
        }
    );
    let image = image_target(750, 600);
    let readback = ImageReadback::new(&probe.gpu, image.extent());
    let mut world = World::new();
    world.insert_resource(GpuDrivenConfig::new(GpuDrivenMode::CpuDirect));
    let view = spawn_view(&mut world, image);
    world
        .entity_mut(view.camera_entity)
        .insert(MotionVectors3d::default());
    let mut records: Vec<_> = (0..COUNT)
        .map(|i| MultiMesh3dInstance {
            transform: Affine3A::from_translation(Vec3::new(
                (i % 250) as f32 * 0.03 - 3.735,
                2.985 - (i / 250) as f32 * 0.03,
                -3.0,
            )),
            ..Default::default()
        })
        .collect();
    let entity = world
        .spawn((
            MultiMesh3d::from_mesh(
                geometry::quad(Vec2::splat(0.019)).unwrap(),
                MultiMesh3dInstances::new(records.clone()).unwrap(),
            ),
            unlit([255; 3]),
        ))
        .id();
    propagate_scene(&mut world);
    for frame in 0..2 {
        let output = probe.render(&world, [(image, view)]);
        let metrics = pass(&mut probe).multi_mesh_update_metrics();
        if frame == 0 {
            assert_eq!(metrics.geometry_slots, COUNT);
            assert_eq!(metrics.draw_upload_bytes, 11_200_000);
            assert_eq!(metrics.appearance_upload_bytes, 1_600_000);
        } else {
            // Ensure the test exercises a resident previous-pose buffer.
            assert_eq!(metrics.motion_upload_bytes, 11_200_000);
        }
        probe.finish(output);
    }
    let revisions = pass(&mut probe).scene.instances.pose_revisions.clone();
    for (step, color) in [Vec4::X, Vec4::Y, Vec4::Z].into_iter().enumerate() {
        let colors: Vec<_> = (0..COUNT)
            .map(|i| {
                let stripe = (i % 250 / 25 + i / 5000) % 2 == 0;
                (if stripe { color } else { Vec4::ONE - color }).with_w(1.0)
            })
            .collect();
        {
            let mut multi = world.get_mut::<MultiMesh3d>(entity).unwrap();
            if step == 1 {
                for (record, &tint) in records.iter_mut().zip(&colors) {
                    record.color = tint;
                }
                multi.instances.set_range(0, &records).unwrap();
            } else {
                multi.instances.set_colors(0, &colors).unwrap();
            }
        }
        let output = probe.render(&world, [(image, view)]);
        let metrics = pass(&mut probe).multi_mesh_update_metrics();
        eprintln!("color update {step}: {metrics:?}");
        assert_eq!(
            metrics,
            MultiMesh3dUpdateMetrics {
                appearance_only_slots: COUNT,
                appearance_upload_bytes: 1_600_000,
                ..Default::default()
            }
        );
        assert_eq!(pass(&mut probe).scene.instances.pose_revisions, revisions);
        assert_eq!(output.report.work.draw_data_uploaded_bytes, 1_600_000);
        assert_eq!(output.report.work.dirty_draw_slots, COUNT);
        let pixels = probe.pixels(&readback, &output, image);
        for (i, tint) in colors.iter().enumerate() {
            let center = (i / 250 * 3 + 1) * 750 + (i % 250 * 3 + 1);
            assert_eq!(
                pixels[center],
                tint.to_array().map(|c| (c * 255.0) as u8),
                "slot {i}"
            );
        }
        capture_pixels(
            &format!("multi-appearance-{step}"),
            MsaaSamples::Off,
            image.extent(),
            &pixels,
        );
        probe.finish(output);
    }
    let idle = probe.render(&world, [(image, view)]);
    assert_eq!(
        pass(&mut probe).multi_mesh_update_metrics(),
        Default::default()
    );
    if let Some(snapshot) = probe.renderer.residency_snapshot() {
        assert!(snapshot.active_bytes > 0 && snapshot.active_bytes <= snapshot.reserved_bytes);
    }
    probe.finish(idle);
}

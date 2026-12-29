use super::*;
use crate::gpu::material::BindlessPlan;
use nara_asset::{TextureRef, image::AddressMode};
use nara_render_core::gpu::BindlessLeanSlots;

fn sampler(i: u8) -> SamplerDescriptor {
    let modes = [
        AddressMode::ClampToEdge,
        AddressMode::Repeat,
        AddressMode::MirrorRepeat,
    ];
    SamplerDescriptor {
        address_mode_u: modes[usize::from(i / 2 % 3)],
        address_mode_v: modes[usize::from(i / 6)],
        ..if i.is_multiple_of(2) {
            SamplerDescriptor::LINEAR_CLAMP
        } else {
            SamplerDescriptor::NEAREST_CLAMP
        }
    }
}

fn color(i: u8) -> [u8; 3] {
    [24 + 30 * (i % 8), 24 + 23 * (i / 8), 224 - i * 3]
}

fn point(i: u8) -> Vec3 {
    Vec3::new(
        (f32::from(i % 8) - 3.5) * 0.65,
        (f32::from(i / 8) - 4.) * 0.65,
        -5.,
    )
}

pub(super) fn cube_material(i: u8, filter: u8, mask: bool) -> StandardMaterial {
    let [r, g, b] = color(i);
    let texture = |rgba: [u8; 4], space, border| {
        let mut data = Vec::new();
        for y in 0..8 {
            for x in 0..8 {
                let edge = !(1..7).contains(&x) || !(1..7).contains(&y);
                data.extend(if border && edge {
                    [b, r, g, if mask { 0 } else { 255 }]
                } else {
                    rgba
                });
            }
        }
        Some(TextureBinding3d {
            texture: TextureRef::inline(
                ImageAsset::new(ImageExtent::new(8, 8), ImageFormat::Rgba8, space, data).unwrap(),
            ),
            sampler: sampler(filter),
            uv_set: Default::default(),
            uv_transform: Default::default(),
        })
    };
    StandardMaterial::from_asset(
        Material3dAsset::new(Material3dDescriptor {
            base_color_texture: texture([r, g, b, 255], ImageColorSpace::Srgb, true),
            normal_texture: texture([96 + i, 128, 255, 255], ImageColorSpace::Linear, false),
            emissive_texture: texture([b, r, g, 255], ImageColorSpace::Linear, false),
            shading_model: ShadingModel3d::Unlit,
            alpha_mode: if mask {
                AlphaMode::Mask { cutoff: 0.5 }
            } else {
                AlphaMode::Opaque
            },
            ..Default::default()
        })
        .unwrap(),
    )
}

fn scene(image: RenderImagePacket) -> (World, ExtractedView, Mesh3d, Entity) {
    let mut world = World::new();
    world.insert_resource(GpuDrivenConfig::new(GpuDrivenMode::CpuDirect));
    let view = spawn_view(&mut world, image);
    let mesh = Mesh3d::from_mesh(geometry::cuboid(Vec3::splat(0.5)).unwrap());
    let mut cubes = Vec::new();
    for i in 0..64 {
        cubes.push(
            world
                .spawn((
                    mesh.clone(),
                    Transform::from_translation(point(i)),
                    cube_material(i, i % 16, false),
                ))
                .id(),
        );
    }
    propagate_scene(&mut world);
    (world, view, mesh, cubes[0])
}

fn pass(probe: &mut Probe) -> &mut Gpu3dPass {
    probe
        .renderer
        .passes_mut()
        .view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
        .unwrap()
}

#[test]
fn bindless_slot_growth_reuses_the_group_until_capacity_is_exceeded() {
    let gpu = super::super::tests::noop_gpu(None);
    if crate::gpu::material::bindless_limits(&gpu).is_none() {
        return;
    }
    let mut probe = Probe::with_gpu(gpu);
    let image = image_target(288, 288);
    let mut world = World::new();
    world.insert_resource(GpuDrivenConfig::new(GpuDrivenMode::CpuDirect));
    let view = spawn_view(&mut world, image);
    let mesh = Mesh3d::from_mesh(geometry::cuboid(Vec3::splat(0.5)).unwrap());
    let mut count = 0;
    let mut previous = None;
    for (required, rebuilds) in [(1, 1), (2, 0), (64, 0), (65, 1), (66, 0)] {
        for i in count..required {
            world.spawn((
                mesh.clone(),
                Transform::from_translation(point(i)),
                StandardMaterial::default(),
            ));
        }
        count = required;
        propagate_scene(&mut world);
        let output = probe.render(&world, [(image, view)]);
        probe.finish(output);
        let images = &pass(&mut probe).gpu.as_ref().unwrap().images;
        let stats = images.bindless_stats().unwrap();
        assert_eq!(stats, [rebuilds, 1, 3, 1], "{required} slots");
        let buffer = images.bindless_slot_buffer().unwrap();
        assert_eq!(previous.as_ref() == Some(buffer), rebuilds == 0);
        let capacity = if required <= 64 { 64 } else { 128 };
        assert_eq!(
            buffer.size(),
            capacity * size_of::<BindlessLeanSlots>() as u64
        );
        previous = Some(buffer.clone());
    }
}

#[test]
fn bindless_slot_growth_caps_at_whole_slots_under_both_device_limits() {
    let stride = size_of::<BindlessLeanSlots>() as u64;
    let cap = 77 * stride + stride - 1;
    for (buffer, storage) in [(cap, 2 * cap), (2 * cap, cap)] {
        let limits = wgpu::Limits {
            max_buffer_size: buffer,
            max_storage_buffer_binding_size: storage,
            ..Default::default()
        };
        let allocate = |required| BindlessPlan::slot_allocation(required, 64, Some(1), 2, &limits);
        assert_eq!(allocate(77).unwrap(), Some(77));
        assert!(matches!(
            allocate(78),
            Err(WgpuRenderError::Capacity("nara_lean_material_slots"))
        ));
    }
}

#[test]
fn bindless_changed_payload_isolated_from_earlier_target_in_same_frame() {
    // A changed payload needs its own buffer even if the first target only reused
    // last frame's bytes. The replacement retains headroom for the next frame.
    let limits = wgpu::Limits::default();
    let allocate =
        |required, frame| BindlessPlan::slot_allocation(required, 512, Some(91), frame, &limits);
    assert_eq!(allocate(502, 91).unwrap(), Some(512));
    assert_eq!(allocate(4, 91).unwrap(), Some(512));
    assert_eq!(allocate(4, 92).unwrap(), None);
    assert_eq!(allocate(505, 92).unwrap(), None);
}

fn check_color(pixels: &[[u8; 4]], view: ExtractedView, i: u8, expected: [u8; 3]) {
    let p = view.world_to_viewport_3d(point(i)).unwrap();
    let actual = pixels[p.y as usize * 288 + p.x as usize];
    assert!(
        actual[..3]
            .iter()
            .zip(expected)
            .all(|(&a, b)| a.abs_diff(b) <= 1),
        "cube {i}: {actual:?} expected {expected:?}"
    );
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn bindless_lean_pixel_parity_steady_state_fallback_and_reload() {
    let gpu = shared_gpu(None);
    let caps = gpu.capabilities().material_submission;
    let limits = crate::gpu::material::bindless_limits(&gpu);
    let active = limits.is_some();
    if nara_render_core::gpu::GpuEnvConfig::from_env()
        .unwrap()
        .force_tier1
    {
        assert!(!active);
    }
    eprintln!("{caps:?}");
    let mut probe = Probe::with_gpu(gpu.clone());
    let mut reference = Probe::with_gpu(gpu);
    pass(&mut reference).force_bindful = true;
    let image = image_target(288, 288);
    let readback = ImageReadback::new(&probe.gpu, image.extent());
    let (mut world, view, mesh, first) = scene(image);
    let expected = reference.render_pixels(&world, image, view, &readback);
    assert_eq!(
        pass(&mut reference)
            .view_submission_stats(view.target, view.id)
            .unwrap()
            .draw_batches,
        64
    );
    let capacity = limits.map_or(0, |(textures, _)| textures - 3) as usize / 3;
    let admitted = capacity.min(64);
    for frame in 0..2 {
        let pixels = probe.render_pixels(&world, image, view, &readback);
        assert!(
            pixels == expected,
            "frame {frame} differs from the bindful render"
        );
        for i in 0..64 {
            check_color(&pixels, view, i, color(i));
        }
        let pass = pass(&mut probe);
        let stats = pass.view_submission_stats(view.target, view.id).unwrap();
        let batches = 64 - admitted + usize::from(active);
        assert_eq!(stats.draw_batches, batches);
        assert_eq!(stats.material_group_binds, batches);
        let counters = pass.gpu.as_ref().unwrap().images.bindless_stats();
        eprintln!("{stats:?} {counters:?}");
        assert_eq!(
            counters,
            active.then_some([1 - frame, 1 - frame, 3 + 3 * admitted, admitted.min(16)])
        );
        capture_pixels("bindless-lean", MsaaSamples::Off, image.extent(), &pixels);
    }
    world.entity_mut(first).insert(cube_material(70, 0, false));
    let pixels = probe.render_pixels(&world, image, view, &readback);
    check_color(&pixels, view, 0, color(70));
    assert!(pixels == reference.render_pixels(&world, image, view, &readback));
    // Keep the same mesh and all sixteen resident samplers. The rare seventeenth
    // descriptor must retain its bindful group alongside the shared opaque batch.
    world.spawn((
        mesh.clone(),
        Transform::from_translation(point(64)),
        cube_material(64, 16, false),
    ));
    for i in 65..=66 {
        world.spawn((
            mesh.clone(),
            Transform::from_translation(point(i)),
            StandardMaterial::from_asset(
                Material3dAsset::new(Material3dDescriptor {
                    shading_model: ShadingModel3d::Unlit,
                    ..Default::default()
                })
                .unwrap(),
            ),
        ));
    }
    world.spawn((
        mesh,
        Transform::from_translation(point(67)),
        cube_material(67, 1, true),
    ));
    world
        .entity_mut(view.camera_entity)
        .insert(crate::MotionVectors3d::default());
    propagate_scene(&mut world);
    let pixels = probe.render_pixels(&world, image, view, &readback);
    assert!(pixels == reference.render_pixels(&world, image, view, &readback));
    for i in 64..=67 {
        check_color(
            &pixels,
            view,
            i,
            if matches!(i, 65 | 66) {
                [255; 3]
            } else {
                color(i)
            },
        );
    }
    if capacity >= 65 {
        assert_eq!(
            pass(&mut probe)
                .view_submission_stats(view.target, view.id)
                .unwrap()
                .draw_batches,
            3
        );
    }
}

pub(in crate::gpu::gpu_driven) fn validate_submission(gpu: GpuContext, active: bool) {
    let mut probe = Probe::with_gpu(gpu);
    let image = image_target(288, 288);
    let (mut world, view, mesh, first) = scene(image);
    for frame in 0..2 {
        let output = probe.render(&world, [(image, view)]);
        probe.finish(output);
        let pass = pass(&mut probe);
        let stats = pass.view_submission_stats(view.target, view.id).unwrap();
        assert_eq!(stats.draw_batches, if active { 1 } else { 64 });
        assert_eq!(stats.material_group_binds, stats.draw_batches);
        // One opaque depth PSO and one opaque color PSO.
        assert_eq!(stats.pipeline_binds, 2);
        assert_eq!(
            pass.gpu.as_ref().unwrap().images.bindless_stats(),
            active.then_some([1 - frame, 1 - frame, 195, 16])
        );
    }
    world.entity_mut(first).insert(cube_material(70, 0, false));
    let output = probe.render(&world, [(image, view)]);
    probe.finish(output);
    if active {
        let stats = pass(&mut probe)
            .gpu
            .as_ref()
            .unwrap()
            .images
            .bindless_stats()
            .unwrap();
        assert_eq!(stats, [1, 1, 198, 16]);
    }
    world.spawn((
        mesh.clone(),
        Transform::from_translation(point(64)),
        cube_material(64, 16, false),
    ));
    world.spawn((
        mesh.clone(),
        Transform::from_translation(point(65)),
        StandardMaterial::default(),
    ));
    world.spawn((
        mesh,
        Transform::from_translation(point(66)),
        cube_material(66, 1, true),
    ));
    world
        .entity_mut(view.camera_entity)
        .insert(crate::MotionVectors3d::default());
    propagate_scene(&mut world);
    let output = probe.render(&world, [(image, view)]);
    probe.finish(output);
    assert_eq!(
        pass(&mut probe)
            .view_submission_stats(view.target, view.id)
            .unwrap()
            .draw_batches,
        if active { 3 } else { 67 }
    );
}

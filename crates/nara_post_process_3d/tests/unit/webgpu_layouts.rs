use nara_pbr_shader::binding_budget::{assert_webgpu_core, assert_webgpu_core_counts};
use wgpu::{BindingType, BufferBindingType, ShaderStages};

use super::ssr::ssr_layout_entries;

#[test]
fn webgpu_core_post_process_layouts() {
    use super::{DOF_FORMATS, Kernel, raster_entries};
    use nara_render_core::gpu::adapter_matrix::check;
    use nara_render_core::gpu::{
        PipelineTarget::{Compute, Raster},
        ray_tracing::scene_layout_entries,
    };
    for kind in [
        Kernel::Rcas,
        Kernel::MotionBlur,
        Kernel::DepthOfField,
        Kernel::Ssr,
    ] {
        let entries = raster_entries(kind);
        for (count, first) in [(1, "Restricted-1"), (2, "Restricted-2"), (3, "Mali-like-3")] {
            if count > 1 && !matches!(kind, Kernel::DepthOfField) {
                continue;
            }
            check(
                Raster {
                    colors: &DOF_FORMATS[..count],
                    depth: None,
                    samples: 1,
                    vertex_buffers: 0,
                },
                &[entries],
                (0, 0),
                first,
            );
        }
    }
    check(Compute, &[&ssr_layout_entries()], (0, 1), "Restricted-1");
    check(
        Compute,
        &[&ssr_layout_entries(), &scene_layout_entries()],
        (1, 1),
        "Restricted-1",
    );
    let builtins = crate::builtin::all_builtins();
    assert_eq!(
        builtins
            .iter()
            .filter(|(name, _)| *name == "SSR_RT")
            .count(),
        usize::from(cfg!(not(target_family = "wasm")))
    );
    for (name, source) in builtins {
        if name == "SSR_RT" {
            assert!(source.contains("wgpu_ray_query"));
            #[cfg(not(target_family = "wasm"))]
            assert_eq!(
                crate::builtin::SSR_RT_CS_SSR_WORKGROUP_SIZE,
                crate::builtin::SSR_CS_SSR_WORKGROUP_SIZE
            );
        } else {
            assert_webgpu_core(name, source, false);
        }
    }
    let reconstruction = assert_webgpu_core("reconstruction", crate::builtin::RECONSTRUCT(), false);
    for (name, sampled) in [("fs_tier0", 7), ("fs_tier1", 8), ("fs_spatial", 1)] {
        assert_eq!(
            reconstruction
                .iter()
                .find(|(entry, _)| entry.ends_with(name))
                .unwrap()
                .1,
            [sampled, 1, 0, 0, 1]
        );
    }
    let entries = super::reconstruction::ENTRIES;
    for slot in [6, 8] {
        assert!(matches!(
            entries[slot].ty,
            BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: false },
                ..
            }
        ));
    }
    let formats = [
        wgpu::TextureFormat::Rgba16Float,
        wgpu::TextureFormat::R32Float,
        wgpu::TextureFormat::Rgba16Float,
    ];
    for (count, first) in [(2, "Restricted-2"), (3, "Mali-like-3")] {
        check(
            Raster {
                colors: &formats[..count],
                depth: None,
                samples: 1,
                vertex_buffers: 0,
            },
            &[&entries[..count + 7]],
            (0, 0),
            first,
        );
    }
    let camera = assert_webgpu_core("camera", crate::builtin::CAMERA_POST(), false);
    for (name, counts) in [
        ("fs_ssr", [6, 0, 0, 0, 1]),
        ("fs_motion_tiles_h", [1, 0, 0, 0, 1]),
        ("fs_motion_tiles_v", [1, 0, 0, 0, 1]),
        ("fs_dof_prefilter", [2, 0, 0, 0, 1]),
        ("fs_dof_gather", [3, 1, 0, 0, 1]),
        ("fs_depth_of_field", [4, 1, 0, 0, 1]),
    ] {
        assert_eq!(
            camera
                .iter()
                .find(|(entry, _)| entry.ends_with(name))
                .unwrap()
                .1,
            counts,
            "{name}"
        );
    }
    let display = assert_webgpu_core(
        "stock color grading and other display effects",
        nara_post_process::shader::builtin::POST_EFFECTS,
        false,
    );
    assert_eq!(
        display
            .iter()
            .find(|(entry, _)| entry.ends_with("/fs_color_grading"))
            .unwrap()
            .1,
        [3, 1, 0, 0, 1],
    );
    let layouts = [
        (
            "motion blur and depth of field",
            raster_entries(Kernel::MotionBlur).to_vec(),
        ),
        ("SSR", ssr_layout_entries().to_vec()),
    ];
    let stylized = crate::stylized::PAINTERLY
        .iter()
        .chain(crate::stylized::INK_CREASE)
        .map(|stage| {
            (
                stage.fragment_entry,
                stage.layout_entries(crate::stylized::UNIFORM_SIZE),
            )
        });
    for (label, entries) in layouts.into_iter().chain(stylized) {
        for stage in [
            ShaderStages::VERTEX,
            ShaderStages::FRAGMENT,
            ShaderStages::COMPUTE,
        ] {
            let mut counts = [0; 5];
            for entry in entries
                .iter()
                .filter(|entry| entry.visibility.contains(stage))
            {
                let category = match entry.ty {
                    BindingType::Texture { .. } => 0,
                    BindingType::Sampler(_) => 1,
                    BindingType::Buffer {
                        ty: BufferBindingType::Storage { .. },
                        ..
                    } => 2,
                    BindingType::StorageTexture { .. } => 3,
                    BindingType::Buffer {
                        ty: BufferBindingType::Uniform,
                        ..
                    } => 4,
                    other => panic!("{label}: unaccounted binding {other:?}"),
                };
                counts[category] += entry.count.map_or(1, |count| count.get());
            }
            assert_webgpu_core_counts(&format!("{label}/{stage:?}"), counts);
            eprintln!("{label}/{stage:?}: {counts:?}");
        }
    }
}

#[test]
fn ssr_portable_layout_survives_rejected_ray_query_limits() {
    use nara_render_core::gpu::{
        PipelineRequirementsExt, PipelineTarget, ray_tracing::scene_layout_entries,
    };
    let inputs = ssr_layout_entries();
    let portable = PipelineTarget::Compute.requirements(&[&inputs]);
    let hybrid = PipelineTarget::Compute.requirements(&[&inputs, &scene_layout_entries()]);
    let limits = wgpu::Limits {
        max_acceleration_structures_per_shader_stage: 0,
        ..Default::default()
    };
    let flags = wgpu::DownlevelFlags::all();
    let features = wgpu::Features::EXPERIMENTAL_RAY_QUERY;
    assert!(
        portable
            .check_against_device(&limits, flags, features)
            .is_ok()
    );
    assert!(
        hybrid
            .check_against_device(&limits, flags, features)
            .is_err()
    );
    let capable = wgpu::Limits {
        max_acceleration_structures_per_shader_stage: 1,
        ..limits
    };
    assert!(
        hybrid
            .check_against_device(&capable, flags, features)
            .is_ok()
    );
}

#[test]
fn webgpu_core_multi_pass_rejects_excess_texture_bindings() {
    use crate::{MultiPassEffect, MultiPassInput, MultiPassStage};

    const OVER_BUDGET: &[MultiPassStage] = &[MultiPassStage {
        fragment_entry: "fs_main",
        inputs: &[MultiPassInput::GraphRead(0, wgpu::TextureSampleType::Depth); 17],
        output: None,
    }];
    assert!(MultiPassEffect::new("over_budget", "", 16, &[], OVER_BUDGET).is_err());
    const AT_BUDGET: &[MultiPassStage] = &[MultiPassStage {
        fragment_entry: "fs_main",
        inputs: &[MultiPassInput::GraphRead(0, wgpu::TextureSampleType::Depth); 16],
        output: None,
    }];
    let mut effect = MultiPassEffect::new("at_budget", "", 16, &[], AT_BUDGET).unwrap();
    let entries = AT_BUDGET[0].layout_entries(16);
    assert_eq!(entries.len(), 18);
    assert!(matches!(
        entries[0].ty,
        BindingType::Buffer {
            ty: BufferBindingType::Uniform,
            has_dynamic_offset: true,
            ..
        }
    ));
    effect.begin_frame();
    effect.abort_frame();
    effect.begin_frame();
    effect.clear_caches();
}

#[cfg(all(test, not(target_family = "wasm")))]
#[test]
fn ssr_rt_preserves_bindings_and_lowers_on_metal() {
    use wgpu::naga::{
        self, TypeInner,
        valid::{Capabilities, ValidationFlags, Validator},
    };
    let module = naga::front::wgsl::parse_str(crate::builtin::SSR_RT()).unwrap();
    let info = Validator::new(
        ValidationFlags::all(),
        Capabilities::default() | Capabilities::RAY_QUERY,
    )
    .validate(&module)
    .unwrap();
    assert_eq!(module.entry_points.len(), 1);
    let entry = &module.entry_points[0];
    assert_eq!(entry.workgroup_size, [8, 8, 1]);
    let mut slots = [0u32; 2];
    for (handle, var) in module.global_variables.iter() {
        let Some(binding) = var.binding else { continue };
        slots[binding.group as usize] |= 1 << binding.binding;
        if binding.group == 1 {
            assert!(!info.get_entry_point(0)[handle].is_empty());
            match binding.binding {
                0 => assert!(matches!(
                    module.types[var.ty].inner,
                    TypeInner::AccelerationStructure {
                        vertex_return: false
                    }
                )),
                1 => assert!(matches!(
                    module.types[var.ty].inner,
                    TypeInner::Array { stride: 64, .. }
                )),
                _ => panic!("unexpected scene binding {binding:?}"),
            }
        }
    }
    assert_eq!(slots, [0x3df, 0x3]);
    #[cfg(target_os = "macos")]
    {
        use naga::back::msl;
        let mut resources = msl::EntryPointResources {
            sizes_buffer: Some(3),
            ..Default::default()
        };
        for binding in module
            .global_variables
            .iter()
            .filter_map(|(_, var)| var.binding)
        {
            let mut target = msl::BindTarget::default();
            match (binding.group, binding.binding) {
                (0, 0) => target.buffer = Some(0),
                (0, 2) => target.sampler = Some(msl::BindSamplerTarget::Resource(0)),
                (1, slot) => target.buffer = Some(1 + slot as u8),
                (_, slot) => target.texture = Some(slot as u8),
            }
            resources.resources.insert(binding, target);
        }
        let options = msl::Options {
            lang_version: (3, 0),
            fake_missing_bindings: false,
            per_entry_point_map: [(entry.name.clone(), resources)].into(),
            ..Default::default()
        };
        let (_, result) = msl::write_string(&module, &info, &options, &Default::default()).unwrap();
        result.entry_point_names[0].as_ref().unwrap();
    }
}

#[test]
fn ssr_portable_preserves_hiz_binding_and_lowers_on_metal() {
    use wgpu::naga::{
        self, ImageClass, ImageDimension, ScalarKind, TypeInner,
        valid::{Capabilities, ValidationFlags, Validator},
    };
    let module = naga::front::wgsl::parse_str(crate::builtin::SSR()).unwrap();
    let info = Validator::new(ValidationFlags::all(), Capabilities::default())
        .validate(&module)
        .unwrap();
    assert_eq!(module.entry_points.len(), 1);
    let entry = &module.entry_points[0];
    assert_eq!(entry.workgroup_size, [8, 8, 1]);
    let mut slots = 0u32;
    let mut found_hiz = false;
    for (handle, var) in module.global_variables.iter() {
        let Some(binding) = var.binding else { continue };
        assert_eq!(binding.group, 0);
        slots |= 1 << binding.binding;
        if binding.binding == 9 {
            assert!(!info.get_entry_point(0)[handle].is_empty());
            assert!(matches!(
                module.types[var.ty].inner,
                TypeInner::Image {
                    dim: ImageDimension::D2,
                    arrayed: false,
                    class: ImageClass::Sampled {
                        kind: ScalarKind::Float,
                        multi: false,
                    },
                }
            ));
            found_hiz = true;
        }
    }
    assert!(found_hiz);
    assert_eq!(slots, 0x3df);
    #[cfg(target_os = "macos")]
    {
        use naga::back::msl;
        let mut resources = msl::EntryPointResources::default();
        for binding in module
            .global_variables
            .iter()
            .filter_map(|(_, var)| var.binding)
        {
            let mut target = msl::BindTarget::default();
            match (binding.group, binding.binding) {
                (0, 0) => target.buffer = Some(0),
                (0, 2) => target.sampler = Some(msl::BindSamplerTarget::Resource(0)),
                (_, slot) => target.texture = Some(slot as u8),
            }
            resources.resources.insert(binding, target);
        }
        let options = msl::Options {
            lang_version: (3, 0),
            fake_missing_bindings: false,
            per_entry_point_map: [(entry.name.clone(), resources)].into(),
            ..Default::default()
        };
        let (_, result) = msl::write_string(&module, &info, &options, &Default::default()).unwrap();
        result.entry_point_names[0].as_ref().unwrap();
    }
}

#[test]
fn ssr_pose_maps_the_mirror_patch_to_the_wall_behind_the_eye() {
    use bytemuck::Zeroable;
    use nara_core::{Mat4, Quat, Vec3};
    use nara_scene::spatial::Transform;

    let eye = Vec3::new(24., 3., 0.);
    let pose = Transform::from_translation(eye)
        .try_looking_at(Vec3::new(24., 0., -0.45), Vec3::Y)
        .unwrap();
    for parity in [-1., 1.] {
        let matrix =
            Mat4::from_scale_rotation_translation(Vec3::new(parity, 1., 1.), pose.rotation, eye);
        let mut uniform = super::CameraUniform::zeroed();
        assert!(uniform.set_ssr_pose(matrix, eye));
        let p = Vec3::new(uniform.extra[2], uniform.extra[3], uniform.tilt[3]);
        let r2 = p.length_squared();
        let q = Quat::from_vec4((2.0 * p).extend(1. - r2) / (1. + r2));
        assert_eq!(uniform.extra[1], 0.);
        for (x, y) in [(76., 124.), (115., 139.)] {
            let slope = (0.95_f32 * 0.5).tan() / 72.;
            let ray = Vec3::new((x + 0.5 - 96.) * slope, (72. - y - 0.5) * slope, -1.).normalize();
            let incident = q * Vec3::new(ray.x * uniform.extra[1].signum(), ray.y, ray.z);
            assert!(incident.abs_diff_eq(matrix.transform_vector3(ray), 1e-5));
            let floor = eye - incident * (eye.y / incident.y);
            let reflected = incident.reflect(Vec3::Y);
            let t = (2.45 - floor.z) / reflected.z;
            let hit = floor + t * reflected;
            assert!((0.02..25.).contains(&t));
            assert!(
                (19.0..29.0).contains(&hit.x) && (3.0..14.0).contains(&hit.y),
                "{hit:?}"
            );
        }
    }
}

#[test]
fn rejected_ssr_pose_preserves_the_portable_uniform() {
    use bytemuck::Zeroable;
    use nara_core::{Mat4, Vec3, Vec4};

    let mut uniform = super::CameraUniform::zeroed();
    uniform.extra = [0.75, 1.0, 0.0, 0.0];
    uniform.parameters[0] = 32.5;
    let portable = uniform;
    for (pose, eye) in [
        (Mat4::ZERO, Vec3::ZERO),
        (Mat4::from_scale(Vec3::new(1.0, 0.0, 1.0)), Vec3::ZERO),
        (
            Mat4::from_cols(Vec4::X, Vec4::X, Vec4::Z, Vec4::W),
            Vec3::ZERO,
        ),
        (
            Mat4::from_cols(Vec4::X, Vec4::Y, Vec4::Z, Vec4::ZERO),
            Vec3::ZERO,
        ),
        (Mat4::from_scale(Vec3::splat(f32::MAX)), Vec3::ZERO),
        (Mat4::from_scale(Vec3::splat(f32::MIN_POSITIVE)), Vec3::ZERO),
        (Mat4::from_translation(Vec3::splat(f32::NAN)), Vec3::ZERO),
        (Mat4::IDENTITY, Vec3::splat(f32::INFINITY)),
        (Mat4::IDENTITY, Vec3::splat(f32::NAN)),
    ] {
        assert!(!uniform.set_ssr_pose(pose, eye), "{pose:?} {eye:?}");
        assert_eq!(bytemuck::bytes_of(&uniform), bytemuck::bytes_of(&portable));
    }
    let mirror = Mat4::from_scale(Vec3::new(-2.0, 3.0, 4.0));
    assert!(uniform.set_ssr_pose(mirror, Vec3::ONE));
    assert_eq!(uniform.extra, [0.75, -1.0, 0.0, 0.0]);
    assert_eq!(uniform.parameters, portable.parameters);
}

#[test]
fn camera_uniform_growth_keeps_all_recorded_pages_until_reset() {
    use nara_render_core::gpu::GpuAllocation;

    let mut pages = super::UniformPages::<GpuAllocation>::EMPTY;
    let ids = [(); 3].map(|()| {
        let page = GpuAllocation::default();
        let id = page.id();
        pages.grow(page);
        pages.offset += 512;
        id
    });
    assert!(ids.iter().all(|id| id.is_live()));
    pages.reset();
    assert_eq!(pages.offset, 0);
    assert_eq!(ids.map(|id| id.is_live()), [false, false, true]);
    pages.reset();
    assert!(ids[2].is_live());
    drop(pages);
    assert!(!ids[2].is_live());
}

#[test]
fn rough_reflections_never_enter_glossy_history_on_either_backend() {
    for (shader, calls) in [
        (crate::builtin::SSR(), 1),
        #[cfg(not(target_family = "wasm"))]
        (crate::builtin::SSR_RT(), 2),
    ] {
        // Evaluate the compiled confidence expression at and around the glossy boundary.
        assert_eq!(shader.matches("signed_confidence(").count(), calls + 1);
        let expression = shader
            .split_once("fn signed_confidence(")
            .unwrap()
            .1
            .split_once("return ")
            .unwrap()
            .1
            .split_once(';')
            .unwrap()
            .0;
        for (roughness, sign) in [("0.1", ">"), ("0.28", ">"), ("0.3", "<")] {
            let check = format!(
                "const weight = 0.75f; const roughness = {roughness}f; const_assert (({expression}) {sign} 0.0);"
            );
            wgpu::naga::front::wgsl::parse_str(&check).unwrap();
        }
        assert!(shader.contains("select(vec4f(0.0), value, value.a > 0.0)"));
    }
}

#[test]
fn bokeh_unpremultiplication_survives_independent_fp16_rounding() {
    let shader = crate::builtin::CAMERA_POST();
    let composite = shader.split_once("fn composite_bokeh(").unwrap().1;
    let (guard, normalization) = composite.split_once("let color = ").unwrap();
    let expression = normalization.split_once(';').unwrap().0;
    let threshold = guard
        .split_once("if layer.a > ")
        .unwrap()
        .1
        .split_whitespace()
        .next()
        .unwrap();
    assert_eq!(threshold.parse::<f32>().unwrap(), 1e-4);
    let check = format!(
        "
        const POST_HALF_FLOAT_MAX = 65504.0f;
        const layer = vec4f(53632.0, 0.0, 0.0, 0.818359375);
        const_assert layer.r / layer.a == 65536.0;
        const normalized = {expression};
        const_assert normalized.r == POST_HALF_FLOAT_MAX;"
    );
    wgpu::naga::front::wgsl::parse_str(&check).unwrap();
}

#[cfg(target_os = "macos")]
#[test]
fn metal_hdr_rcas_and_foreground_bokeh() {
    use nara_render_host::OffscreenRunner;
    let gpu = match OffscreenRunner::request_gpu(Some(wgpu::Backends::METAL), None) {
        Ok(gpu) => gpu,
        Err(nara_render_core::gpu::WgpuRenderError::Device(message))
            if message.contains("metal found no adapters")
                && std::env::var_os("MTL_DEBUG_LAYER").is_none() =>
        {
            eprintln!("Skipping Metal execution on a host without an adapter");
            return;
        }
        Err(error) => panic!("Metal initialization failed: {error}"),
    };
    let device = gpu.device();
    eprintln!("Camera kernels on {}", gpu.adapter().get_info().name);
    let source = format!(
        "{}{}",
        crate::builtin::CAMERA_POST(),
        r#"
@group(0) @binding(8) var<storage, read_write> results: array<vec4f, 6>;
@compute @workgroup_size(1) fn test_camera() {
    let lo = vec3f(3.0);
    let hi = vec3f(4.0);
    results[0] = rcas(vec4f(hi, 1.0), hi, lo, hi, hi, 1.0);
    results[1] = rcas(vec4f(lo, 1.0), lo, lo, hi, lo, 1.0);
    results[2] = rcas(vec4f(hi, 1.0), hi, hi, hi, hi, 1.0);
    results[3] = rcas(vec4f(65504.0, 3.0, 5.0, 1.0), hi, lo, hi, lo, 1.0);
    let foreground = vec4f(0.25, 0.0, 0.0, 0.25);
    let focused = vec4f(0.0, 0.0, 1.0, 1.0);
    results[4] = composite_bokeh(focused, 0.0, foreground, vec4f(0.0));
    results[5] = composite_bokeh(focused, 3.0, foreground, vec4f(0.00001));
}"#
    );
    let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: None,
        source: wgpu::ShaderSource::Wgsl(source.into()),
    });
    let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: None,
        layout: None,
        module: &module,
        entry_point: Some("test_camera"),
        compilation_options: Default::default(),
        cache: None,
    });
    let size = 96;
    let buffer = |usage| {
        device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size,
            usage,
            mapped_at_creation: false,
        })
    };
    let output = buffer(wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC);
    let readback = buffer(wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST);
    let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: None,
        layout: &pipeline.get_bind_group_layout(0),
        entries: &[wgpu::BindGroupEntry {
            binding: 8,
            resource: output.as_entire_binding(),
        }],
    });
    let mut encoder = device.create_command_encoder(&Default::default());
    {
        let mut pass = encoder.begin_compute_pass(&Default::default());
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &group, &[]);
        pass.dispatch_workgroups(1, 1, 1);
    }
    encoder.copy_buffer_to_buffer(&output, 0, &readback, 0, size);
    gpu.queue().submit([encoder.finish()]);
    readback
        .slice(..)
        .map_async(wgpu::MapMode::Read, |result| result.unwrap());
    device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
    let bytes = readback.slice(..).get_mapped_range().unwrap();
    let pixels = bytemuck::cast_slice::<u8, [f32; 4]>(&bytes);
    assert!(
        pixels.iter().flatten().all(|x| (0.0..=65504.).contains(x)),
        "{pixels:?}"
    );
    assert!(
        (4.01..4.6).contains(&pixels[0][0]) && (2.5..2.99).contains(&pixels[1][0]),
        "{pixels:?}"
    );
    assert!((pixels[2][0] - 4.).abs() < 0.001);
    assert_eq!(pixels[4..], [[0.25, 0., 0.75, 1.]; 2]);
    eprintln!("Camera kernel samples {pixels:?}");
}

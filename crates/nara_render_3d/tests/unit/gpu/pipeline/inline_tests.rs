use naga::TypeInner;
#[cfg(feature = "shader-reflect")]
use naga::{AddressSpace, Binding, BuiltIn, ImageClass, ShaderStage};
#[cfg(feature = "shader-reflect")]
use nara_render_core::material::shader::has_exact_entry_points;
use nara_shader_build::wgsl::parse_wgsl;
#[cfg(feature = "shader-reflect")]
use nara_shader_build::wgsl::validate_wgsl;

use super::*;
#[cfg(feature = "shader-reflect")]
use crate::ShaderMaterial3d;
use crate::gpu::{
    clusters::ClusterView, fog::ViewFog, lighting::LightData, local_shadows::TileData,
};
#[cfg(feature = "shader-reflect")]
use nara_pbr_shader::replay;

#[test]
fn mesh_passes_combine_model_and_camera_winding() {
    use nara_core::{Mat4, Vec3, ViewMapping3d};
    use wgpu::{Face, FrontFace, PrimitiveTopology, TextureFormat};

    let passes = [
        DrawPass::Scene(
            TextureFormat::Rgba16Float,
            MsaaSamples::Off,
            OpaqueMrt::COLOR,
        ),
        DrawPass::Depth(MsaaSamples::X4, false),
        DrawPass::Motion(MsaaSamples::X4, false),
        DrawPass::Outline(MsaaSamples::X4),
    ];
    for mirror_camera in [false, true] {
        let scale_x = if mirror_camera { -1.0 } else { 1.0 };
        let affine = Mat4::from_scale(Vec3::new(scale_x, 1.0, 1.0));
        let mapping = ViewMapping3d::from_camera(affine, Mat4::IDENTITY).unwrap();
        assert_eq!(view_reflected(mapping), mirror_camera);
        assert_eq!(
            view_reflected(ViewMapping3d::new(mapping.world_to_clip_matrix()).unwrap()),
            mirror_camera
        );
        for reflected in [false, true] {
            let mesh = MeshPipeline {
                topology: PrimitiveTopology::TriangleList,
                alpha: PsoAlphaMode::Opaque,
                dithered: false,
                double_sided: false,
                reflected,
                indirect: false,
                stream: crate::gpu::pipeline::VertexStream::Rest,
                has_aux: false,
            }
            .for_view(view_reflected(mapping));
            let expected = if reflected ^ mirror_camera {
                FrontFace::Cw
            } else {
                FrontFace::Ccw
            };
            for pass in passes {
                let mesh = match PassPipeline::new(pass, mesh, false, DrawLayer::Opaque) {
                    PassPipeline::Mesh(mesh, ..)
                    | PassPipeline::Depth(mesh, ..)
                    | PassPipeline::Motion(mesh, ..)
                    | PassPipeline::Outline(mesh, ..) => mesh,
                    _ => unreachable!(),
                };
                let primitive = mesh.primitive();
                assert_eq!(primitive.cull_mode, Some(Face::Back));
                assert_eq!(primitive.front_face, expected);
            }
            for double_sided in [false, true] {
                let outline = PassPipeline::new(
                    DrawPass::MToonOutline(
                        TextureFormat::Rgba16Float,
                        MsaaSamples::Off,
                        DrawLayer::Opaque,
                    ),
                    MeshPipeline {
                        double_sided,
                        indirect: true,
                        ..mesh
                    },
                    false,
                    DrawLayer::Opaque,
                );
                let PassPipeline::MToonOutline(outline_mesh, _, _, DrawLayer::Opaque, false) =
                    outline
                else {
                    unreachable!();
                };
                assert!(outline_mesh.indirect);
                assert!(!outline_mesh.double_sided);
                let primitive = outline_mesh.mtoon_outline_primitive();
                assert_eq!(primitive.cull_mode, Some(Face::Front));
                assert_eq!(primitive.front_face, expected);
            }
            let z_write_probe = PassPipeline::new(
                DrawPass::Probe,
                MeshPipeline {
                    alpha: PsoAlphaMode::Blend(nara_asset::BlendMode::Straight),
                    ..mesh
                },
                false,
                DrawLayer::TransparentWithZWrite,
            );
            assert!(matches!(
                z_write_probe,
                PassPipeline::Mesh(_, _, _, DrawLayer::TransparentWithZWrite, ..)
            ));
            let regular_blend_probe = PassPipeline::new(
                DrawPass::Probe,
                MeshPipeline {
                    alpha: PsoAlphaMode::Blend(nara_asset::BlendMode::Straight),
                    ..mesh
                },
                false,
                DrawLayer::Transparent,
            );
            assert!(matches!(
                regular_blend_probe,
                PassPipeline::Mesh(_, _, _, DrawLayer::Transparent, ..)
            ));
        }
    }
}

#[test]
#[cfg(feature = "shader-reflect")]
fn shadow_coverage_alone_selects_custom_mask_pipelines() {
    let coverage = ShaderMaterial3d::from_wgsl(
        "fn shadow_coverage(input: ShadowCoverageInput) -> f32 { return input.base_color_alpha; }",
    )
    .unwrap();
    let lighting = ShaderMaterial3d::from_wgsl(
        "fn lighting_custom(input: LightingCustomInput) -> vec3f { return input.shaded_color; }",
    )
    .unwrap();
    let shader = coverage.shader();
    let key = MaterialPipelineKey::custom(shader);
    assert!(key.matches_custom(shader));
    assert!(!key.matches_custom(lighting.shader()));
    for alpha in [PsoAlphaMode::Opaque, PsoAlphaMode::Mask] {
        let mesh = MeshPipeline {
            topology: wgpu::PrimitiveTopology::TriangleList,
            alpha,
            dithered: false,
            double_sided: true,
            reflected: false,
            indirect: false,
            stream: crate::gpu::pipeline::VertexStream::Rest,
            has_aux: false,
        };
        for pass in [
            PassPipeline::Depth(mesh, MsaaSamples::Off, false),
            PassPipeline::Shadow(mesh),
        ] {
            assert_eq!(pass.uses_hooks(shader), alpha == PsoAlphaMode::Mask);
            assert!(!pass.uses_hooks(lighting.shader()));
        }
        assert!(!PassPipeline::Motion(mesh, MsaaSamples::Off, false).uses_hooks(shader));
        assert!(!PassPipeline::Outline(mesh, MsaaSamples::Off, false).uses_hooks(shader));
    }
}

#[test]
#[cfg(feature = "shader-reflect")]
fn pbr_permutations_preserve_entry_points_coverage_and_invariant_position() {
    let material = ShaderMaterial3d::from_wgsl(
        "fn lighting_custom(input: LightingCustomInput) -> vec3f { return input.shaded_color; }",
    )
    .unwrap();
    let expected = [
        ("vs_mesh", ShaderStage::Vertex),
        ("vs_shadow", ShaderStage::Vertex),
        ("vs_shadow_indirect", ShaderStage::Vertex),
        ("vs_mesh_aux", ShaderStage::Vertex),
        ("vs_mesh_indirect", ShaderStage::Vertex),
        ("vs_mesh_indirect_aux", ShaderStage::Vertex),
        ("vs_shadow_aux", ShaderStage::Vertex),
        ("vs_shadow_indirect_aux", ShaderStage::Vertex),
        ("fs_opaque", ShaderStage::Fragment),
        ("fs_mask", ShaderStage::Fragment),
        ("fs_blend", ShaderStage::Fragment),
        ("fs_shadow_mask", ShaderStage::Fragment),
        ("fs_shadow_lod", ShaderStage::Fragment),
        ("fs_opaque_lod", ShaderStage::Fragment),
        ("fs_mask_lod", ShaderStage::Fragment),
        ("fs_blend_lod", ShaderStage::Fragment),
        ("fs_depth_lod", ShaderStage::Fragment),
        ("fs_depth_mask_lod", ShaderStage::Fragment),
        ("fs_wireframe_lod", ShaderStage::Fragment),
        ("fs_outline_lod", ShaderStage::Fragment),
        ("fs_outline_mask_lod", ShaderStage::Fragment),
        ("fs_outline_blend_lod", ShaderStage::Fragment),
        ("fs_depth_mask", ShaderStage::Fragment),
        ("fs_wireframe", ShaderStage::Fragment),
        ("fs_outline", ShaderStage::Fragment),
        ("fs_outline_mask", ShaderStage::Fragment),
        ("fs_outline_blend", ShaderStage::Fragment),
        ("fs_xray", ShaderStage::Fragment),
        ("fs_xray_lod", ShaderStage::Fragment),
        ("fs_xray_mask", ShaderStage::Fragment),
        ("fs_xray_mask_lod", ShaderStage::Fragment),
        ("fs_bloom_mask", ShaderStage::Fragment),
        ("fs_bloom_mask_lod", ShaderStage::Fragment),
        ("fs_bloom_mask_mask", ShaderStage::Fragment),
        ("fs_bloom_mask_mask_lod", ShaderStage::Fragment),
        ("fs_bloom_mask_blend", ShaderStage::Fragment),
        ("fs_bloom_mask_blend_lod", ShaderStage::Fragment),
    ];
    for source in [
        material.shader().source(),
        PBR(),
        PBR_NO_CLOUD(),
        nara_pbr_shader::builtin::PBR_FALLBACK_FULL(),
        PBR_LEAN(),
        PBR_FALLBACK_UNLIT(),
    ] {
        let module = parse_wgsl(source).unwrap();
        let info = validate_wgsl(&module, source).unwrap();
        let mut expected = expected.to_vec();
        if source == PBR() || source == PBR_NO_CLOUD() || source == PBR_LEAN() {
            expected.extend([
                ("vs_sky", ShaderStage::Vertex),
                ("fs_sky", ShaderStage::Fragment),
            ]);
        }
        assert!(has_exact_entry_points(&module, &expected));
        for (index, entry) in module.entry_points.iter().enumerate() {
            let entry_info = info.get_entry_point(index);
            assert_eq!(
                entry_info.may_kill,
                matches!(
                    entry.name.as_str(),
                    "fs_mask"
                        | "fs_shadow_mask"
                        | "fs_depth_mask"
                        | "fs_outline_mask"
                        | "fs_xray_mask"
                        | "fs_bloom_mask_mask"
                ) || entry.name.ends_with("_lod"),
                "{}",
                entry.name,
            );
            assert_replay_contract(&module, entry, entry_info, source == PBR_FALLBACK_UNLIT());
            if matches!(
                entry.name.as_str(),
                "vs_mesh"
                    | "vs_mesh_indirect"
                    | "vs_mesh_indirect_aux"
                    | "vs_shadow"
                    | "vs_shadow_indirect"
                    | "vs_mesh_aux"
                    | "vs_shadow_aux"
                    | "vs_shadow_indirect_aux"
            ) {
                let output = entry.function.result.as_ref().unwrap();
                let position = Some(Binding::BuiltIn(BuiltIn::Position { invariant: true }));
                match &module.types[output.ty].inner {
                    TypeInner::Struct { members, .. } => {
                        assert!(members.iter().any(|member| member.binding == position));
                    }
                    _ => assert_eq!(output.binding, position),
                }
            }
        }
    }
}

#[test]
#[cfg(feature = "shader-reflect")]
fn webgpu_core_hook_v2_replay_validates_every_stock_fallback_and_custom_tier() {
    let hooks = r"
        fn vertex_displace(input: VertexDisplaceInput) -> VertexDisplacement {
            let axes = input.world_from_local_x + input.world_from_local_y + input.world_from_local_z;
            let offset = select(axes, input.instance_center_camera_relative, input.is_previous_frame || input.is_shadow_pass);
            return VertexDisplacement(offset, input.world_normal, input.world_tangent);
        }
        fn surface_override(input: SurfaceOverrideInput) -> SurfaceOverrideOutput {
            let basis = mat3x3f(input.world_from_local_x, input.world_from_local_y, input.world_from_local_z);
            return SurfaceOverrideOutput(input.base_color, basis * input.local_view_direction,
                input.metallic, input.roughness, input.ao, input.emissive, input.alpha_cutoff);
        }
        fn shadow_coverage(input: ShadowCoverageInput) -> f32 {
            return select(abs(input.local_view_direction.z), input.base_color_alpha, input.is_shadow_pass);
        }
        fn lighting_custom(input: LightingCustomInput) -> vec3f { return input.shaded_color; }
    ";
    for tier in [
        MaterialLayoutTier::FullPbr,
        MaterialLayoutTier::LeanPbr,
        MaterialLayoutTier::UnlitCustom,
    ] {
        let custom = ShaderMaterial3d::from_wgsl_with_options(
            hooks,
            crate::Material3dOptions {
                tier,
                ..Default::default()
            },
        )
        .unwrap();
        let gpu = custom.shader().gpu_source(false);
        let cloudy = custom.shader().gpu_source(true);
        let stock: &[(&str, bool)] = match tier {
            MaterialLayoutTier::FullPbr => &[
                (PBR(), false),
                (PBR_NO_CLOUD(), false),
                (PBR_FALLBACK_FULL(), false),
                (PBR_TRANSMISSION(), true),
                (PBR_TRANSMISSION_NO_CLOUD(), true),
            ],
            MaterialLayoutTier::LeanPbr => &[(PBR_LEAN(), false)],
            _ => &[],
        };
        for (base, glass) in [
            (stock_source(tier, true, false, false, false), false),
            (gpu.as_str(), false),
            (cloudy.as_str(), false),
        ]
        .into_iter()
        .chain(stock.iter().copied())
        {
            let (normal, both) = if glass {
                (
                    crate::shader::builtin::mrt_glass_normal(),
                    crate::shader::builtin::mrt_glass_both(),
                )
            } else {
                (
                    crate::shader::builtin::mrt_normal(),
                    crate::shader::builtin::mrt_both(),
                )
            };
            // Stock transmission only links MRT extensions. Ordinary transparent
            // replay reserves the same binding for fog as transmission uses for scene color.
            let mrt = [
                ("nara_motion_", normal),
                ("nara_motion_", crate::shader::builtin::mrt_velocity()),
                ("nara_motion_", both),
            ];
            let separate = [
                ("nara_surface_", crate::shader::builtin::normal_material()),
                ("nara_motion_", crate::shader::builtin::motion_material()),
                (
                    "nara_motion_",
                    crate::shader::builtin::motion_material_msaa(),
                ),
                (
                    "nara_surface_",
                    crate::shader::builtin::transparent_material(),
                ),
            ];
            for (prefix, extension) in mrt
                .into_iter()
                .chain((!glass).then_some(separate).into_iter().flatten())
            {
                let (_, linked) = replay::append_source(base, prefix, extension);
                let module = parse_wgsl(&linked).unwrap();
                let info = validate_wgsl(&module, &linked).unwrap();
                for (index, entry) in module.entry_points.iter().enumerate() {
                    assert_replay_contract(
                        &module,
                        entry,
                        info.get_entry_point(index),
                        tier == MaterialLayoutTier::UnlitCustom,
                    );
                }
            }
            if glass {
                continue;
            }
            let (prefix, source) = replay::append_source(
                base,
                "nara_surface_",
                crate::gpu::reflectance::reflectance_replay(tier),
            );
            let module = parse_wgsl(&source).unwrap_or_else(|error| panic!("{tier:?}: {error}"));
            let info =
                validate_wgsl(&module, &source).unwrap_or_else(|error| panic!("{tier:?}: {error}"));
            for (i, entry) in module.entry_points.iter().enumerate() {
                assert_replay_contract(
                    &module,
                    entry,
                    info.get_entry_point(i),
                    tier == MaterialLayoutTier::UnlitCustom,
                );
            }
            for entry in ["fs_opaque", "fs_mask", "fs_opaque_lod", "fs_mask_lod"] {
                assert!(
                    module
                        .entry_points
                        .iter()
                        .any(|function| function.name == format!("{prefix}{entry}"))
                );
            }
        }
    }
    for source in [
        crate::shader::builtin::MOTION_MESH(),
        crate::shader::builtin::MOTION_MESH_MSAA(),
    ] {
        let module = parse_wgsl(source).unwrap();
        let info = validate_wgsl(&module, source).unwrap();
        for (i, entry) in module.entry_points.iter().enumerate() {
            assert_replay_contract(&module, entry, info.get_entry_point(i), false);
        }
    }
    for cloud in [false, true] {
        // The selection mask uses fs_outline* in the regular MToon module.
        // The separate extruded hull shades its color with clustered lighting.
        let base = stock_source(MaterialLayoutTier::MToon, false, false, cloud, false);
        let module = parse_wgsl(base).unwrap();
        let info = validate_wgsl(&module, base).unwrap();
        let mut masks = 0;
        for (i, entry) in module.entry_points.iter().enumerate() {
            masks += usize::from(entry.name.starts_with("fs_outline"));
            assert_replay_contract(&module, entry, info.get_entry_point(i), false);
        }
        assert_eq!(masks, 6);
        for (prefix_base, extension, entries) in [
            (
                "nara_surface_",
                crate::gpu::reflectance::reflectance_replay(MaterialLayoutTier::MToon),
                &["fs_opaque", "fs_mask", "fs_opaque_lod", "fs_mask_lod"][..],
            ),
            (
                "nara_surface_",
                crate::shader::builtin::normal_material(),
                &[
                    "fs_normal_opaque",
                    "fs_normal_mask",
                    "fs_normal_opaque_lod",
                    "fs_normal_mask_lod",
                ][..],
            ),
            (
                "nara_surface_",
                crate::shader::builtin::transparent_material(),
                &["fs_blend", "fs_blend_lod"][..],
            ),
            (
                "nara_motion_",
                crate::shader::builtin::motion_material(),
                &["fs_opaque", "fs_mask", "fs_opaque_lod", "fs_mask_lod"][..],
            ),
            (
                "nara_motion_",
                crate::shader::builtin::motion_material_msaa(),
                &["fs_opaque", "fs_mask", "fs_opaque_lod", "fs_mask_lod"][..],
            ),
            (
                "nara_motion_",
                crate::shader::builtin::mrt_both(),
                &[
                    "mrt_fs_opaque",
                    "mrt_fs_mask",
                    "mrt_fs_opaque_lod",
                    "mrt_fs_mask_lod",
                ][..],
            ),
        ] {
            let (prefix, source) = replay::append_source(base, prefix_base, extension);
            let module = parse_wgsl(&source).unwrap();
            let info = validate_wgsl(&module, &source).unwrap();
            for (i, entry) in module.entry_points.iter().enumerate() {
                assert_replay_contract(&module, entry, info.get_entry_point(i), false);
            }
            for entry in entries {
                assert!(
                    module
                        .entry_points
                        .iter()
                        .any(|function| function.name == format!("{prefix}{entry}")),
                    "missing {prefix}{entry}"
                );
            }
        }
    }
}

#[cfg(feature = "shader-reflect")]
fn assert_replay_contract(
    module: &naga::Module,
    entry: &naga::EntryPoint,
    info: &naga::valid::FunctionInfo,
    all_entries: bool,
) {
    assert_pbr_entry_budget(module, entry, info);
    let name = entry.name.as_str();
    if entry.stage == ShaderStage::Vertex
        && let Some(output) = &entry.function.result
        && let TypeInner::Struct { members, .. } = &module.types[output.ty].inner
    {
        let mut locations = 0;
        for member in members {
            if let Some(Binding::Location { location, .. }) = member.binding {
                assert!(location < 16, "{name} uses location {location}");
                locations += 1;
            }
        }
        assert!(
            locations <= 16,
            "{name} uses {locations} inter-stage variables"
        );
    }
    if !name.contains("shadow") {
        for (handle, global) in module.global_variables.iter() {
            if global
                .binding
                .as_ref()
                .is_some_and(|b| b.group == 0 && b.binding == 6)
            {
                assert!(info[handle].is_empty(), "{name} reads shadow_camera");
            }
        }
    }
    if all_entries
        || ["shadow", "depth", "outline"]
            .iter()
            .any(|s| name.contains(s))
        || (name.contains("motion_") && !name.contains("mrt_"))
    {
        for (handle, var) in module.global_variables.iter() {
            if var
                .binding
                .as_ref()
                .is_some_and(|b| b.group == 0 && matches!(b.binding, 13 | 15))
            {
                assert!(
                    info[handle].is_empty(),
                    "{name} reads decal bindings at {:?}",
                    var.binding
                );
            }
        }
    }
}

#[cfg(feature = "shader-reflect")]
fn assert_pbr_entry_budget(
    module: &naga::Module,
    entry: &naga::EntryPoint,
    info: &naga::valid::FunctionInfo,
) {
    let (mut storage, mut uniforms, mut sampled, mut samplers) = (0, 0, 0, 0);
    for (handle, global) in module.global_variables.iter() {
        if info[handle].is_empty() {
            continue;
        }
        match global.space {
            AddressSpace::Storage { .. } => storage += 1,
            AddressSpace::Uniform => uniforms += 1,
            AddressSpace::Handle => match module.types[global.ty].inner {
                TypeInner::Image {
                    class: ImageClass::Sampled { .. } | ImageClass::Depth { .. },
                    ..
                } => sampled += 1,
                TypeInner::Image {
                    class: ImageClass::External,
                    ..
                } => {
                    sampled += 4;
                    uniforms += 1;
                    samplers += 1;
                }
                TypeInner::Sampler { .. } => samplers += 1,
                _ => {}
            },
            _ => {}
        }
    }
    let name = &entry.name;
    assert!(uniforms <= 12, "{name} uses {uniforms} uniform buffers");
    if entry.stage == ShaderStage::Fragment {
        assert!(sampled <= 14, "{name} uses {sampled} sampled textures");
        assert!(storage <= 7, "{name} uses {storage} storage buffers");
        assert!(samplers <= 16, "{name} uses {samplers} samplers");
    } else {
        assert!(storage <= 8, "{name} uses {storage} storage buffers");
        let attributes: usize = entry
            .function
            .arguments
            .iter()
            .map(
                |argument| match (&argument.binding, &module.types[argument.ty].inner) {
                    (Some(Binding::Location { .. }), _) => 1,
                    (None, TypeInner::Struct { members, .. }) => members
                        .iter()
                        .filter(|member| matches!(member.binding, Some(Binding::Location { .. })))
                        .count(),
                    _ => 0,
                },
            )
            .sum();
        assert!(
            attributes <= 16,
            "{name} uses {attributes} vertex attributes"
        );
    }
}

#[test]
fn pbr_buffer_structs_match_host_sizes() {
    let module = parse_wgsl(PBR()).unwrap();
    for (name, bytes) in [
        ("ViewData", size_of::<ViewData>()),
        ("ViewFog", size_of::<ViewFog>()),
        ("ClusterView", size_of::<ClusterView>()),
        ("DrawData", size_of::<DrawData>()),
        ("DrawAppearance", size_of::<DrawAppearance>()),
        ("SurfaceData", size_of::<SurfaceData>()),
        ("Light", size_of::<LightData>()),
        ("LocalShadowTile", size_of::<TileData>()),
    ] {
        let (_, ty) = module
            .types
            .iter()
            .find(|(_, ty)| ty.name.as_deref() == Some(name))
            .unwrap();
        let TypeInner::Struct { span, .. } = ty.inner else {
            panic!("{name} must be a buffer struct");
        };
        assert_eq!(span as usize, bytes, "{name}");
        if name == "ViewData" {
            assert_eq!(bytes, 960);
            let TypeInner::Struct { members, .. } = &ty.inner else {
                unreachable!()
            };
            assert_eq!(members.len(), ViewData::LAYOUT.len());
            for (member, &(field, host, expected)) in members.iter().zip(ViewData::LAYOUT) {
                assert_eq!(member.name.as_deref(), Some(field));
                assert_eq!(host, expected, "{field}");
                assert_eq!(member.offset as usize, host, "{field}");
            }
        }
    }
}

#[test]
#[cfg(feature = "shader-reflect")]
fn opaque_mrt_shader_variants_link_with_scene_color_wind_and_history_parameters() {
    let hook = r"
        struct MaterialParameters { scale: vec4f }
        @group(3) @binding(0) var<uniform> material_parameters: MaterialParameters;
        @group(3) @binding(1) var<storage, read> material_storage: array<vec4f>;
        fn vertex_displace(input: VertexDisplaceInput) -> VertexDisplacement {
            let wind = textureSampleLevel(world_wind_noise, world_wind_sampler, input.wind_uv, 0.0).r;
            let direction = unit(material_storage[0].xyz, vec3f(0.0, 1.0, 0.0));
            let v340282350000000000000000000000000000000f = material_parameters.scale.x;
            let offset = direction * wind * clamp(v340282350000000000000000000000000000000f, -3.4028234e38, 3.4028234e38);
            return VertexDisplacement(offset, input.world_normal, input.world_tangent);
        }
    ";
    let normal = crate::shader::builtin::mrt_normal();
    let both = crate::shader::builtin::mrt_both();
    let glass_normal = crate::shader::builtin::mrt_glass_normal();
    let glass_both = crate::shader::builtin::mrt_glass_both();
    let velocity = crate::shader::builtin::mrt_velocity();
    for tier in [
        MaterialLayoutTier::FullPbr,
        MaterialLayoutTier::LeanPbr,
        MaterialLayoutTier::UnlitCustom,
    ] {
        let options = crate::Material3dOptions {
            tier,
            uses_scene_color: true,
            vertex_bounds_padding: 1.0,
        };
        let shader = nara_pbr_shader::compile_material_3d(hook, None, options).unwrap();
        let base = shader.gpu_source(true);
        let (n, nv) = if options.supports_transmission() {
            (glass_normal, glass_both)
        } else {
            (normal, both)
        };
        for (extension, history) in [(n, false), (velocity, true), (nv, true)] {
            let (prefix, mut source) = replay::append_source(&base, "nara_motion_", extension);
            if history {
                source = shader.motion_parameter_source(&source, &prefix).unwrap();
                assert!(source.contains("v340282350000000000000000000000000000000f"));
                assert!(source.contains("-0x1.fffffep+127f"));
                assert!(source.contains(", 0x1.fffffep+127f"));
                nara_shader_build::assert_wgsl_float_literals_fit_f32("motion parameters", &source);
            }
            assert_mesh_overrides(&source, tier);
            let counts =
                nara_pbr_shader::binding_budget::assert_webgpu_core("opaque_mrt", &source, true);
            assert_eq!(
                counts
                    .iter()
                    .filter(|(name, _)| name.contains("mrt_fs_"))
                    .count(),
                4
            );
        }
    }
}

fn assert_mesh_overrides(source: &str, tier: MaterialLayoutTier) {
    let module = parse_wgsl(source).unwrap();
    let names = PbrSpecialization::default().constants();
    let expected = match tier {
        MaterialLayoutTier::FullPbr => &names[..],
        MaterialLayoutTier::LeanPbr => &names[1..],
        MaterialLayoutTier::UnlitCustom | MaterialLayoutTier::MToon => &[],
    };
    let mut checked = 0;
    for entry in &module.entry_points {
        if entry.name.starts_with("nara_motion_fs_")
            || !["fs_opaque", "fs_mask", "fs_blend"]
                .iter()
                .any(|name| entry.name.contains(name))
        {
            continue;
        }
        let mut isolated = module.clone();
        isolated
            .entry_points
            .retain(|candidate| candidate.name == entry.name);
        naga::compact::compact(&mut isolated, naga::compact::KeepUnused::No);
        let retained: Vec<_> = isolated
            .overrides
            .iter()
            .filter_map(|(_, item)| item.id)
            .collect();
        assert_eq!(
            retained.len(),
            expected.len(),
            "{}: {retained:?}",
            entry.name
        );
        for (name, _) in expected {
            assert!(
                retained.contains(&name.parse::<u16>().unwrap()),
                "{}: {retained:?} missing {name}",
                entry.name
            );
        }
        checked += 1;
    }
    assert!(checked > 0);
}

#[test]
fn stock_manifest_digests_match_the_runtime_sources() {
    for tier in [
        MaterialLayoutTier::FullPbr,
        MaterialLayoutTier::LeanPbr,
        MaterialLayoutTier::UnlitCustom,
        MaterialLayoutTier::MToon,
    ] {
        let source = stock_source(tier, false, false, true, false);
        assert_eq!(
            nara_pbr_shader::stock_shader_digest(tier),
            *blake3::hash(source.as_bytes()).as_bytes()
        );
    }
}

#[test]
fn mesh_entry_points_use_exact_tier_overrides() {
    for tier in [
        MaterialLayoutTier::FullPbr,
        MaterialLayoutTier::LeanPbr,
        MaterialLayoutTier::UnlitCustom,
        MaterialLayoutTier::MToon,
    ] {
        for cloud in [false, true] {
            for fallback in [false, true] {
                let source = stock_source(tier, fallback, false, cloud, false);
                assert_mesh_overrides(source, tier);
                nara_shader_build::assert_wgsl_float_literals_fit_f32("stock", source);
            }
            if tier == MaterialLayoutTier::MToon {
                let outline = stock_source(tier, false, false, cloud, true);
                assert_mesh_overrides(outline, tier);
                nara_shader_build::assert_wgsl_float_literals_fit_f32("mtoon_outline", outline);
            }
            assert_mesh_overrides(
                stock_source(MaterialLayoutTier::FullPbr, false, true, cloud, false),
                MaterialLayoutTier::FullPbr,
            );
        }
    }
}

#[test]
#[cfg(feature = "shader-reflect")]
fn lit_hooks_keep_fragment_constants_in_transparent_replay() {
    let direct = "fn direct_light_custom(input: DirectLightingInput) -> DirectLightingOutput {
        return DirectLightingOutput(input.stock_diffuse, input.stock_specular);
    }";
    let indirect =
        "fn indirect_light_custom(input: IndirectLightingInput) -> IndirectLightingOutput {
        return IndirectLightingOutput(input.stock_diffuse, input.stock_specular);
    }";
    let both = format!("{direct} {indirect}");
    let transparent = crate::shader::builtin::transparent_material();
    let stock =
        "fn lighting_custom(input: LightingCustomInput) -> vec3f { return input.shaded_color; }";
    let wind = "fn vertex_displace(input: VertexDisplaceInput) -> VertexDisplacement {
        let offset = textureSampleLevel(world_wind_noise, world_wind_sampler, input.wind_uv, 0.0).xyz;
        return VertexDisplacement(offset, input.world_normal, input.world_tangent);
    }";
    for tier in [MaterialLayoutTier::LeanPbr, MaterialLayoutTier::FullPbr] {
        for hooks in [stock, direct, indirect, &both] {
            let options = crate::Material3dOptions {
                tier,
                uses_scene_color: true,
                ..Default::default()
            };
            for displacement in ["", wind] {
                let authored = format!("{hooks} {displacement}");
                let shader =
                    nara_pbr_shader::compile_material_3d(&authored, None, options).unwrap();
                let source = shader.gpu_source(true);
                nara_shader_build::assert_wgsl_float_literals_fit_f32("lit hooks", &source);
                nara_pbr_shader::binding_budget::assert_webgpu_core("lit hooks", &source, true);
                let (_, combined) = replay::append_source(&source, "nara_surface_", transparent);
                assert_mesh_overrides(&combined, tier);
            }
        }
    }
}

#[test]
fn webgpu_core_bloom_mask_pipeline_layouts() {
    use nara_asset::BlendMode;
    use nara_render_core::gpu::device_capability_limits;
    use wgpu::{DownlevelFlags, Features, Limits, PrimitiveTopology};

    let core_limits = device_capability_limits(
        &Limits::default(),
        DownlevelFlags::VERTEX_STORAGE | DownlevelFlags::FRAGMENT_STORAGE,
        Features::empty(),
    );
    let caps = |format: wgpu::TextureFormat| format.guaranteed_format_features(Features::empty());

    for tier in [
        MaterialLayoutTier::FullPbr,
        MaterialLayoutTier::LeanPbr,
        MaterialLayoutTier::UnlitCustom,
        MaterialLayoutTier::MToon,
    ] {
        let material = MaterialPipelineKey {
            tier,
            bindless: false,
            custom: None,
            fallback: false,
            transmission: false,
        };
        for alpha in [
            PsoAlphaMode::Opaque,
            PsoAlphaMode::Mask,
            PsoAlphaMode::Blend(BlendMode::Straight),
        ] {
            for samples in [MsaaSamples::Off, MsaaSamples::X4] {
                let outlines: &[bool] = if tier == MaterialLayoutTier::MToon {
                    &[false, true]
                } else {
                    &[false]
                };
                for &outline in outlines {
                    let mesh = MeshPipeline {
                        topology: PrimitiveTopology::TriangleList,
                        alpha,
                        dithered: false,
                        double_sided: false,
                        reflected: false,
                        indirect: false,
                        stream: crate::gpu::pipeline::VertexStream::Rest,
                        has_aux: false,
                    };
                    let pass = PassPipeline::BloomMask(mesh, samples, outline);
                    assert_eq!(
                        pass.uses_material_group(),
                        outline || alpha != PsoAlphaMode::Opaque
                    );
                    let (pass_samples, targets, count) = pass.targets();
                    assert_eq!(pass_samples, samples);
                    assert_eq!(count, 1);
                    let target = targets[0].as_ref().expect("R8Unorm bloom mask target");
                    assert_eq!(target.format, wgpu::TextureFormat::R8Unorm);
                    assert_eq!(target.write_mask, wgpu::ColorWrites::RED);
                    let req = pass
                        .requirements(&material, None, caps)
                        .expect("bloom mask requirements");
                    req.check(&core_limits).unwrap_or_else(|err| {
                        panic!(
                            "BloomMask {tier:?}/{alpha:?}/{samples:?}/outline={outline} exceeded WebGPU Core: {err:?}"
                        )
                    });
                }
            }
        }
    }
}

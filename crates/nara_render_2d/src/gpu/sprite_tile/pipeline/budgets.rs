use super::*;
use nara_render_core::gpu::{PipelineRequirementViolation as Violation, PipelineRequirementsExt};

fn validate_device(
    declaration: &Material2dDeclaration,
    limits: &wgpu::Limits,
    draw: DrawPipelineKey,
) -> Result<(), Violation> {
    draw.with_inputs(
        Some(declaration),
        CutoffMode::Constant,
        |target, groups, vertices| {
            target
                .requirements(groups)
                .with_vertex_layouts(vertices)
                .check_against_device(limits, wgpu::DownlevelFlags::all(), wgpu::Features::empty())
        },
    )
}

#[test]
fn webgpu_core_sprite_tile_mesh_skin_back_buffer_and_particle_layouts() {
    use crate::gpu::binding_budget::{check_layout, check_lighting_layout};
    for tier in [
        LightingTier::Tiled,
        LightingTier::Raster,
        LightingTier::Unlit,
    ] {
        for projection in FORWARD_PROJECTIONS {
            let mut draw = draw(projection);
            draw.lighting_tier = tier;
            draw.with_inputs(None, CutoffMode::Constant, |_, groups, _| {
                check_lighting_layout(&format!("{projection:?}"), groups, tier)
            });
        }
    }
    draw(Projection::Particles).with_inputs(None, CutoffMode::Constant, |_, groups, _| {
        check_layout("particle draw", groups)
    });
}

#[test]
fn webgpu_core_mesh_material_alpha_and_device_limits() {
    use crate::gpu::binding_budget::check_lighting_layout;
    use crate::material::{
        BlendMode, MaterialParameterKind, MaterialParameterLayout, MaterialTextureDeclaration,
        MaterialUniformField,
    };

    let limits = wgpu::Limits::default();
    for alpha in [
        AlphaMode::Opaque,
        AlphaMode::Mask { cutoff: 0.5 },
        AlphaMode::Blend(BlendMode::Straight),
        AlphaMode::Blend(BlendMode::Premultiplied),
        AlphaMode::Blend(BlendMode::Additive),
    ] {
        let field =
            MaterialUniformField::new("test.color", "color", MaterialParameterKind::Vec4, 0)
                .unwrap();
        let declaration = Material2dDeclaration::new(
            "test.mesh",
            1,
            alpha,
            MaterialParameterLayout::new(vec![field], 16).unwrap(),
            (1..=8)
                .map(|slot| {
                    MaterialTextureDeclaration::new(
                        format!("map-{slot}"),
                        format!("map_{slot}"),
                        slot,
                    )
                    .unwrap()
                })
                .collect(),
        )
        .unwrap();
        for projection in [Projection::Mesh, Projection::SkinnedMesh] {
            let skinned = projection == Projection::SkinnedMesh;
            let mut draw = DrawPipelineKey::new(
                (wgpu::TextureFormat::Rgba8Unorm, true, true),
                alpha,
                projection,
                false,
            );
            assert_eq!(draw.alpha, alpha);
            let mut constrained = limits.clone();
            constrained.max_inter_stage_shader_variables = 7;
            assert!(
                draw.validate_interface(Some(&declaration), &constrained)
                    .is_err()
            );
            constrained.max_inter_stage_shader_variables = 8;
            draw.validate_interface(Some(&declaration), &constrained)
                .unwrap();
            constrained.max_storage_buffers_per_shader_stage = 0;
            assert_eq!(
                validate_device(&declaration, &constrained, draw).is_err(),
                skinned
            );
            draw.normal_mapped = true;
            for tier in [LightingTier::Tiled, LightingTier::Raster] {
                draw.lighting_tier = tier;
                for displaced in [false, true] {
                    draw.mesh_displacement = displaced;
                    validate_device(&declaration, &limits, draw).unwrap();
                    draw.with_inputs(Some(&declaration), CutoffMode::Constant, |_, groups, _| {
                        check_lighting_layout("mesh custom", groups, tier)
                    });
                    let mut constrained = limits.clone();
                    constrained.max_vertex_buffers = 2;
                    assert!(matches!(
                        validate_device(&declaration, &constrained, draw),
                        Err(Violation::VertexBuffers { .. })
                    ));
                    constrained = limits.clone();
                    constrained.max_bind_groups_plus_vertex_buffers = 6;
                    assert!(matches!(
                        validate_device(&declaration, &constrained, draw),
                        Err(Violation::BindGroupsPlusVertexBuffers { .. })
                    ));
                    constrained = limits.clone();
                    constrained.max_sampled_textures_per_shader_stage = 10;
                    assert!(matches!(
                        validate_device(&declaration, &constrained, draw),
                        Err(Violation::Stage(
                            nara_render_core::gpu::PipelineStage::Fragment,
                            _
                        ))
                    ));
                }
            }
        }
    }
}

#[test]
fn selected_lighting_admits_every_stock_forward_draw() {
    use nara_render_core::gpu::device_capability_limits;
    use wgpu::{DownlevelFlags as F, Features, Limits};
    let features = Features::empty();
    let check = |limits: Limits, flags: F, expected| {
        let caps = device_capability_limits(&limits, flags, features);
        let tier = LightingTier::select(&limits, &caps, |f| f.guaranteed_format_features(features));
        assert_eq!(tier, expected, "{limits:?} {flags:?}");
        for projection in FORWARD_PROJECTIONS {
            let mut key = draw(projection);
            key.lighting_tier = tier;
            let interface = key.validate_interface(None, &limits);
            if limits.max_inter_stage_shader_variables < 8 {
                assert!(
                    matches!(interface, Err(WgpuRenderError::Capacity(_))),
                    "{projection:?}"
                );
            }
            if tier == LightingTier::Unlit {
                continue;
            }
            interface.unwrap();
            for normal in [false, true] {
                key.normal_mapped = normal;
                key.flat_lit = !normal;
                for mode in [CutoffMode::Constant, CutoffMode::Gl] {
                    key.with_inputs(None, mode, |target, groups, layouts| {
                        let req = target.requirements(groups).with_vertex_layouts(layouts);
                        assert_eq!(req.check(&caps), Ok(()), "{tier:?} {projection:?}");
                    });
                }
            }
        }
    };
    for (flags, tier) in [
        (F::all(), LightingTier::Tiled),
        (F::all() - F::COMPUTE_SHADERS, LightingTier::Raster),
    ] {
        for uniforms in 2..=3 {
            for slots in 4..=8 {
                for variables in 4..=8 {
                    for sampled in 7..=16 {
                        let limits = Limits {
                            max_uniform_buffers_per_shader_stage: uniforms,
                            max_bind_groups_plus_vertex_buffers: slots,
                            max_inter_stage_shader_variables: variables,
                            max_sampled_textures_per_shader_stage: sampled,
                            ..Default::default()
                        };
                        let expected = if uniforms >= 3 && slots >= 8 && variables >= 8 {
                            tier
                        } else {
                            LightingTier::Unlit
                        };
                        check(limits, flags, expected);
                    }
                }
            }
        }
        for limits in [
            Limits {
                max_vertex_buffers: 3,
                ..Default::default()
            },
            Limits {
                max_vertex_attributes: 9,
                ..Default::default()
            },
            Limits {
                max_vertex_buffer_array_stride: 32,
                ..Default::default()
            },
            Limits {
                max_sampled_textures_per_shader_stage: 6,
                ..Default::default()
            },
            Limits {
                max_storage_buffers_per_shader_stage: 0,
                ..Default::default()
            },
        ] {
            check(limits, flags, LightingTier::Unlit);
        }
        check(
            Limits::default(),
            flags - F::VERTEX_STORAGE,
            LightingTier::Unlit,
        );
    }
}

fn draw(projection: Projection) -> DrawPipelineKey {
    DrawPipelineKey::new(
        (wgpu::TextureFormat::Rgba8Unorm, false, false),
        AlphaMode::Opaque,
        projection,
        false,
    )
}

#[test]
fn adr_022_raster_and_particle_matrix() {
    use super::super::particles::ParticleLimits;
    use wgpu::{DownlevelFlags as F, Features};
    let features = Features::empty();
    for (name, limits) in crate::gpu::binding_budget::adapters() {
        for projection in FORWARD_PROJECTIONS {
            let mut key = draw(projection);
            let req = |key: DrawPipelineKey| {
                key.with_inputs(None, CutoffMode::Constant, |target, groups, layouts| {
                    target.requirements(groups).with_vertex_layouts(layouts)
                })
            };
            let check = |key, flags| req(key).check_against_device(&limits, flags, features);
            assert_eq!(check(key, F::all()), Ok(()), "{name} {projection:?}");
            if projection == Projection::SkinnedMesh {
                assert_eq!(
                    check(key, F::all() - F::VERTEX_STORAGE),
                    Err(Violation::VertexStorage)
                );
            }
            key.lighting_tier = LightingTier::Raster;
            assert_eq!(check(key, F::all()), Ok(()), "{name} {projection:?}");
            key.lighting_tier = LightingTier::Tiled;
            assert_eq!(
                check(key, F::all()).is_ok(),
                limits.max_storage_buffers_per_shader_stage >= 3,
                "{name} {projection:?}"
            );
            assert_eq!(
                check(key, F::all() - F::FRAGMENT_STORAGE),
                Err(Violation::FragmentStorage)
            );
        }
        assert_eq!(
            ParticleLimits::admit(true, F::all(), features, &limits).is_ok(),
            limits.max_storage_buffers_per_shader_stage >= 4,
            "{name}"
        );
    }
    let limits = wgpu::Limits {
        max_compute_workgroup_storage_size: 255,
        ..Default::default()
    };
    assert!(matches!(
        ParticleLimits::admit(true, F::all(), features, &limits),
        Err(WgpuRenderError::PipelineRequirements {
            violation: Violation::WorkgroupStorage { required: 256, .. },
            ..
        })
    ));
}

#[test]
fn dynamic_mesh_admission_charges_all_physical_vertex_streams() {
    let key = draw(Projection::Dynamic(
        nara_render_data::DynamicBlend2d::Normal,
    ));
    let req = key.with_inputs(None, CutoffMode::Constant, |target, groups, layouts| {
        target.requirements(groups).with_vertex_layouts(layouts)
    });
    let check = |limits| {
        req.check_against_device(
            &limits,
            wgpu::DownlevelFlags::all(),
            wgpu::Features::empty(),
        )
    };
    assert!(matches!(
        check(wgpu::Limits {
            max_vertex_buffers: req.vertex_buffers - 1,
            ..Default::default()
        }),
        Err(Violation::VertexBuffers { .. })
    ));
    assert!(matches!(
        check(wgpu::Limits {
            max_vertex_attributes: req.vertex_attributes - 1,
            ..Default::default()
        }),
        Err(Violation::VertexAttributes { .. })
    ));
    assert!(matches!(
        check(wgpu::Limits {
            max_vertex_buffer_array_stride: req.vertex_stride as u32 - 1,
            ..Default::default()
        }),
        Err(Violation::VertexStride { .. })
    ));
}

//! Reflect the shipped shader variants only in tests. Particle compute and draw
//! reuse binding numbers, so count reachable globals separately for each entry.
use crate::shader::builtin;
use naga::{AddressSpace, ImageClass, ShaderStage, TypeInner, valid};

const WEBGPU_CORE: [u32; 5] = [16, 8, 8, 4, 12];
const TILED_FRAGMENT: [u32; 5] = [14, 1, 3, 0, 4];
// 1 main + 5 lighting + 1 three-layer GI texture_2d_array + 8 custom material textures.
pub(crate) const TILED_GI_FRAGMENT: [u32; 5] = [15, 1, 3, 0, 4];
const RASTER_FRAGMENT: [u32; 5] = [15, 1, 0, 0, 4];

// Explicit layouts also charge unused entries to every visible stage.
pub(super) fn check_layout(name: &str, groups: &[&[wgpu::BindGroupLayoutEntry]]) {
    check_layout_with_limit(name, groups, WEBGPU_CORE);
}

pub(super) fn check_lighting_layout(
    name: &str,
    groups: &[&[wgpu::BindGroupLayoutEntry]],
    tier: super::lighting::LightingTier,
) {
    check_layout_with_limit(name, groups, fragment_limit(tier));
}

fn fragment_limit(tier: super::lighting::LightingTier) -> [u32; 5] {
    if tier == super::lighting::LightingTier::Raster {
        RASTER_FRAGMENT
    } else {
        TILED_GI_FRAGMENT
    }
}

fn check_layout_with_limit(
    name: &str,
    groups: &[&[wgpu::BindGroupLayoutEntry]],
    fragment: [u32; 5],
) {
    use nara_render_core::gpu::{PipelineRequirements, PipelineRequirementsExt};
    assert!(groups.len() <= 4, "{name} exceeds four bind groups");
    for group in groups {
        let mut slots = std::collections::BTreeSet::new();
        for entry in *group {
            assert!(entry.count.is_none(), "{name} requires bindless admission");
            assert!(
                slots.insert(entry.binding),
                "{name} duplicate slot {}",
                entry.binding
            );
        }
        assert!(
            group.len() <= 16,
            "{name} group has {} bindings",
            group.len()
        );
    }
    let req = PipelineRequirements::from_bind_group_layouts(groups);
    req.check_against_device(
        &wgpu::Limits::default(),
        wgpu::DownlevelFlags::all(),
        wgpu::Features::empty(),
    )
    .unwrap_or_else(|error| panic!("{name}: {error:?}"));
    for (stage, c, limit) in [
        ("vertex", req.vertex, WEBGPU_CORE),
        ("fragment", req.fragment, fragment),
        ("compute", req.compute, WEBGPU_CORE),
    ] {
        check_limit(
            &format!("{name}/{stage}"),
            [
                c.sampled_textures,
                c.samplers,
                c.storage_buffers + c.writable_storage_buffers,
                c.storage_textures + c.writable_storage_textures,
                c.uniform_buffers,
            ],
            limit,
        );
    }
}

fn check_stage(label: &str, counts: [u32; 5]) {
    check_limit(label, counts, WEBGPU_CORE);
}

fn check_limit(label: &str, counts: [u32; 5], limit: [u32; 5]) {
    // Sampled textures, samplers, storage buffers, storage textures, uniform buffers.
    assert!(
        counts.into_iter().zip(limit).all(|(used, max)| used <= max),
        "{label} stage counts {counts:?} exceed {limit:?}"
    );
}

fn check(name: &str, source: &str, fragment: [u32; 5]) -> (usize, usize) {
    let module = naga::front::wgsl::parse_str(source)
        .unwrap_or_else(|e| panic!("{name} {}", e.emit_to_string(source)));
    let validated =
        valid::Validator::new(valid::ValidationFlags::all(), valid::Capabilities::all())
            .validate(&module)
            .unwrap_or_else(|e| panic!("{name} {}", e.emit_to_string(source)));
    // Include the union of vertex and fragment declarations, even when the
    // two stages use disjoint entries in a shared group. Compute entry points
    // have independent layouts and may reuse the same slots for other types.
    let mut raster_groups: [std::collections::BTreeSet<u32>; 4] = Default::default();
    let mut compute = 0;
    let mut uses_gi = false;
    for (i, entry) in module.entry_points.iter().enumerate() {
        let label = format!("{name}/{}", entry.name);
        let info = validated.get_entry_point(i);
        let mut groups = [0u32; 4];
        let mut counts = [0u32; 5];
        for (handle, var) in module.global_variables.iter() {
            let Some(binding) = &var.binding else {
                continue;
            };
            if info[handle].is_empty() {
                continue;
            }
            let (ty, count) = match module.types[var.ty].inner {
                TypeInner::BindingArray {
                    base,
                    size: naga::ArraySize::Constant(n),
                } => (base, n.get()),
                _ => (var.ty, 1),
            };
            let category = match (var.space, &module.types[ty].inner) {
                (
                    AddressSpace::Handle,
                    TypeInner::Image {
                        class: ImageClass::Storage { .. },
                        ..
                    },
                ) => 3,
                (AddressSpace::Handle, TypeInner::Image { .. }) => 0,
                (AddressSpace::Handle, TypeInner::Sampler { .. }) => 1,
                (AddressSpace::Storage { .. }, _) => 2,
                (AddressSpace::Uniform, _) => 4,
                _ => panic!("{label} unexpected binding {binding:?}"),
            };
            if binding.group == 3 && binding.binding == 10 && entry.stage == ShaderStage::Fragment {
                assert!(
                    matches!(
                        module.types[ty].inner,
                        TypeInner::Image {
                            dim: naga::ImageDimension::D2,
                            arrayed: true,
                            class: ImageClass::Sampled {
                                kind: naga::ScalarKind::Float,
                                multi: false
                            }
                        }
                    ),
                    "{label}"
                );
                uses_gi = true;
            }
            counts[category] += count;
            groups[binding.group as usize] += count;
            if entry.stage != ShaderStage::Compute {
                raster_groups[binding.group as usize].insert(binding.binding);
            }
        }
        assert!(
            groups.iter().all(|&n| n <= 16),
            "{label} bindings per group {groups:?}"
        );
        if entry.stage == ShaderStage::Fragment {
            check_limit(&label, counts, fragment);
        } else {
            check_stage(&label, counts);
        }
        if entry.stage == ShaderStage::Compute {
            if name.starts_with("GI ") {
                assert_eq!(counts[3], 1, "{label}");
            }
            compute += 1;
            let [x, y, z] = entry.workgroup_size;
            assert!(
                x <= 256 && y <= 256 && z <= 64 && x * y * z <= 256,
                "{label} workgroup {x}x{y}x{z}"
            );
        }
    }
    for (group, slots) in raster_groups.iter().enumerate() {
        assert!(
            slots.len() <= 16,
            "{name} raster group {group} bindings {slots:?}"
        );
    }
    if fragment == TILED_GI_FRAGMENT
        && module
            .entry_points
            .iter()
            .any(|entry| entry.stage == ShaderStage::Fragment)
    {
        assert!(uses_gi, "{name} has no reachable GI array");
    }
    (compute, module.entry_points.len() - compute)
}

#[test]
fn webgpu_core_sprite_tile_mesh_skin_canvas_mask_and_back_buffer() {
    // BackBufferSprite2d replaces the group-zero main texture on the quad.
    for (name, source) in builtin::all_builtins() {
        if matches!(
            name,
            "GPU_PARTICLES_2D"
                | "GI_2D_RADIANCE"
                | "GI_2D_CASCADES"
                | "SHADOW_FIELD_2D"
                | "TILED_LIGHTS_2D"
                | "LIGHTING_2D"
                | "LIGHTING_2D_RASTER"
        ) {
            continue;
        }
        let hooked;
        let source = if name.ends_with("_MATERIAL") {
            // Exercise all texture slots in both reachable stages, including the
            // skinned normal variant that also reads the JFA field and tile bins.
            let mut shader = source.to_owned();
            let mut samples = Vec::new();
            for binding in 1..=8 {
                shader.push_str(&format!(
                    "\n@group(1) @binding({binding}) var image_{binding}: texture_2d<f32>;"
                ));
                samples.push(format!(
                    "textureSampleLevel(image_{binding}, sprite_sampler, uv, 0.0)"
                ));
            }
            shader.push_str(&format!(
                r"
                @group(1) @binding(0) var<uniform> params: vec4f;
                fn all_maps(uv: vec2f) -> vec4f {{ return ({}) * params; }}
                fn material_fragment(sampled:vec4f,tint:vec4f,uv:vec2f)->vec4f {{
                    return sampled * tint * all_maps(uv) * nara_view.viewport.z;
                }}",
                samples.join(" + ")
            ));
            if name.contains("DISPLACED") {
                shader.push_str(
                    r"
                    fn mesh_vertex_displace(position: vec2f, uv: vec2f) -> vec2f {
                        return all_maps(uv).xy * nara_view.virtual_elapsed;
                    }",
                );
            }
            hooked = shader;
            &hooked
        } else {
            source
        };
        let fragment = if name.contains("NORMAL") || name.contains("FORWARD") {
            if name.contains("RASTER") {
                RASTER_FRAGMENT
            } else {
                TILED_GI_FRAGMENT
            }
        } else {
            WEBGPU_CORE
        };
        assert!(check(name, source, fragment).1 > 0, "{name}");
    }
}

#[test]
fn webgpu_core_tiled_lighting_and_shadow_field() {
    assert_eq!(
        check("tiled lights", builtin::TILED_LIGHTS_2D(), WEBGPU_CORE).0,
        1
    );
    assert_eq!(check("JFA", builtin::SHADOW_FIELD_2D(), WEBGPU_CORE).0, 3);
}

#[test]
fn webgpu_core_tiled_composite_rgb_and_alpha() {
    assert_eq!(
        check("Tiled composite", builtin::LIGHTING_2D(), TILED_FRAGMENT),
        (0, 4)
    );
}

#[test]
fn webgpu_core_raster_composite_rgb_and_alpha() {
    assert_eq!(
        check(
            "Raster composite",
            builtin::LIGHTING_2D_RASTER(),
            RASTER_FRAGMENT
        ),
        (0, 4)
    );
}

#[test]
fn webgpu_core_gpu_particle_compute_and_draw() {
    let (compute, draw) = check("particles", builtin::GPU_PARTICLES_2D(), WEBGPU_CORE);
    assert_eq!(compute, 3);
    assert!(draw >= 3);
}

#[test]
fn webgpu_core_combat_material_variants() {
    for binding in crate::material::combat_fx::samples() {
        let generation = binding.generation();
        let shader = generation.shader();
        for (name, source, fragment) in [
            ("flat", shader.source(), WEBGPU_CORE),
            ("NORMAL", shader.normal_shader_source(), TILED_GI_FRAGMENT),
            ("FORWARD", shader.forward_shader_source(), TILED_GI_FRAGMENT),
        ] {
            let label = format!("{} {name}", generation.declaration().id());
            assert!(check(&label, source, fragment).1 > 0);
        }
    }
}

#[test]
fn webgpu_core_tiled_gi_reserves_one_sampled_array() {
    assert_eq!(
        check("GI radiance", builtin::GI_2D_RADIANCE(), WEBGPU_CORE),
        (1, 0)
    );
    assert_eq!(
        check("GI cascades", builtin::GI_2D_CASCADES(), WEBGPU_CORE),
        (2, 0)
    );
    let mut expected = TILED_FRAGMENT;
    expected[0] += 1;
    assert_eq!(TILED_GI_FRAGMENT, expected);
    check_stage("tiled GI fragment", TILED_GI_FRAGMENT);
}

/// ADR-022 adapter matrix, including the two native extension rows.
pub(super) fn adapters() -> impl Iterator<Item = (&'static str, wgpu::Limits)> {
    [
        ("Restricted-1", 1, 1, 8, 1),
        ("Restricted-2", 2, 1, 16, 2),
        ("Mali-like-3", 3, 2, 16, 3),
        ("Mobile-4", 4, 2, 16, 4),
        ("Native-6", 6, 2, 16, 4),
        ("Native-7", 7, 2, 16, 4),
        ("Portable-Core", 8, 4, 16, 8),
        ("Native-High", 16, 8, 32, 8),
    ]
    .into_iter()
    .map(|(name, buffers, storage, sampled, colors)| {
        (
            name,
            wgpu::Limits {
                max_storage_buffers_per_shader_stage: buffers,
                max_storage_textures_per_shader_stage: storage,
                max_sampled_textures_per_shader_stage: sampled,
                max_color_attachments: colors,
                ..Default::default()
            },
        )
    })
}

use super::*;
use wgpu::{TextureFormat, TextureUsages as Usage};

fn inputs() -> ChainInputs {
    ChainInputs {
        extent: Extent2d::new(160, 90).unwrap(),
        format: TextureFormat::Rgba16Float,
        samples: MsaaSamples::Off,
        transient_saves_memory: false,
        seed_prior: false,
        steps: RasterSteps::default(),
        wants_scene_color: false,
        needs_screen_depth: false,
        needs_final_depth: false,
        prior_depth: false,
        surface_depth: false,
        opaque_history: false,
        feature_needs_opaque_depth: false,
        fuse_surfaces: false,
    }
}

#[test]
fn repeated_plan_keeps_attachment_topology_across_view_variants() {
    for mask in 0..512 {
        let bit = |n: u32| mask & (1 << n) != 0;
        let (msaa, hdr, ssr, decals, transparent) = (bit(0), bit(1), bit(2), bit(3), bit(4));
        let (overlay, screen, z_write, snapshot) = (bit(5), bit(6), bit(7), bit(8));
        let format = if hdr {
            TextureFormat::Rgba16Float
        } else {
            TextureFormat::Rgba8Unorm
        };
        let request = ChainInputs {
            format,
            samples: if msaa {
                MsaaSamples::X4
            } else {
                MsaaSamples::Off
            },
            needs_final_depth: overlay,
            needs_screen_depth: screen,
            wants_scene_color: snapshot,
            steps: RasterSteps {
                reflectance: ssr,
                needs_decals: decals,
                sorted: transparent,
                has_transparent_z_write: z_write,
                ..Default::default()
            },
            ..inputs()
        };
        let first = request.plan();
        let second = request.plan();
        assert_eq!(first, second, "mask {mask}");
        let ViewPlan3d { color, depth, .. } = first;
        let later = transparent || z_write;
        assert_eq!(color.raster.format, format);
        assert_eq!(color.apply_opaque_delta, msaa && later && hdr);
        assert!(!color.raster.usage.contains(Usage::TRANSIENT_ATTACHMENT));
        assert_eq!(color.raster.sample_count, if msaa { 4 } else { 1 });
        assert_eq!(depth.raster.sample_count, color.raster.sample_count);
        assert_eq!(
            color.raster.usage.contains(Usage::TEXTURE_BINDING),
            !msaa || hdr && ssr
        );
        assert_eq!(
            color.opaque_resolves_final,
            msaa && !later && !ssr && !decals
        );
        assert_eq!(color.decal_resolves_final, msaa && !later && !ssr && decals);
        assert_eq!(
            color.snapshot.is_some(),
            (snapshot || msaa) && (later || ssr)
        );
        if let Some(copy) = color.snapshot {
            assert_eq!(copy.sample_count, 1);
            assert_eq!(copy.format, format);
            assert!(copy.usage.contains(Usage::TEXTURE_BINDING));
        }
        let reuse = msaa && ssr && overlay && !screen;
        assert_eq!(depth.reuse_reflection_depth, reuse);
        assert_eq!(depth.resolve_final, msaa && overlay && (z_write || reuse));
        assert_eq!(
            depth.resolve_early,
            msaa && (screen || overlay && !z_write && !reuse)
        );
        assert_eq!(
            depth.raster.usage.contains(Usage::TEXTURE_BINDING),
            msaa && overlay || screen || decals || ssr
        );
        assert!(!depth.raster.usage.contains(Usage::TRANSIENT_ATTACHMENT));
        assert_eq!(
            first.first_transparent,
            if z_write {
                Some(TRANSPARENT_Z_WRITE)
            } else {
                transparent.then_some(TRANSPARENT)
            }
        );
    }
}

#[test]
fn transparent_hook_and_depth_resolve_follow_the_first_live_layer() {
    let mut request = inputs();
    request.samples = MsaaSamples::X4;
    request.steps = RasterSteps {
        has_transparent_z_write: true,
        has_pre_oit_transparent: true,
        weighted: true,
        sorted: true,
        ..Default::default()
    };
    assert_eq!(request.plan().first_transparent, Some(TRANSPARENT_Z_WRITE));
    request.steps.has_transparent_z_write = false;
    assert_eq!(request.plan().first_transparent, Some(TRANSPARENT_PRE_OIT));
    request.steps.has_pre_oit_transparent = false;
    assert_eq!(request.plan().first_transparent, Some(OIT_ACCUM));
    assert!(
        request
            .plan()
            .depth
            .raster
            .usage
            .contains(Usage::TEXTURE_BINDING)
    );
    request.steps.weighted = false;
    assert_eq!(request.plan().first_transparent, Some(TRANSPARENT));
    assert!(
        !request
            .plan()
            .depth
            .raster
            .usage
            .contains(Usage::TEXTURE_BINDING)
    );
}

#[test]
fn attachment_intents_preserve_load_and_never_opt_into_discard() {
    for role in [AttachmentRole::Color, AttachmentRole::Depth] {
        for load in [false, true] {
            let intent = attachment_intent(role, load);
            assert_eq!(intent.role, role);
            assert_eq!(
                intent.initial,
                if load {
                    AttachmentInitial::Load
                } else {
                    AttachmentInitial::Clear
                }
            );
            assert_eq!(intent.full_coverage, !load);
            assert!(intent.continuation && !intent.discard);
        }
    }
}

use nara_render_core::graph::{RenderGraph, ResourceId};

type CpuGraph = RenderGraph<PooledTextureDescriptor, ViewStepId>;

impl ColorGraph for CpuGraph {
    type Handle = ResourceId;
    fn delta(&mut self, id: PassId, reads: [ResourceId; 3], dest: ResourceId) {
        self.add_pass(id, SSR_DELTA, &reads, &[dest], &[]);
    }
    fn allocate(&mut self, key: GraphResourceKey, desc: PooledTextureDescriptor) -> ResourceId {
        self.transient(key.name, desc)
    }
    fn version(&mut self, previous: ResourceId) -> ResourceId {
        self.next_version(previous)
    }
    fn seed(&mut self, id: PassId, step: ViewStepId, source: ResourceId, dest: ResourceId) {
        self.add_pass(id, step, &[source], &[dest], &[]);
    }
}

fn inspect_resolve(
    desc: PooledTextureDescriptor,
    intent: AttachmentIntent,
) -> nara_render_core::gpu::AttachmentWriteInfo {
    let mut graph = CpuGraph::new();
    let samples = graph.transient("samples", desc);
    let resolved = graph.import("resolved");
    graph.add_pass(PassId("resolve"), OPAQUE, &[], &[samples, resolved], &[]);
    let compiled = graph.compile().unwrap();
    nara_render_core::gpu::AttachmentWriteInfo::new(
        Some(texture::COLOR),
        intent,
        compiled.write_is_discardable(samples),
        Some(&compiled.slot_descriptors()[compiled.slot(samples).unwrap()]),
    )
}

#[test]
fn memoryless_opaque_requires_a_single_clear_and_final_resolve() {
    use nara_render_core::Color;
    for saves in [false, true] {
        for (load, index, full, seed) in [
            (ViewLoadOp::Clear(Color::BLACK), 1, false, false),
            (ViewLoadOp::ClearViewport(Color::BLACK), 0, false, false),
            (ViewLoadOp::ClearViewport(Color::BLACK), 1, true, false),
            (ViewLoadOp::ClearViewport(Color::BLACK), 1, false, true),
            (ViewLoadOp::Load, 0, true, false),
            (ViewLoadOp::Load, 1, true, true),
        ] {
            let plan = ChainInputs {
                transient_saves_memory: saves,
                samples: MsaaSamples::X4,
                seed_prior: needs_prior_color(load, index, false, full),
                steps: RasterSteps {
                    motion: true,
                    shading_normals: true,
                    ..Default::default()
                },
                ..inputs()
            }
            .plan();
            let color = plan.color;
            assert_eq!(color.seed_prior, seed);
            assert_eq!(matches!(color.opaque_load(load), wgpu::LoadOp::Load), seed);
            assert!(color.opaque_resolves_final);
            assert_eq!(plan.opaque_resolve_store(), wgpu::StoreOp::Discard);
            let memoryless = saves && !seed;
            let usage = if memoryless {
                Usage::TRANSIENT_ATTACHMENT
            } else {
                Usage::TEXTURE_BINDING
            };
            assert_eq!(color.raster.usage, Usage::RENDER_ATTACHMENT | usage);
            let info = inspect_resolve(color.raster, color.opaque_intent());
            assert_eq!(info.write_is_discardable, memoryless);
            assert_eq!(info.attachment_eligible_for_memoryless, memoryless);
            assert!(
                !plan
                    .depth
                    .raster
                    .usage
                    .contains(Usage::TRANSIENT_ATTACHMENT)
            );
        }
    }
}

#[test]
fn msaa_rejects_fusion_even_when_requested_with_after_opaque() {
    let plan = ChainInputs {
        samples: MsaaSamples::X4,
        fuse_surfaces: true,
        transient_saves_memory: true,
        steps: RasterSteps {
            after_opaque: true,
            shading_normals: true,
            motion: true,
            ..Default::default()
        },
        ..inputs()
    }
    .plan();
    assert_eq!(plan.mrt, crate::gpu::pipeline::OpaqueMrt::COLOR);
    assert!(plan.color.surface_replay);
    assert_eq!(
        plan.color.raster.usage,
        Usage::RENDER_ATTACHMENT | Usage::TRANSIENT_ATTACHMENT
    );
    assert_eq!(plan.opaque_resolve_store(), wgpu::StoreOp::Discard);
}

#[test]
fn inline_opaque_resolve_discards_samples_with_features_and_ssr() {
    for (after_opaque, reflectance) in [(true, false), (false, true), (true, true)] {
        for (saves, seed_prior) in [(false, false), (true, false), (true, true)] {
            let plan = ChainInputs {
                samples: MsaaSamples::X4,
                transient_saves_memory: saves,
                seed_prior,
                steps: RasterSteps {
                    after_opaque,
                    reflectance,
                    ..Default::default()
                },
                ..inputs()
            }
            .plan();
            let color = plan.color;
            assert_eq!(plan.mrt, crate::gpu::pipeline::OpaqueMrt::COLOR);
            assert_eq!(color.opaque_resolves_final, !reflectance);
            assert_eq!(color.snapshot.is_some(), reflectance);
            if let Some(snapshot) = color.snapshot {
                assert_eq!(snapshot.sample_count, 1);
                assert!(snapshot.usage.contains(Usage::TEXTURE_BINDING));
                assert!(!snapshot.usage.contains(Usage::TRANSIENT_ATTACHMENT));
            }
            assert!(!color.apply_opaque_delta);
            assert_eq!(plan.opaque_resolve_store(), wgpu::StoreOp::Discard);
            let memoryless = saves && !seed_prior;
            let mut usage = Usage::RENDER_ATTACHMENT;
            usage.set(Usage::TRANSIENT_ATTACHMENT, memoryless);
            usage.set(Usage::TEXTURE_BINDING, reflectance && !memoryless);
            assert_eq!(color.raster.usage, usage);
            let info = inspect_resolve(color.raster, color.opaque_intent());
            assert_eq!(info.attachment_eligible_for_memoryless, memoryless);
        }
    }
}

#[test]
fn memoryless_excludes_continuations_and_feature_passes() {
    let base = RasterSteps::default();
    for steps in [
        RasterSteps {
            needs_decals: true,
            ..base
        },
        RasterSteps {
            has_mtoon_outline: true,
            ..base
        },
        RasterSteps {
            scene_color_opaque: true,
            ..base
        },
        RasterSteps {
            after_opaque: true,
            needs_decals: true,
            ..base
        },
        RasterSteps {
            before_transparent: true,
            ..base
        },
        RasterSteps {
            has_transparent_z_write: true,
            ..base
        },
        RasterSteps {
            has_pre_oit_transparent: true,
            ..base
        },
        RasterSteps {
            weighted: true,
            ..base
        },
        RasterSteps {
            sorted: true,
            ..base
        },
        RasterSteps {
            reflectance: true,
            sorted: true,
            ..base
        },
        RasterSteps {
            after_transparent: true,
            ..base
        },
        RasterSteps {
            empty_step: Some(CLEAR),
            ..base
        },
    ] {
        let plan = ChainInputs {
            transient_saves_memory: true,
            samples: MsaaSamples::X4,
            steps,
            ..inputs()
        }
        .plan();
        let color = plan.color;
        assert!(
            !color.raster.usage.contains(Usage::TRANSIENT_ATTACHMENT),
            "{steps:?}"
        );
        assert!(!color.opaque_intent().discard, "{steps:?}");
    }
    let single = ChainInputs {
        transient_saves_memory: true,
        ..inputs()
    }
    .plan();
    assert!(
        !single
            .color
            .raster
            .usage
            .contains(Usage::TRANSIENT_ATTACHMENT)
    );
}

#[test]
fn only_first_outline_scratch_can_be_memoryless() {
    for first in [false, true] {
        for saves in [false, true] {
            let (desc, intent) = attachments::outline_scratch(inputs().extent, first, saves);
            assert_eq!(desc.sample_count, 4);
            assert_eq!(intent.role, AttachmentRole::Mask);
            assert_eq!(intent.initial == AttachmentInitial::Load, !first);
            let eligible = first && saves;
            assert_eq!(desc.usage.contains(Usage::TRANSIENT_ATTACHMENT), eligible);
            assert!(!desc.usage.contains(Usage::TEXTURE_BINDING));
            let info = inspect_resolve(desc, intent);
            assert_eq!(info.write_is_discardable, eligible);
            assert_eq!(info.attachment_eligible_for_memoryless, eligible);
        }
    }
}

#[test]
fn replaying_frozen_color_chain_declares_identical_graph_versions() {
    for samples in [MsaaSamples::Off, MsaaSamples::X4] {
        for seed_prior in [false, true] {
            let plan = ChainInputs {
                samples,
                seed_prior,
                wants_scene_color: true,
                steps: RasterSteps {
                    sorted: true,
                    ..Default::default()
                },
                ..inputs()
            }
            .plan();
            let declare = || {
                let mut graph = CpuGraph::new();
                let prior = graph.import("scene");
                let mut seeded = false;
                let color = plan.color.plan(&mut graph, prior, || seeded = true);
                assert_eq!(seeded, samples == MsaaSamples::X4 && seed_prior);
                assert_eq!(
                    graph.same_root(prior, color.output),
                    samples == MsaaSamples::Off
                );
                assert_eq!(color.input.is_some(), seed_prior);
                if let Some(input) = color.input {
                    assert!(graph.same_root(input, color.output));
                    assert_ne!(input, color.output);
                }
                assert!(!graph.same_root(color.snapshot.unwrap(), color.output));
                graph.add_pass(
                    PassId("3d.opaque"),
                    OPAQUE,
                    color.input.as_slice(),
                    &[color.output],
                    &[],
                );
                graph
            };
            let first = declare();
            let second = declare();
            assert_eq!(first, second);
            assert_eq!(
                first.compile().unwrap().passes(),
                second.compile().unwrap().passes()
            );
        }
    }
}

#[test]
fn empty_msaa_views_use_single_sample_attachments_and_no_resolves() {
    for step in [CLEAR, CLEAR_VIEWPORT, VIEW_METADATA] {
        let plan = ChainInputs {
            samples: MsaaSamples::X4,
            needs_final_depth: true,
            steps: RasterSteps {
                empty_step: Some(step),
                motion: true,
                ..Default::default()
            },
            ..inputs()
        }
        .plan();
        assert_eq!(plan.steps.empty_step, Some(step));
        assert_eq!(plan.color.raster.sample_count, 1);
        assert_eq!(plan.depth.raster.sample_count, 1);
        assert!(!plan.depth.resolve_early && !plan.depth.resolve_final);
        assert!(plan.steps.motion);
    }
}

#[test]
fn isolated_layers_start_transparent_and_shared_loads_seed_once() {
    use nara_render_core::Color;
    for (load, index, isolated, full, expected) in [
        (ViewLoadOp::Clear(Color::BLACK), 1, false, false, false),
        (
            ViewLoadOp::ClearViewport(Color::BLACK),
            1,
            true,
            false,
            false,
        ),
        (
            ViewLoadOp::ClearViewport(Color::BLACK),
            1,
            false,
            true,
            false,
        ),
        (
            ViewLoadOp::ClearViewport(Color::BLACK),
            1,
            false,
            false,
            true,
        ),
        (ViewLoadOp::Load, 1, true, false, false),
        (ViewLoadOp::Load, 0, false, true, false),
        (ViewLoadOp::Load, 1, false, true, true),
    ] {
        let plan = ChainInputs {
            samples: MsaaSamples::X4,
            seed_prior: needs_prior_color(load, index, isolated, full),
            ..inputs()
        }
        .plan();
        let mut graph = CpuGraph::new();
        let scene = graph.import("scene");
        let color = plan.color.plan(&mut graph, scene, || {});
        graph.add_pass(
            PassId("3d.opaque_sky"),
            OPAQUE,
            color.input.as_slice(),
            &[color.output],
            &[],
        );
        let compiled = graph.compile().unwrap();
        assert_eq!(
            compiled
                .passes()
                .iter()
                .filter(|p| p.id == PassId("3d.msaa_seed"))
                .count(),
            usize::from(expected)
        );
    }
}

#[test]
fn depth_store_preserves_live_writes_and_intermediate_fused_and_glass_passes() {
    use raster::{color_depth_store, physical_depth_store};
    use wgpu::StoreOp::{Discard, Store};
    let plan = ChainInputs {
        fuse_surfaces: true,
        steps: RasterSteps {
            shading_normals: true,
            after_opaque: true,
            sorted: true,
            transmission_depth: true,
            ..Default::default()
        },
        ..inputs()
    }
    .plan();
    let split = plan.mrt != crate::gpu::pipeline::OpaqueMrt::COLOR && plan.steps.after_opaque;
    assert!(split);
    for live in [false, true] {
        let mut graph = CpuGraph::new();
        let depth = graph.transient("depth", plan.depth.raster);
        graph.add_pass(PassId("depth"), DEPTH, &[], &[depth], &[]);
        let next = graph.next_version(depth);
        graph.add_pass(PassId("opaque"), OPAQUE, &[depth], &[next], &[]);
        if live {
            graph.add_pass(PassId("reader"), TRANSPARENT, &[next], &[], &[]);
        }
        let discardable = graph.compile().unwrap().write_is_discardable(next);
        assert_eq!(discardable, !live);
        let expected = if live { Store } else { Discard };
        assert_eq!(color_depth_store(false, discardable), Store);
        let store = color_depth_store(true, discardable);
        assert_eq!(store, expected);
        assert_eq!(physical_depth_store(store, !split), Store);
        assert_eq!(physical_depth_store(store, true), expected);
        for (last, vfx) in [(false, false), (true, true), (true, false)] {
            let finished = plan.glass_finishes_sorted(last, vfx);
            assert_eq!(
                physical_depth_store(store, finished),
                if last && !vfx { expected } else { Store }
            );
        }
    }
}

#[test]
fn glass_owns_only_the_last_sorted_resolve() {
    for after_transparent in [false, true] {
        let plan = ChainInputs {
            samples: MsaaSamples::X4,
            steps: RasterSteps {
                sorted: true,
                transmission_depth: true,
                after_transparent,
                ..Default::default()
            },
            ..inputs()
        }
        .plan();
        assert!(plan.glass_finishes_sorted(true, false));
        assert!(!plan.glass_finishes_sorted(false, false));
        assert!(!plan.glass_finishes_sorted(true, true));
        assert_eq!(plan.sorted_resolves(), !after_transparent);
        assert_eq!(plan.feature_resolves(AFTER_TRANSPARENT), after_transparent);
    }
}

#[test]
fn opaque_background_uses_the_mesh_attachment_set() {
    for (normal, velocity) in [(true, false), (false, true), (true, true)] {
        let plan = ChainInputs {
            fuse_surfaces: true,
            steps: RasterSteps {
                shading_normals: normal,
                motion: velocity,
                ..Default::default()
            },
            ..inputs()
        }
        .plan();
        assert_eq!(
            plan.mrt.count(),
            1 + usize::from(normal) + usize::from(velocity)
        );
        assert_eq!((plan.mrt.normal, plan.mrt.velocity), (normal, velocity));
        assert!(!plan.color.surface_replay);
    }
}

#[test]
fn ssr_four_sample_graph_reuses_slots_within_desktop_surface_budget() {
    use nara_render_core::gpu::RenderMemoryBudget;
    for (w, h) in [(2560, 1440), (3840, 2160)] {
        let extent = Extent2d::new(w, h).unwrap();
        let pixels = u64::from(w) * u64::from(h);
        let budget = RenderMemoryBudget::desktop().for_surfaces(pixels);
        let transient = budget - budget / 4;
        for surfaces in [false, true] {
            let plan = ChainInputs {
                extent,
                samples: MsaaSamples::X4,
                needs_final_depth: surfaces,
                surface_depth: surfaces,
                steps: RasterSteps {
                    reflectance: true,
                    sorted: true,
                    motion: surfaces,
                    shading_normals: surfaces,
                    ..Default::default()
                },
                ..inputs()
            }
            .plan();
            assert!(plan.color.apply_opaque_delta && plan.color.preserve_decal_color);
            let hdr = PooledTextureDescriptor::target(extent, reflectance::FORMAT);
            let mut graph = CpuGraph::new();
            let scene = graph.transient("scene.color", hdr);
            let depth = graph.transient("depth", plan.depth.raster);
            graph.add_pass(PassId("3d.depth_prepass"), DEPTH, &[], &[depth], &[]);
            let color = plan.color.plan(&mut graph, scene, || panic!("fresh layer"));
            let opaque = color.snapshot.unwrap();
            graph.add_pass(
                PassId("3d.opaque_sky"),
                OPAQUE,
                &[depth],
                &[color.output, opaque],
                &[],
            );
            let center = graph.transient("center", plan.depth.reflection_depth.unwrap());
            let [surface, f0, env] =
                ["surface", "f0", "environment"].map(|name| graph.transient(name, hdr));
            graph.add_pass(
                PassId("3d.reflectance"),
                REFLECTANCE,
                &[depth],
                &[surface, f0, env, center],
                &[],
            );
            let composite = graph.transient("post.color", hdr);
            graph.add_pass(
                PassId("nara.3d.ssr"),
                ViewStepId::new("ssr"),
                &[opaque, center, surface, f0, env],
                &[composite],
                &[],
            );
            let updated = plan
                .color
                .apply_delta(&mut graph, color.output, opaque, composite);
            assert!(graph.same_root(color.output, updated));
            let resolved = graph.next_version(scene);
            let last = graph.next_version(updated);
            graph.add_pass(
                PassId("3d.transparent"),
                TRANSPARENT,
                &[depth, updated],
                &[last, resolved],
                &[],
            );
            let mut outputs = vec![resolved];
            if surfaces {
                let mut msaa_scratch =
                    multisampled_color_descriptor(extent, reflectance::FORMAT, 4);
                msaa_scratch.usage |= Usage::TEXTURE_BINDING;
                let velocity_samples = graph.transient("velocity samples", msaa_scratch);
                graph.add_pass(
                    PassId("3d.velocity_samples"),
                    MOTION,
                    &[depth],
                    &[velocity_samples],
                    &[],
                );
                let motion = graph.transient(
                    "motion",
                    PooledTextureDescriptor::target(extent, crate::gpu::motion::FORMAT),
                );
                graph.add_pass(
                    PassId("velocity"),
                    MOTION_RESOLVE,
                    &[velocity_samples, depth],
                    &[motion],
                    &[],
                );
                assert!(plan.depth.reuse_reflection_depth);
                let closest = graph.next_version(center);
                graph.add_pass(
                    PassId("3d.depth_resolve"),
                    DEPTH_RESOLVE,
                    &[depth],
                    &[closest],
                    &[],
                );
                let normals = graph.transient("normals", gtao::normal_descriptor(extent));
                graph.add_pass(PassId("normal"), NORMAL, &[closest], &[normals], &[]);
                let scratch = graph.transient("normal samples", msaa_scratch);
                graph.add_pass(
                    PassId("3d.shading_normals"),
                    SHADING_NORMALS,
                    &[depth],
                    &[scratch],
                    &[],
                );
                let shaded = graph.next_version(normals);
                graph.add_pass(
                    PassId("3d.shading_normals_resolve"),
                    SHADING_NORMALS_RESOLVE,
                    &[depth, scratch, normals],
                    &[shaded],
                    &[],
                );
                outputs.extend([motion, shaded, closest]);
            }
            graph.add_pass(PassId("post"), VIEW_METADATA, &outputs, &[], &[]);
            let compiled = graph
                .compile_with_reuse(|d| !d.usage.contains(Usage::COPY_DST))
                .unwrap();
            assert!(
                !compiled
                    .passes()
                    .iter()
                    .any(|p| p.id == PassId("3d.ssr_msaa_seed"))
            );
            let slots = compiled.slot_descriptors();
            assert_eq!(
                slots
                    .iter()
                    .filter(|d| d.sample_count == 4 && d.format == hdr.format)
                    .count(),
                1
            );
            let size = |d: &PooledTextureDescriptor| {
                assert_eq!(d.mip_level_count, 1);
                d.format.theoretical_memory_footprint(d.size) * u64::from(d.sample_count)
            };
            let bytes: u64 = slots.iter().map(size).sum();
            // Four-channel motion can reuse a retired HDR slot.
            assert_eq!(bytes, pixels * 92);
            assert!(bytes <= transient, "{bytes} > {transient}");
            assert!(2 * 8 * pixels <= budget / 4);
            // A frame leases all physical slots at once. Model descriptor-matched
            // acquisition and byte-capped FIFO eviction at submission retirement.
            let misses = |limit: u64| {
                let mut idle = std::collections::VecDeque::new();
                let mut misses = [0usize; 3];
                for count in &mut misses {
                    for &desc in slots {
                        if let Some(i) = idle.iter().position(|d| *d == desc) {
                            idle.remove(i);
                        } else {
                            *count += 1;
                        }
                    }
                    for &desc in slots {
                        idle.push_back(desc);
                        while idle.iter().map(size).sum::<u64>() > limit {
                            idle.pop_front();
                        }
                    }
                }
                misses
            };
            assert_eq!(misses(transient), [slots.len(), 0, 0]);
            assert!(misses(bytes - 1)[2] > 0);
        }
    }
}

#[test]
fn signed_ssr_blending_preserves_sample_contrast_and_alpha() {
    let [subtract, add] = reflectance::delta_targets();
    for target in [&subtract, &add] {
        assert_eq!(target.format, reflectance::FORMAT);
        assert_eq!(target.write_mask, wgpu::ColorWrites::COLOR);
        let blend = target.blend.unwrap().color;
        assert_eq!(blend.src_factor, wgpu::BlendFactor::One);
        assert_eq!(blend.dst_factor, wgpu::BlendFactor::One);
    }
    let apply = |target: &wgpu::ColorTargetState, dst: f32, src: f32| match target
        .blend
        .unwrap()
        .color
        .operation
    {
        wgpu::BlendOperation::ReverseSubtract => dst - src,
        wgpu::BlendOperation::Add => dst + src,
        other => panic!("unexpected blend {other:?}"),
    };
    let opaque = [1., 0.5, 1., 0.5];
    let mean = opaque.iter().sum::<f32>() / 4.;
    for composite in [0.25, mean, 1.25] {
        let updated = opaque.map(|c| apply(&add, apply(&subtract, c, mean), composite));
        assert_eq!(updated.iter().sum::<f32>() / 4., composite);
        assert_eq!(updated[0] - updated[1], opaque[0] - opaque[1]);
    }
}

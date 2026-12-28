use super::*;
use wgpu::{TextureFormat, TextureUsages as Usage};

fn inputs() -> ChainInputs {
    ChainInputs {
        extent: Extent2d::new(160, 90).unwrap(),
        format: TextureFormat::Rgba16Float,
        samples: MsaaSamples::Off,
        seed_prior: false,
        steps: RasterSteps::default(),
        wants_scene_color: false,
        needs_screen_depth: false,
        needs_final_depth: false,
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
            snapshot && (later || ssr) || msaa && ssr
        );
        if let Some(copy) = color.snapshot {
            assert_eq!(copy.sample_count, 1);
            assert_eq!(copy.format, format);
            assert!(copy.usage.contains(Usage::TEXTURE_BINDING));
        }
        assert_eq!(depth.resolve_final, msaa && overlay && z_write);
        assert_eq!(depth.resolve_early, msaa && (screen || overlay && !z_write));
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

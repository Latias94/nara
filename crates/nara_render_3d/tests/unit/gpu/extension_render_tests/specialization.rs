use super::*;
#[path = "specialization_parity.rs"]
mod parity;
use crate::{
    AreaLight3d, DirectionalLight, EnvironmentMap, Fog3d, FogMode3d, IrradianceProbe3d,
    IrradianceSh3d, LightCookie3d, Lightmap3d, LightmapAtlas3d, LightmapUvSet, Material3dOptions,
    MaterialLayoutTier, PbrSpecialization as Spec, PbrSpecializationPolicy as Policy, PointLight,
    PsoPrewarmDemand, ReflectionProbe3d, ShaderMaterial3d, ShadowConfig3d, ShadowFilterMode,
};
use Policy::{CoarseLighting, FineGrained, SelectiveLighting};
use nara_asset::image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat};
use nara_pbr_shader::{PsoManifest, PsoPassMask};
use nara_render_core::ViewPipelineId;

fn pass(renderer: &mut Renderer) -> &mut Gpu3dPass {
    renderer
        .passes_mut()
        .view_pass_mut::<Gpu3dPass>(ViewPipelineId::RENDER_3D)
        .unwrap()
}

fn selective() -> Policy {
    SelectiveLighting(
        Spec::FOG
            .with(Spec::COOKIES, true)
            .with(Spec::AREA_LIGHTS, true),
    )
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn policy_change_rebuilds_pipeline_cache_and_prewarm_inventory() {
    let gpu = request_gpu();
    let mut p = Gpu3dPass::default();
    assert_eq!(p.specialization_policy(), FineGrained);
    let mut row = super::pso::stock();
    row.passes = PsoPassMask::MESH;
    p.set_pso_manifest_with_shaders(PsoManifest::new([row]).unwrap(), []);
    for d in [
        PsoPrewarmDemand::default(),
        PsoPrewarmDemand::default().fog(true),
        PsoPrewarmDemand::default().gi(true),
    ] {
        let fmt = wgpu::TextureFormat::Rgba16Float;
        p.queue_startup_pso_material(fmt, MsaaSamples::Off, d, row);
        p.queue_background_pso_view(fmt, MsaaSamples::X4, d);
    }
    let mut rows = 0;
    for (policy, count) in [
        (FineGrained, 3),
        (CoarseLighting, 1),
        (selective(), 2),
        (FineGrained, 3),
    ] {
        p.set_specialization_policy(policy);
        assert_eq!(p.startup_prewarm_report().unwrap().planned, 0);
        assert!(p.frame_pso_stats().epoch.is_empty());
        let a = p.step_startup_prewarm(&gpu, None).unwrap().unwrap();
        let b = p.step_background_prewarm(&gpu, 32).unwrap().unwrap();
        let keys = count * lean_mesh_layouts(&p);
        for report in [a, b] {
            assert_eq!(
                (report.planned, report.compiled, report.resident),
                (keys, keys, keys)
            );
        }
        rows += 2 * count;
        assert_eq!(p.startup_prewarm.as_ref().unwrap().rows_processed, rows);
        p.set_specialization_policy(policy);
        assert_eq!(p.frame_pso_stats().epoch["mesh"].attempts, 2 * keys);
        assert!(p.step_startup_prewarm(&gpu, None).unwrap().is_none());
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn prewarm_lanes_deduplicate_fixed_tier_rows_before_expansion() {
    let gpu = request_gpu();
    let mut lean = super::pso::stock();
    lean.passes = PsoPassMask::MESH;
    lean.tier = MaterialLayoutTier::LeanPbr;
    let mut transmission = super::pso::stock();
    transmission.passes = PsoPassMask::MESH;
    transmission.uses_scene_color = true;
    let rows = [lean, transmission];
    let mut p = Gpu3dPass::default();
    p.set_specialization_policy(selective());
    p.set_pso_manifest_with_shaders(PsoManifest::new(rows).unwrap(), []);
    let fmt = wgpu::TextureFormat::Rgba16Float;
    for tier2 in [false, true] {
        let demand = PsoPrewarmDemand::default().tier2(tier2);
        for row in rows {
            p.queue_startup_pso_material(fmt, MsaaSamples::Off, demand, row);
        }
        p.queue_background_pso_view(fmt, MsaaSamples::X4, demand);
    }
    let critical = p.step_startup_prewarm(&gpu, None).unwrap().unwrap();
    // Only the lean row expands. Transmission always uses one full layout.
    let keys = lean_mesh_layouts(&p) + 1;
    assert_eq!(critical.resident, keys);
    assert_eq!(
        p.startup_prewarm.as_ref().unwrap().rows_processed,
        rows.len()
    );
    let lazy = p.step_background_prewarm(&gpu, 32).unwrap().unwrap();
    assert_eq!(lazy.resident, keys);
    assert_eq!(
        p.startup_prewarm.as_ref().unwrap().rows_processed,
        2 * rows.len()
    );
}

fn camera(world: &mut World) -> Entity {
    let mut camera = Camera::pbr_3d();
    camera.pbr_mut().unwrap().msaa = MsaaSamples::Off;
    world.spawn((camera, HdrSettings::linear())).id()
}

fn scene() -> (World, Entity, Entity) {
    let mut world = scene_world();
    world.insert_resource(ShadowConfig3d {
        cascade_resolution: 128,
        local_shadow_resolution: 128,
        local_shadow_budget: 6,
        shadow_distance: 8.0,
        ..Default::default()
    });
    let eye = camera(&mut world);
    let receiver = spawn_quad(
        &mut world,
        Vec2::splat(0.94),
        Vec3::NEG_Z * 3.,
        material(Material3dDescriptor::default()),
    );
    (world, eye, receiver)
}

fn material(desc: Material3dDescriptor) -> StandardMaterial {
    StandardMaterial::from_asset(Arc::new(Material3dAsset::new(desc).unwrap()))
}

fn sun(world: &mut World, shadows: bool) -> Entity {
    world
        .spawn((
            DirectionalLight {
                shadows_enabled: shadows,
                ..Default::default()
            },
            Transform {
                rotation: Quat::from_rotation_y(0.45),
                ..Default::default()
            },
        ))
        .id()
}

fn cookie() -> LightCookie3d {
    LightCookie3d::from_image(
        ImageAsset::new(
            ImageExtent::new(2, 2),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            [
                [255, 30, 0, 255],
                [40, 255, 20, 255],
                [20, 60, 230, 255],
                [255; 4],
            ]
            .concat(),
        )
        .unwrap(),
    )
}

fn probe() -> ReflectionProbe3d {
    let sky =
        EnvironmentMap::try_cubemap(1, std::array::from_fn(|_| vec![[0.2, 0.4, 0.1]])).unwrap();
    ReflectionProbe3d::new(sky, Vec3::splat(5.0))
}

fn toggle(world: &mut World, eye: Entity, bit: Spec) {
    let pose = Transform::from_xyz(0.3, 0., -1.);
    match bit {
        Spec::AREA_LIGHTS => {
            world.spawn((
                AreaLight3d {
                    intensity: 5.,
                    range: 6.,
                    ..Default::default()
                },
                pose,
            ));
        }
        Spec::LOCAL_SHADOWS => {
            world.spawn((
                PointLight {
                    shadows_enabled: true,
                    range: 6.,
                    intensity: 5.,
                    ..Default::default()
                },
                pose,
            ));
        }
        Spec::COOKIES => {
            world.spawn((
                PointLight {
                    intensity: 5.,
                    range: 6.,
                    shadows_enabled: false,
                    ..Default::default()
                },
                cookie(),
                pose,
            ));
        }
        Spec::DIRECTIONAL_SHADOW => {
            sun(world, true);
        }
        Spec::GI => {
            world.spawn((
                IrradianceProbe3d::new(
                    Vec3::splat(5.),
                    IrradianceSh3d::from_constant(Color::rgb(0.4, 0.2, 0.1)),
                ),
                pose,
            ));
        }
        Spec::PROBES => {
            world.spawn((probe(), pose));
        }
        Spec::FOG => {
            world.entity_mut(eye).insert(Fog3d {
                mode: FogMode3d::Linear { start: 0., end: 6. },
                color: Color::rgb(0.1, 0.2, 0.4),
                ..Default::default()
            });
        }
        _ => assert_eq!(bit, Spec::default()),
    }
}

const BITS: [Spec; 7] = [
    Spec::AREA_LIGHTS,
    Spec::LOCAL_SHADOWS,
    Spec::COOKIES,
    Spec::DIRECTIONAL_SHADOW,
    Spec::GI,
    Spec::PROBES,
    Spec::FOG,
];

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn coarse_lighting_toggles_create_zero_mesh_pipelines() {
    let gpu = request_gpu();
    let image = image_target(64, 64);
    for policy in [CoarseLighting, FineGrained, selective()] {
        let mut p = Gpu3dPass::default();
        p.set_specialization_policy(policy);
        let mut r = renderer(&gpu, p);
        let mut attempts = 0;
        let mut neutral = None;
        for bit in std::iter::once(Spec::default()).chain(BITS) {
            let (mut world, eye, _) = scene();
            toggle(&mut world, eye, bit);
            propagate_scene(&mut world);
            let packet = single_target(image, [full_view(image, eye, Mat4::IDENTITY)]);
            let (output, report) = r
                .render_to_image(&world, &RenderInput::capture(&world, packet))
                .unwrap();
            wait_for_submission(&gpu, report.submission);
            let pixel = common::read_image(&gpu, &output)[32 * 64 + 32];
            if let Some(off) = neutral {
                assert_ne!(pixel, off, "{policy:?} {bit:?} did not affect the receiver");
            } else {
                neutral = Some(pixel);
            }
            r.check_errors().unwrap();
            let p = pass(&mut r);
            let spec = p
                .gpu
                .as_ref()
                .unwrap()
                .pipelines
                .view_specialization
                .for_mesh(false);
            let forced = match policy {
                FineGrained => Spec::default(),
                CoarseLighting => Spec::LIGHTING_BITS,
                SelectiveLighting(mask) => mask,
            };
            assert_eq!(spec, forced.with(bit, true));
            let stats = p.frame_pso_stats();
            let total = stats.epoch["mesh"].attempts;
            assert_eq!(
                total - attempts,
                usize::from(attempts == 0 || !forced.contains(bit)),
                "{policy:?} {bit:?}"
            );
            attempts = total;
        }
    }
}

struct CachedFeature {
    quad: FeatureQuad,
    clears: Arc<std::sync::atomic::AtomicUsize>,
}

impl RenderFeature3d for CachedFeature {
    fn descriptor(&self) -> crate::FeatureDescriptor {
        self.quad.descriptor()
    }

    fn prepare(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        board: &mut crate::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        self.quad.prepare(gpu, board)
    }

    fn draw(
        &mut self,
        pass: &mut wgpu::RenderPass<'_>,
        board: &mut crate::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        self.quad.draw(pass, board)
    }

    fn clear_caches(&mut self) {
        if self.quad.pipeline.take().is_some() {
            self.clears
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        self.quad.buffer = None;
    }
}

#[test]
#[ignore = "requires two native WGPU device epochs"]
fn first_frame_prewarm_and_feature_caches_follow_device_with_or_without_policy_switch() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let a = request_gpu();
    let b = request_gpu();
    assert_ne!(a.epoch(), b.epoch());
    let (mut world, eye, _) = scene();
    world
        .entity_mut(eye)
        .insert(crate::MotionVectors3d { enabled: true });
    sun(&mut world, true);
    propagate_scene(&mut world);
    let image = image_target(64, 64);
    let view = full_view(image, eye, Mat4::IDENTITY);
    let packet = single_target(image, [view]);
    for policy in [FineGrained, CoarseLighting] {
        let clears = Arc::new(AtomicUsize::new(0));
        let mut p = Gpu3dPass::default();
        p.register_feature(CachedFeature {
            quad: FeatureQuad::new(
                RenderFeature3dStage::AfterOpaque,
                [-0.5, -0.5, 0.5, 0.5],
                0.9,
                Vec3::X,
            ),
            clears: Arc::clone(&clears),
        });
        // All requests must come from graph extraction, including on B.
        p.set_pso_manifest_with_shaders(PsoManifest::new([]).unwrap(), []);
        let mut first = Renderer::new(a.clone());
        p.register(first.passes_mut()).unwrap();

        let draw = |r: &mut Renderer, gpu: &GpuContext| {
            let (_, report) = r
                .render_to_image(&world, &RenderInput::capture(&world, packet.clone()))
                .unwrap();
            wait_for_submission(gpu, report.submission);
            r.check_errors().unwrap();
            let p = pass(r);
            assert_eq!(p.gpu.as_ref().unwrap().epoch, gpu.epoch());
            assert!(p.startup_prewarm.as_ref().unwrap().submitted);
            let stats = p.frame_pso_stats();
            for kind in ["mesh", "depth", "shadow"] {
                assert!(stats.prewarm_creations_by_pass[kind] > 0, "{stats:?}");
            }
            assert_eq!(stats.stock_draw_misses, 0);
            assert!(stats.creations_by_pass.is_empty(), "{stats:?}");
            assert!(p.motion.history.submitted(view.id).is_some());
            // Replacing a snapshot in the same MotionFrame would recycle A's data.
            assert!(p.motion.history.take_recycled(view.id).is_none());
        };
        draw(&mut first, &a);
        pass(&mut first).set_specialization_policy(policy);
        assert!(pass(&mut first).motion.history.submitted(view.id).is_some());
        assert_eq!(clears.load(Ordering::Relaxed), 0);
        let mut second = Renderer::new(b.clone());
        second.passes_mut().append(first.passes_mut()).unwrap();
        draw(&mut second, &b);
        assert_eq!(clears.load(Ordering::Relaxed), 1);
    }
}

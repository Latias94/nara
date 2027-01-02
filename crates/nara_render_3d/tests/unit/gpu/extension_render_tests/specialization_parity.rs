use super::*;
include!("../../../common/specialization_parity.rs");

fn assert_promoted(p: &Gpu3dPass, id: Entity) {
    assert!(
        p.material_pipeline_error(id).is_none(),
        "{id:?}: {:?}",
        p.material_pipeline_error(id)
    );
    let pipelines = &p.gpu.as_ref().unwrap().pipelines;
    assert!(
        pipelines
            .selected_resources(&(id, crate::gpu::instances::MaterialVariantKey::Ecs))
            .is_some(),
        "{id:?} fell back"
    );
}

fn matrix(world: &mut World) -> (Vec<CustomSample>, Vec<Entity>) {
    let mut custom = Vec::new();
    let mut transparent = Vec::new();
    use MaterialLayoutTier::{FullPbr, LeanPbr, UnlitCustom};
    // Keep the shaded contribution visible and tag each hook with a distinct color.
    for (i, (tier, layered, uses_scene_color, bright, color)) in [
        (FullPbr, false, false, [true, false, false], "vec3f(0.7,0.0,0.0) + input.shaded_color * 0.1"),
        (FullPbr, true, false, [false, true, false], "vec3f(0.0,0.7,0.0) + input.shaded_color * 0.1"),
        (LeanPbr, false, false, [false, false, true], "vec3f(0.0,0.0,0.7) + input.shaded_color * 0.1"),
        (UnlitCustom, false, false, [false, true, true], "vec3f(0.0,0.7,0.7)"),
        (LeanPbr, false, true, [true, false, true], "vec3f(0.7,0.0,0.7) + textureSampleLevel(scene_color_image,scene_color_sampler,input.screen_uv,0.0).rgb * 0.1"),
    ].into_iter().enumerate() {
        let x = -0.72 + i as f32 * 0.36;
        let source = format!("fn lighting_custom(input: LightingCustomInput) -> vec3f {{return {color};}}");
        let shader = ShaderMaterial3d::from_wgsl_with_options(
            &source,
            Material3dOptions {
                tier,
                uses_scene_color,
                ..Default::default()
            },
        )
        .unwrap();
        let id = spawn_quad(
            world,
            Vec2::new(0.15, 0.35),
            Vec3::new(x, 0.43, -2.),
            material(Material3dDescriptor {
                clearcoat_factor: if layered { 0.7 } else { 0. },
                ..Default::default()
            }),
        );
        world.entity_mut(id).insert(shader);
        custom.push(CustomSample { assert_promoted, entity: id, x: ((x + 1.) * 32.) as usize, bright });
    }
    for (x, alpha) in [(-0.75, 0.2), (-0.45, 0.9)] {
        spawn_quad(
            world,
            Vec2::new(0.15, 0.3),
            Vec3::new(x, -0.4, -2.),
            material(Material3dDescriptor {
                base_color: Color::rgba(0.1, 0.8, 0.25, alpha),
                alpha_mode: AlphaMode::Mask { cutoff: 0.5 },
                ..Default::default()
            }),
        );
    }
    for (x, z) in [(0., -2.), (0.14, -1.7)] {
        transparent.push(spawn_quad(
            world,
            Vec2::new(0.23, 0.31),
            Vec3::new(x, -0.4, z),
            material(Material3dDescriptor {
                base_color: Color::rgba(0.65, 0.1, 0.35, 0.4),
                alpha_mode: AlphaMode::Blend(nara_asset::BlendMode::Straight),
                ..Default::default()
            }),
        ));
    }
    spawn_quad(
        world,
        Vec2::splat(0.24),
        Vec3::new(0.65, -0.4, -2.),
        material(Material3dDescriptor {
            transmission_factor: 0.8,
            ..Default::default()
        }),
    );
    (custom, transparent)
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn prewarm_and_draw_resolve_identical_physical_keys() {
    let gpu = request_gpu();
    let (mut world, eye, _) = scene();
    let (custom, _) = matrix(&mut world);
    toggle(&mut world, eye, Spec::FOG);
    toggle(&mut world, eye, Spec::GI);
    sun(&mut world, true);
    world
        .get_mut::<Camera>(eye)
        .unwrap()
        .pbr_mut()
        .unwrap()
        .msaa = MsaaSamples::X4;
    propagate_scene(&mut world);
    let (image, view) = target(eye);
    let packet = single_target(image, [view]);
    for policy in [FineGrained, CoarseLighting, selective()] {
        let (mut r, _) = capture_renderer(&gpu, policy, true);
        let (_, report) = r
            .render_to_image(&world, &RenderInput::capture(&world, packet.clone()))
            .unwrap();
        wait_for_submission(&gpu, report.submission);
        r.check_errors().unwrap();
        let p = pass(&mut r);
        for sample in &custom {
            assert_promoted(p, sample.entity);
        }
        let warm = p.startup_prewarm_report().unwrap();
        assert!(
            warm.planned > 0 && warm.planned == warm.resident,
            "{warm:?}"
        );
        let stats = p.frame_pso_stats();
        assert!(stats.creations_by_pass.is_empty(), "{policy:?} {stats:?}");
        assert_eq!(
            stats.stock_draw_misses
                + stats.custom_missing_keys
                + stats.replay_missing_keys
                + stats.unexpected_fallback_draws,
            0
        );
        for kind in ["mesh", "depth", "normals", "reflectance", "shadow"] {
            assert!(stats.prewarm_creations_by_pass[kind] > 0, "{stats:?}");
        }
        let expected = Spec::FOG
            .with(Spec::GI, true)
            .with(Spec::DIRECTIONAL_SHADOW, true);
        assert_eq!(
            p.gpu
                .as_ref()
                .unwrap()
                .pipelines
                .view_specialization
                .for_mesh(false),
            policy.resolve(expected)
        );
    }
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn parity_materials_sorted_oit_replays_and_debug_views() {
    let gpu = request_gpu();
    let (mut world, eye, _) = scene();
    let (custom, transparent) = matrix(&mut world);

    sun(&mut world, false);
    propagate_scene(&mut world);
    let targets = [target(eye)];
    let mut parity = Parity::new(&gpu, false);
    parity.custom.clone_from(&custom);
    use CameraShading3d::*;
    for shading in [Lit, Unlit, Normals, AmbientOcclusion, Wireframe] {
        world
            .get_mut::<Camera>(eye)
            .unwrap()
            .pbr_mut()
            .unwrap()
            .shading = shading;
        let result = parity.draw(&format!("materials-{shading:?}"), &world, &targets, true);
        if shading == Lit {
            assert_ne!(result[0][44 * 64 + 8], result[0][44 * 64 + 18]);
        }
    }
    {
        let mut cam = world.get_mut::<Camera>(eye).unwrap();
        let config = cam.pbr_mut().unwrap();
        config.msaa = MsaaSamples::X4;
        config.shading = Lit;
    }
    toggle(&mut world, eye, Spec::PROBES);
    propagate_scene(&mut world);
    world.insert_resource(crate::TransparencyMode::WeightedBlendedOit);
    let mut replay = Parity::new(&gpu, true);
    replay.custom = custom;
    let oit = replay.draw("materials-oit-replay", &world, &targets, true);
    for (r, _) in &mut replay.sides {
        let stats = pass(r).frame_pso_stats();
        for kind in ["oit", "normals", "reflectance"] {
            assert!(stats.epoch[kind].validated > 0);
        }
    }
    for entity in transparent {
        world.despawn(entity);
    }
    world.remove_resource::<crate::TransparencyMode>();
    let opaque = replay.draw("materials-opaque", &world, &targets, true);
    let overlap = 44 * 64 + 34;
    assert_ne!(oit[0][overlap], opaque[0][overlap]);
}

fn capture_scene() -> (World, Entity, Entity, Entity) {
    let (mut world, eye, mirror) = scene();
    world
        .entity_mut(mirror)
        .insert(StandardMaterial::metal(Color::WHITE, 0.06));
    let layer = crate::RenderLayers::layer(4);
    let mut settings = crate::ReflectionCapture3d::new(crate::ReflectionCaptureMode::OnDemand);
    settings.resolution = 64;
    settings.capture_layers = layer;
    settings.far = 8.;
    let center = Vec3::NEG_Z * 2.;
    let probe_id = world
        .spawn((probe(), settings, Transform::from_translation(center)))
        .id();
    let lamp = world
        .spawn((
            PointLight {
                range: 6.,
                intensity: 5.,
                shadows_enabled: false,
                ..Default::default()
            },
            cookie(),
            layer,
            Transform::from_translation(center),
        ))
        .id();
    for axis in [
        Vec3::X,
        Vec3::NEG_X,
        Vec3::Y,
        Vec3::NEG_Y,
        Vec3::Z,
        Vec3::NEG_Z,
    ] {
        world.spawn((
            quad(Vec2::splat(1.4)),
            Transform {
                translation: center + axis * 1.5,
                rotation: Quat::from_rotation_arc(Vec3::Z, -axis),
                ..Default::default()
            },
            material(Material3dDescriptor::default()),
            lightmap(),
            layer,
        ));
    }
    propagate_scene(&mut world);
    (world, eye, probe_id, lamp)
}

fn capture_cache(renderer: &mut Renderer) -> &mut crate::gpu::ibl::IblCache {
    pass(renderer).gpu.as_mut().unwrap().ibl.cache_mut()
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn policy_switch_preserves_published_and_half_captured_probes() {
    use crate::gpu::ibl::{CaptureRequest, IblCache};
    let gpu = request_gpu();
    let (mut world, eye, probe_id, lamp) = capture_scene();
    let key = (world.id(), probe_id);
    let (image, view) = target(eye);
    let frame = single_target(image, [view]);
    let mut r = renderer(&gpu, Gpu3dPass::default());
    let draw = |r: &mut Renderer, world: &World| {
        let (output, report) = r
            .render_to_image(world, &RenderInput::capture(world, frame.clone()))
            .unwrap();
        wait_for_submission(&gpu, report.submission);
        let pixels = common::read_image(&gpu, &output);
        r.check_errors().unwrap();
        pixels
    };
    let published = draw(&mut r, &world);
    assert!(capture_cache(&mut r).has_capture(key));
    world.get_mut::<Transform>(lamp).unwrap().translation = Vec3::splat(20.);
    propagate_scene(&mut world);
    pass(&mut r).set_specialization_policy(CoarseLighting);
    assert!(capture_cache(&mut r).has_capture(key));
    assert!(
        draw(&mut r, &world) == published,
        "OnDemand snapshot changed without refresh"
    );
    assert!(!pass(&mut r).frame_pso_stats().epoch.contains_key("probe"));

    pass(&mut r).set_specialization_policy(FineGrained);
    world
        .get_mut::<crate::ReflectionCapture3d>(probe_id)
        .unwrap()
        .mode = crate::ReflectionCaptureMode::RealtimeAmortized { faces_per_frame: 3 };
    let request = CaptureRequest::try_new(
        key,
        [0., 0., -2.],
        *world.get::<crate::ReflectionCapture3d>(probe_id).unwrap(),
    )
    .unwrap();
    assert!(draw(&mut r, &world) == published);
    let pending = capture_cache(&mut r).pending_capture_targets(key).unwrap();
    pass(&mut r).set_specialization_policy(CoarseLighting);
    let ibl = capture_cache(&mut r);
    assert!(pending.ptr_eq(&ibl.pending_capture_targets(key).unwrap()));
    assert_eq!(IblCache::plan_capture(Some(ibl), request).unwrap().1, 3..6);
    let updated = draw(&mut r, &world);
    assert!(!capture_cache(&mut r).has_pending_capture(key));
    assert_ne!(
        published[2080], updated[2080],
        "the moved lamp must change the refreshed reflection"
    );
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn parity_six_face_capture_with_cookie_and_lightmap_without_recursion() {
    let gpu = request_gpu();
    let (mut world, eye, probe_id, _) = capture_scene();
    let views = [target(eye)];
    let mut parity = Parity::new(&gpu, false);
    let first = parity.draw("probe-six-faces", &world, &views, false);
    for (r, _) in &mut parity.sides {
        let p = pass(r);
        let ibl = p.gpu.as_mut().unwrap().ibl.cache_mut();
        assert!(ibl.has_capture((world.id(), probe_id)));
        assert!(!ibl.has_pending_capture((world.id(), probe_id)));
        assert!(p.light_atlas_admission().unwrap().admitted_sources > 0);
        assert!(p.frame_pso_stats().epoch["probe"].validated > 0);
    }
    let next = parity.draw("probe-complete", &world, &views, false);
    assert!(first == next);
    assert_ne!(next[0][0], next[0][2080]);

    // Repeat with an already published probe. Holding the in-progress cube lets
    // the test inspect every face without changing production texture usages.
    world
        .get_mut::<crate::ReflectionCapture3d>(probe_id)
        .unwrap()
        .mode = crate::ReflectionCaptureMode::RealtimeAmortized { faces_per_frame: 3 };
    parity.draw("probe-refresh-start", &world, &views, false);
    for (r, copies) in &mut parity.sides {
        let ibl = capture_cache(r);
        let targets = ibl
            .pending_capture_targets((world.id(), probe_id))
            .unwrap()
            .upgrade()
            .unwrap();
        copies
            .probe
            .replace(Some(targets.color[0].texture().clone()));
    }
    let refreshed = parity.draw("probe-refresh-complete", &world, &views, false);
    // Across capture schedules the light atlas packs different subsets of
    // pages. Check temporal stability separately from exact per-face parity.
    compare(
        "probe-no-feedback",
        &next[0],
        &refreshed[0],
        false,
        gpu.adapter().get_info().backend == wgpu::Backend::Metal,
    );
}

use super::*;
include!("../../common/specialization_scene.rs");
include!("../../common/specialization_parity.rs");

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn parity_neutral_and_single_lights() {
    let gpu = request_gpu();
    let mut parity = Parity::new(&gpu, false);
    let (mut neutral, eye, _) = scene();
    propagate_scene(&mut neutral);
    let off = parity.draw("lighting-neutral", &neutral, &[target(eye)], true);
    assert_eq!(off[0][2080], off[0][0]);
    for bit in BITS {
        let (mut world, eye, _) = scene();
        toggle(&mut world, eye, bit);
        propagate_scene(&mut world);
        let pixels = parity.draw(&format!("lighting-{bit:?}"), &world, &[target(eye)], true);
        assert_ne!(pixels[0][0], pixels[0][2080]);
        assert_ne!(off[0][2080], pixels[0][2080], "{bit:?}");
        if bit == Spec::COOKIES {
            let light = world
                .query::<(Entity, &LightCookie3d)>()
                .iter(&world)
                .next()
                .unwrap()
                .0;
            world.entity_mut(light).remove::<LightCookie3d>();
            let plain = parity.draw("lighting-without-cookie", &world, &[target(eye)], true);
            assert_ne!(pixels[0][2080], plain[0][2080]);
        }
    }
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn parity_shadows_and_contact_shadow_fallback() {
    let gpu = request_gpu();
    let (mut world, eye, _) = scene();
    let light = sun(&mut world, false);
    let bulb = world
        .spawn((
            PointLight {
                shadows_enabled: false,
                range: 6.,
                intensity: 3.,
                ..Default::default()
            },
            Transform::from_xyz(-0.65, 0.5, -1.),
        ))
        .id();
    spawn_quad(
        &mut world,
        Vec2::splat(0.2),
        Vec3::new(0.15, 0., -2.35),
        material(Material3dDescriptor {
            base_color: Color::rgb(0.15, 0.1, 0.3),
            ..Default::default()
        }),
    );
    propagate_scene(&mut world);
    let targets = [target(eye)];
    let mut parity = Parity::new(&gpu, false);
    let base = parity.draw("no-shadow", &world, &targets, true);
    world
        .entity_mut(eye)
        .insert(nara_render_data_3d::SscsSettings::default());
    for (name, csm, local, filter) in [
        ("csm-pcf", true, false, ShadowFilterMode::Pcf),
        ("local-pcf", false, true, ShadowFilterMode::Pcf),
        (
            "pcss-local",
            true,
            true,
            ShadowFilterMode::Pcss {
                light_angular_radius: 0.04,
                pcss_penumbra_scale: 1.5,
            },
        ),
    ] {
        world
            .get_mut::<DirectionalLight>(light)
            .unwrap()
            .shadows_enabled = csm;
        world.get_mut::<PointLight>(bulb).unwrap().shadows_enabled = local;
        world.insert_resource(filter);
        let shadow = parity.draw(name, &world, &targets, true);
        assert!(shadow != base, "{name} did not shadow the receiver");
        for (r, _) in &mut parity.sides {
            let status = pass(r).gi_status(targets[0].1.id).unwrap();
            assert!(!status.contact_shadows_active);
            assert!(
                status
                    .issues
                    .contains(&nara_render_3d::Gi3dIssue::MissingContactShadowsFeature)
            );
        }
    }
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn parity_gi_lightmap_shadowmask_dropped_page_ambient_cube_and_ssil_history() {
    let gpu = request_gpu();
    let (mut world, eye, receiver) = scene();
    let light = sun(&mut world, false);
    let uuid = "0193a100-1111-7000-8000-000000000001".parse().unwrap();
    world
        .entity_mut(light)
        .insert(nara_scene::EntityIdentity(uuid));
    propagate_scene(&mut world);
    let views = [target(eye)];
    let mut parity = Parity::new(&gpu, false);
    let baseline = parity.draw("gi-neutral", &world, &views, false);
    world.entity_mut(receiver).insert(lightmap());
    let baked = parity.draw("gi-baked", &world, &views, false);
    assert!(baked[0][2080][1] > baseline[0][2080][1]);
    let atlas = LightmapAtlas3d::from_gi_pages(
        ImageExtent::new(2, 1),
        nara_render_data_3d::LightmapPageLayout {
            directional: false,
            shadowmask_lights: vec![uuid],
        },
        vec![
            vec![[0.04, 0.25, 0.12, 1.]; 2],
            vec![[0., 1., 1., 1.], [1.; 4]],
        ],
    )
    .unwrap();
    let mut mapped = Lightmap3d::new(atlas, 0);
    mapped.uv_set = LightmapUvSet::Uv0;
    world.entity_mut(receiver).insert(mapped);
    let masked = parity.draw("gi-shadowmask", &world, &views, true);
    assert_ne!(masked[0][32 * 64 + 12], masked[0][32 * 64 + 52]);
    let width = gpu.device().limits().max_texture_dimension_2d + 1;
    let huge = LightmapAtlas3d::from_hdr_pixels(
        ImageExtent::new(width, 1),
        vec![vec![[0.2, 0.5, 0.1, 1.]; width as usize]],
    )
    .unwrap();
    world.entity_mut(receiver).insert(Lightmap3d::new(huge, 0));
    parity.draw("gi-dropped", &world, &views, false);
    for (r, _) in &mut parity.sides {
        assert_eq!(pass(r).light_atlas_admission().unwrap().dropped.len(), 1);
    }
    world.entity_mut(receiver).remove::<Lightmap3d>();
    let mut grid = nara_render_3d::AmbientCubeGrid3d {
        min: Vec3::splat(-5.),
        max: Vec3::splat(5.),
        ..Default::default()
    };
    grid.irradiance
        .0
        .fill(nara_render_3d::AmbientCubeGrid3d::pack_irradiance(
            Vec3::new(0.05, 0.15, 0.3),
        ));
    world.spawn(grid);
    let ambient = parity.draw("gi-ambient", &world, &views, false);
    assert!(ambient[0][2080][2] > baseline[0][2080][2]);
    for (r, _) in &mut parity.sides {
        assert_eq!(
            pass(r).gi_status(views[0].1.id).unwrap().ambient_cube_grids,
            1
        );
    }
    // A coplanar receiver cannot bounce light onto itself. A red panel in
    // front of its left half illuminates the adjacent exposed strip.
    spawn_quad(
        &mut world,
        Vec2::new(0.4, 0.8),
        Vec3::new(-0.4, 0., -2.7),
        unlit(Color::rgb(1., 0., 0.), AlphaMode::Opaque),
    );
    propagate_scene(&mut world);
    let off = parity.draw("gi-ssil-off", &world, &views, false);
    world.entity_mut(eye).insert(nara_render_3d::SsilSettings {
        intensity: 1.7,
        radius: 1.2,
        ..Default::default()
    });
    for i in 0..3 {
        let lit = parity.draw(&format!("gi-ssil-{i}"), &world, &views, false);
        if i > 0 {
            let bounced = (10..54)
                .flat_map(|y| (32..42).map(move |x| y * 64 + x))
                .filter(|&j| lit[0][j][0] > off[0][j][0].saturating_add(4))
                .count();
            assert!(
                bounced > 20,
                "only {bounced} red bounce pixels in frame {i}"
            );
        }
        for (r, _) in &mut parity.sides {
            assert!(pass(r).gi_status(views[0].1.id).unwrap().ssil_active);
        }
    }
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn parity_main_and_rtt_swapped_visibility_layers() {
    let gpu = request_gpu();
    let (mut world, eye, _) = scene();
    let secondary = camera(&mut world);
    let layer = nara_render_3d::RenderLayers::layer(3);
    let mesh = spawn_quad(
        &mut world,
        Vec2::new(0.45, 0.68),
        Vec3::NEG_Z * 2.,
        material(Material3dDescriptor::default()),
    );
    world.entity_mut(mesh).insert((layer, lightmap()));
    let key = sun(&mut world, true);
    world.entity_mut(key).insert(layer);
    toggle(&mut world, eye, Spec::FOG);
    propagate_scene(&mut world);
    let main = target(eye);
    let mut rtt = target(secondary);
    rtt.1.view_layers = layer.into();
    let mut parity = Parity::new(&gpu, false);
    let first = parity.draw("main-rtt", &world, &[main, rtt], true);
    assert!(first[0] != first[1]);
    let second = parity.draw("rtt-main", &world, &[rtt, main], true);
    assert!(first[0] == second[1] && first[1] == second[0]);
}

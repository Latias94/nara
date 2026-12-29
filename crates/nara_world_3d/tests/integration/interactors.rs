use std::time::Duration;

use nara_app::{App, CoreStage, VirtualTime};
use nara_asset::AssetPlugin;
use nara_core::Vec3;
use nara_ecs::{Entity, IntoScheduleConfigs, Query, Res, ResMut, Resource};
#[cfg(feature = "render")]
use nara_render_core::{ExtractedView, RenderTarget, RenderViewId, ViewLoadOp, ViewportRect};
use nara_scene::{
    FloatingOrigin3d, FloatingOriginSettings3d, WorldOriginOffset3d, WorldOriginRebaseEvent,
    WorldOriginRebasePoses3d, WorldOriginRebaseSet,
    spatial::{GlobalTransform, SpatialPlugin, SpatialSet, Transform},
};
use nara_world_3d::{
    GpuWorldInteractor3d, World3dSimulationPlugin, WorldInteractor3d, WorldInteractorState3d,
    interactors::WorldInteractorExtractSet,
};

#[derive(Default, Resource)]
struct PreviewState(WorldInteractorState3d);

#[test]
fn simulation_samples_interactors_at_their_propagated_position() {
    let mut app = App::new();
    assert!(
        app.add_plugins((AssetPlugin, World3dSimulationPlugin))
            .is_err()
    );

    let mut app = App::new();
    app.add_plugins((World3dSimulationPlugin, AssetPlugin, SpatialPlugin))
        .unwrap();
    let position = Vec3::new(3.0, 5.0, -8.0);
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((
            Transform::from_translation(position),
            WorldInteractor3d::default(),
        ))
        .id();
    app.update_with_delta(Duration::ZERO).unwrap();

    let state = app.world().resource::<WorldInteractorState3d>();
    let (sampled, row) = state.samples().next().unwrap();
    assert_eq!(sampled, entity);
    assert_eq!(row.position_radius[..3], position.to_array());
}

fn sample_preview(
    time: Res<VirtualTime>,
    origin: Res<WorldOriginOffset3d>,
    interactors: Query<(Entity, &WorldInteractor3d, &GlobalTransform)>,
    mut preview: ResMut<PreviewState>,
) {
    preview
        .0
        .extract(time.delta_seconds(), *origin, interactors.iter());
}

#[cfg(feature = "render")]
fn orthographic_view(
    camera: Entity,
    viewport: ViewportRect,
    transform: Transform,
    viewport_height: f32,
) -> ExtractedView {
    let projection = nara_render_data::CameraProjection::Orthographic {
        zoom: 1.0,
        height: viewport_height,
        near: 0.1,
        far: 100.0,
    };
    ExtractedView {
        view_layers: nara_render_core::RenderLayerMask::DEFAULT,
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity: camera,
        target: RenderTarget::PrimaryWindow,
        order: 0,
        viewport,
        mapping: projection
            .view_mapping(transform.affine().into(), viewport)
            .unwrap()
            .into(),
        load: ViewLoadOp::Load,
    }
}

#[cfg(feature = "render")]
#[test]
fn base_influence_outranks_closer_wake_margin_candidates() {
    use nara_world_3d::{MAX_WORLD_INTERACTORS, interactors::select_view_interactors};

    let mut world = nara_ecs::World::new();
    let viewport = ViewportRect::new(160, 0, 160, 160).unwrap();
    let view = orthographic_view(
        world.spawn_empty().id(),
        viewport,
        Transform::from_xyz(42.0, 0.0, 0.0),
        4.0,
    );
    let mut candidate = |x, z, half_height, falloff, identifier| {
        (
            world.spawn_empty().id(),
            GpuWorldInteractor3d {
                position_radius: [x, 0.0, z, 0.1],
                axis_half_height: [0.0, 1.0, 0.0, half_height],
                velocity_strength: [1.0, 0.0, 0.0, 1.0],
                params: [falloff, 1.0, identifier, 0.0],
            },
        )
    };
    let mut margin_only: Vec<_> = (0..MAX_WORLD_INTERACTORS)
        .map(|i| candidate(0.0, -1.0, 0.0, 0.2, i as f32))
        .collect();
    // An axial capsule points up, so its height does not extend into the view horizontally.
    let upright = candidate(46.0, -1.0, 4.0, 0.2, 64.0);
    let from_falloff = candidate(44.25, -70.0, 0.0, 0.2, 65.0);
    let visible_hull = candidate(42.0, -75.0, 0.0, 0.2, 66.0);
    let mut samples = margin_only.clone();
    samples.extend([upright, visible_hull, from_falloff]);

    let select = |samples: &[(Entity, GpuWorldInteractor3d)], focus, margin| {
        select_view_interactors(&view, samples, focus, margin, |_| true)
            .rows()
            .iter()
            .map(|row| row.params[2])
            .collect::<Vec<_>>()
    };
    assert_eq!(select(&samples, None, 0.0), [65.0, 66.0]);
    margin_only.sort_by_key(|(entity, _)| *entity);
    let expected: Vec<_> = [65.0, 66.0, 64.0]
        .into_iter()
        .chain(margin_only.iter().map(|(_, row)| row.params[2]))
        .take(MAX_WORLD_INTERACTORS)
        .collect();
    assert_eq!(select(&samples, None, 121.0), expected);
    samples.reverse();
    assert_eq!(select(&samples, None, 121.0), expected);

    let near_focus = [
        candidate(42.0, -5.0, 0.0, 0.2, 67.0),
        candidate(42.0, -3.0, 0.0, 0.2, 68.0),
        candidate(42.0, -4.0, 0.0, 0.2, 69.0),
    ];
    assert_eq!(
        select(&near_focus, Some(Vec3::new(42.0, 0.0, -4.0)), 0.0),
        [69.0, 68.0, 67.0]
    );
}

#[cfg(all(feature = "render", not(target_family = "wasm")))]
mod native {
    use std::sync::Arc;

    use nara_core::{Color, Vec2};
    use nara_ecs::World;
    use nara_render_3d::{AmbientLight, Camera, Gpu3dPass, Render3dCorePlugin};
    use nara_render_core::{
        Extent2d, ExtractedViews, RenderFrameSourceGeneration, RenderImage2d, RenderImagePacket,
        build_image_render_frame_packet,
        gpu::{GpuContext, RenderInput, Renderer, WgpuNativeWorkStats, readback_rgba8},
    };
    use nara_render_data::RenderLayers;
    use nara_world_3d::{
        FoliageField3d, Heightfield3dAsset, MAX_WORLD_INTERACTORS, World3dPlugin,
        install_world_3d_features,
    };

    use super::*;

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn split_views_preserve_active_trampling_and_recovering_footprints_over_the_row_budget() {
        split_view_trampling(42.0, false);
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn overlapping_split_views_isolate_layered_trampling_under_budget_pressure() {
        split_view_trampling(0.0, true);
    }

    fn split_view_trampling(right_x: f32, layered_contacts: bool) {
        const PANEL_WIDTH: u32 = 280;
        const WIDTH: u32 = 2 * PANEL_WIDTH;
        const HEIGHT: u32 = 288;
        let gpu = GpuContext::request(
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
            None,
        )
        .expect("native WGPU adapter");
        let adapter = gpu.adapter().get_info();
        eprintln!(
            "Foliage probe adapter: {} ({:?})",
            adapter.name, adapter.backend
        );
        if std::env::var("WGPU_BACKEND").as_deref() == Ok("vulkan") {
            assert_eq!(
                adapter.backend,
                if cfg!(target_os = "macos") {
                    wgpu::Backend::Metal
                } else {
                    wgpu::Backend::Vulkan
                }
            );
        }
        let mut renderer = Renderer::new(gpu.clone());
        let mut pass = Gpu3dPass::default();
        install_world_3d_features(&mut pass);
        renderer
            .passes_mut()
            .register_view_pass(nara_render_core::ViewPipelineId::RENDER_3D, pass)
            .unwrap();

        let mut app = App::new();
        app.add_plugins((
            AssetPlugin,
            SpatialPlugin,
            Render3dCorePlugin,
            World3dPlugin,
        ))
        .unwrap();
        let world = app.world_mut().unwrap();
        world.spawn((
            AmbientLight {
                color: Color::WHITE,
                intensity: 0.9,
            },
            RenderLayers::ALL,
        ));
        let heightfield =
            Arc::new(Heightfield3dAsset::flat(2, 2, Vec2::new(2.6, 1.3), 1.0).unwrap());
        let mut grass = FoliageField3d::new(heightfield);
        grass.settings.spacing = 0.135;
        grass.settings.blade_width = 0.082;
        grass.settings.blade_height_min = 0.95;
        grass.settings.blade_height_max = 1.10;
        grass.settings.max_blades = 1024;
        grass.settings.wind_strength = 0.0;
        grass.settings.view_distance = 20.0;
        grass.settings.dry_tip_color = grass.settings.tip_color;
        let image = RenderImagePacket::new(
            RenderImage2d::allocate_handle().unwrap(),
            Extent2d::new(WIDTH, HEIGHT).unwrap(),
        )
        .unwrap();
        let mut views = ExtractedViews::default();
        for (panel, x) in [0.0, right_x].into_iter().enumerate() {
            let layers = RenderLayers::layer(panel as u8);
            world.spawn((grass.clone(), Transform::from_xyz(x, 0.0, 0.0), layers));
            let pose = Transform::from_translation(Vec3::new(x, 2.7, 7.0))
                .try_looking_at(Vec3::new(x, 1.45, 0.0), Vec3::Y)
                .unwrap();
            let camera = world
                .spawn((Camera::pbr_3d().with_render_layers(layers), pose))
                .id();
            let viewport =
                ViewportRect::new(panel as u32 * PANEL_WIDTH, 0, PANEL_WIDTH, HEIGHT).unwrap();
            let mut view = orthographic_view(camera, viewport, pose, 3.6);
            view.view_layers = layers.mask();
            view.target = RenderTarget::Image(image.image());
            view.order = panel as i32;
            view.load = if panel == 0 {
                ViewLoadOp::Clear(Color::BLACK)
            } else {
                ViewLoadOp::ClearViewport(Color::BLACK)
            };
            views.push(view);
        }
        let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
        let mut frame_index = 0;
        let mut draw = |world: &World| {
            let packet = build_image_render_frame_packet(generation, frame_index, &views, image)
                .unwrap()
                .unwrap();
            frame_index += 1;
            let input = RenderInput::capture(world, packet);
            let (output, report) = renderer.render_to_image(world, &input).unwrap();
            let bytes = readback_rgba8(&gpu, output.native_texture().unwrap()).unwrap();
            renderer.check_errors().unwrap();
            (bytes, report.work)
        };
        let canopy = |bytes: &[u8]| {
            let mut counts = [0; 2];
            for row in bytes
                .as_chunks::<{ WIDTH as usize * 4 }>()
                .0
                .iter()
                .take(HEIGHT as usize / 2)
            {
                for (panel, pixels) in row
                    .as_chunks::<{ PANEL_WIDTH as usize * 4 }>()
                    .0
                    .iter()
                    .enumerate()
                {
                    counts[panel] += pixels
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .filter(|rgba| {
                            rgba[1] > rgba[0].saturating_add(13)
                                && rgba[1] > rgba[2].saturating_add(26)
                        })
                        .count();
                }
            }
            counts
        };
        let check_allocations = |work: WgpuNativeWorkStats| {
            assert_eq!(work.created_buffer_calls, 0, "{work:?}");
            assert_eq!(work.created_texture_calls, 0, "{work:?}");
            assert_eq!(work.created_geometry_bind_group_calls, 0, "{work:?}");
        };
        let step = |app: &mut App, frames| {
            for _ in 0..frames {
                app.update_with_delta(Duration::from_millis(50)).unwrap();
            }
        };
        step(&mut app, 1);
        for _ in 0..3 {
            draw(app.world());
        }
        let (still, work) = draw(app.world());
        check_allocations(work);
        let baseline = canopy(&still);

        let contact = WorldInteractor3d {
            shape: nara_world_3d::InteractorShape3d::Sphere { radius: 0.6 },
            radius_falloff: 0.6,
            ..Default::default()
        };
        let spawn_contact = |world: &mut World, x, z, layer| {
            let mut entity = world.spawn((contact, Transform::from_xyz(x, 1.38, z)));
            if layered_contacts {
                entity.insert(RenderLayers::layer(layer));
            }
            entity.id()
        };
        let world = app.world_mut().unwrap();
        for i in 0..MAX_WORLD_INTERACTORS {
            let x = (i % 8) as f32 * 0.16 - 0.56;
            let z = (i / 8) as f32 * 0.05 + 0.38;
            spawn_contact(world, x, z, 0);
        }
        step(&mut app, 1);
        let (left_only, work) = draw(app.world());
        check_allocations(work);
        let panels_match = |a: &[u8], b: &[u8], panel: usize| {
            let start = panel * PANEL_WIDTH as usize * 4;
            let end = start + PANEL_WIDTH as usize * 4;
            a.as_chunks::<{ WIDTH as usize * 4 }>()
                .0
                .iter()
                .zip(b.as_chunks::<{ WIDTH as usize * 4 }>().0)
                .all(|(a, b)| a[start..end] == b[start..end])
        };
        assert!(panels_match(&still, &left_only, 1));

        // The left contacts are nearer than this contact even in the overlapping-world case.
        let right_foot = spawn_contact(app.world_mut().unwrap(), right_x, 0.0, 1);
        step(&mut app, 1);
        let state = app.world().resource::<WorldInteractorState3d>();
        assert_eq!(state.rows().len(), MAX_WORLD_INTERACTORS + 1);
        assert!(state.samples().any(|(entity, _)| entity == right_foot));
        let (active, work) = draw(app.world());
        check_allocations(work);
        assert!(panels_match(&left_only, &active, 0));
        let pressed = canopy(&active);
        for panel in 0..2 {
            assert!(
                baseline[panel] > 1_000 && pressed[panel] * 4 < baseline[panel] * 3,
                "canopy should flatten in both panels: {baseline:?} -> {pressed:?}"
            );
        }

        assert!(app.world_mut().unwrap().despawn(right_foot));
        let recovered = [6, 10, 30].map(|frames| {
            step(&mut app, frames);
            let (pixels, work) = draw(app.world());
            check_allocations(work);
            let counts = canopy(&pixels);
            assert_eq!(counts[0], pressed[0], "the left camera stays trampled");
            counts[1]
        });
        eprintln!(
            "Canopy pixels: baseline {baseline:?}, trampled {pressed:?}, right recovery {recovered:?}"
        );
        assert!(pressed[1] < recovered[0] && recovered[0] < recovered[1]);
        assert!(recovered[1] < baseline[1]);
        assert_eq!(recovered[2], baseline[1]);
    }
}

#[test]
fn preview_sampling_leaves_teleport_reset_for_world_extraction() {
    let mut app = App::new();
    app.add_plugins((AssetPlugin, SpatialPlugin, World3dSimulationPlugin))
        .unwrap();
    app.init_resource::<PreviewState>()
        .unwrap()
        .add_systems(
            CoreStage::PostUpdate,
            sample_preview
                .after(SpatialSet::PostRebaseRefresh)
                .before(WorldInteractorExtractSet),
        )
        .unwrap();
    let world = app.world_mut().unwrap();
    let moving = world.spawn(WorldInteractor3d::default()).id();
    let disabled = world
        .spawn(WorldInteractor3d {
            enabled: false,
            reset_velocity: true,
            ..Default::default()
        })
        .id();
    let non_finite = world
        .spawn((
            WorldInteractor3d {
                reset_velocity: true,
                ..Default::default()
            },
            Transform::from_scale(Vec3::new(f32::NAN, 1.0, 1.0)),
        ))
        .id();
    let dt = Duration::from_millis(125);
    app.update_with_delta(dt).unwrap();

    let world = app.world_mut().unwrap();
    world.get_mut::<Transform>(moving).unwrap().translation.x = 64.0;
    world
        .get_mut::<WorldInteractor3d>(moving)
        .unwrap()
        .reset_velocity = true;
    app.update_with_delta(dt).unwrap();

    let world = app.world();
    let preview = &world.resource::<PreviewState>().0;
    let authoritative = world.resource::<WorldInteractorState3d>();
    for state in [preview, authoritative] {
        assert_eq!(state.rows().len(), 1);
        assert_eq!(state.rows()[0].position_radius[0], 64.0);
        assert_eq!(&state.rows()[0].velocity_strength[..3], &[0.0; 3]);
    }
    assert!(
        !world
            .get::<WorldInteractor3d>(moving)
            .unwrap()
            .reset_velocity
    );
    for entity in [disabled, non_finite] {
        assert!(
            world
                .get::<WorldInteractor3d>(entity)
                .unwrap()
                .reset_velocity
        );
    }

    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(moving)
        .unwrap()
        .translation
        .x = 65.0;
    app.update_with_delta(dt).unwrap();
    let authoritative = app.world().resource::<WorldInteractorState3d>();
    assert_eq!(
        &authoritative.rows()[0].velocity_strength[..3],
        &[8.0, 0.0, 0.0]
    );
}

#[test]
fn interactor_velocity_preserves_real_movement_on_a_rebase_frame() {
    let mut app = App::new();
    app.add_plugins((AssetPlugin, SpatialPlugin, World3dSimulationPlugin))
        .unwrap();
    let world = app.world_mut().unwrap();
    world.resource_mut::<FloatingOriginSettings3d>().enabled = false;
    world.spawn((FloatingOrigin3d, Transform::from_xyz(50_000.0, 0.0, 0.0)));
    let moving = world
        .spawn((
            WorldInteractor3d::default(),
            Transform::from_xyz(50_001.0, 1.0, 0.0),
        ))
        .id();
    let still = world
        .spawn((
            WorldInteractor3d::default(),
            Transform::from_xyz(50_002.0, 0.0, 0.0),
        ))
        .id();
    let dt = Duration::from_millis(125);
    app.update_with_delta(dt).unwrap();
    let world = app.world_mut().unwrap();
    world.get_mut::<Transform>(moving).unwrap().translation.x += 0.5;
    world.resource_mut::<FloatingOriginSettings3d>().enabled = true;
    app.update_with_delta(dt).unwrap();
    let world = app.world();
    assert_eq!(
        world.resource::<WorldOriginOffset3d>().accumulated_offset,
        [50_000.0, 0.0, 0.0]
    );
    let state = world.resource::<WorldInteractorState3d>();
    let row = |entity| {
        state
            .samples()
            .find_map(|(sample, row)| (sample == entity).then_some(row))
            .unwrap()
    };
    assert_eq!(&row(still).position_radius[..3], &[2.0, 0.0, 0.0]);
    assert_eq!(&row(still).velocity_strength[..3], &[0.0; 3]);
    assert_eq!(&row(moving).position_radius[..3], &[1.5, 1.0, 0.0]);
    assert_eq!(&row(moving).velocity_strength[..3], &[4.0, 0.0, 0.0]);
}

#[test]
fn fixed_origin_barrier_refreshes_interactor_rows_and_preserves_the_next_velocity_sample() {
    #[derive(Default, Resource)]
    struct FixedSamples(Vec<GpuWorldInteractor3d>);
    #[derive(nara_ecs::Component)]
    struct PausedInteractor;

    let mut app = App::new();
    app.add_plugins((AssetPlugin, SpatialPlugin, World3dSimulationPlugin))
        .unwrap();
    app.init_resource::<FixedSamples>()
        .unwrap()
        .add_systems(
            CoreStage::FixedUpdate,
            (|state: Res<WorldInteractorState3d>, mut observed: ResMut<FixedSamples>| {
                observed.0.clear();
                observed.0.extend_from_slice(state.rows());
            })
            .after(WorldOriginRebaseSet),
        )
        .unwrap();
    let world = app.world_mut().unwrap();
    world.resource_mut::<FloatingOriginSettings3d>().enabled = false;
    world.register_disabling_component::<PausedInteractor>();
    let base = Vec3::new(48_000.0, 14_000.0, 0.0);
    let anchor = world
        .spawn((FloatingOrigin3d, Transform::from_translation(base)))
        .id();
    let actor = world
        .spawn((
            WorldInteractor3d::default(),
            Transform::from_translation(base + Vec3::Y),
        ))
        .id();
    let paused = world
        .spawn((
            WorldInteractor3d::default(),
            Transform::from_translation(base),
        ))
        .id();
    let dt = Duration::from_millis(125);
    app.update_with_delta(dt).unwrap();
    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(actor)
        .unwrap()
        .translation
        .x += 0.5;
    app.update_with_delta(dt).unwrap();

    let world = app.world_mut().unwrap();
    world.get_mut::<Transform>(actor).unwrap().translation.x += 0.25;
    world.get_mut::<WorldInteractor3d>(actor).unwrap().shape =
        nara_world_3d::InteractorShape3d::Sphere { radius: 3.0 };
    world.entity_mut(paused).insert(PausedInteractor);
    world.resource_mut::<FloatingOriginSettings3d>().enabled = true;
    app.step_fixed(dt).unwrap();
    let world = app.world();
    assert_eq!(world.resource::<WorldOriginOffset3d>().last_delta, base);
    let observed = &world.resource::<FixedSamples>().0;
    assert_eq!(observed.len(), 2);
    let moved = observed
        .iter()
        .find(|row| row.position_radius[1] == 1.0)
        .unwrap();
    assert_eq!(moved.position_radius, [0.5, 1.0, 0.0, 0.5]);
    assert_eq!(&moved.velocity_strength[..3], &[4.0, 0.0, 0.0]);
    assert!(
        observed
            .iter()
            .any(|row| row.position_radius == [0.0, 0.0, 0.0, 0.5])
    );

    let second_delta = Vec3::NEG_X * 2048.0;
    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(anchor)
        .unwrap()
        .translation = second_delta;
    app.step_fixed(dt).unwrap();
    let world = app.world();
    assert_eq!(
        world.resource::<WorldOriginOffset3d>().last_delta,
        second_delta
    );
    let observed = &world.resource::<FixedSamples>().0;
    assert_eq!(observed.len(), 2);
    assert!(
        observed
            .iter()
            .any(|row| row.position_radius == [2048.0, 0.0, 0.0, 0.5])
    );
    let moved = observed
        .iter()
        .find(|row| row.position_radius[1] == 1.0)
        .unwrap();
    assert_eq!(moved.position_radius, [2048.5, 1.0, 0.0, 0.5]);
    assert_eq!(&moved.velocity_strength[..3], &[4.0, 0.0, 0.0]);

    app.update_with_delta(dt).unwrap();
    let rows = app.world().resource::<WorldInteractorState3d>().rows();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].position_radius, [2048.75, 1.0, 0.0, 3.0]);
    assert_eq!(&rows[0].velocity_strength[..3], &[2.0, 0.0, 0.0]);
}

#[test]
fn standalone_interactor_extract_uses_the_supplied_origin_and_preserves_velocity_controls() {
    let mut world = nara_ecs::World::new();
    let [still, moving, teleported, overridden] = [(); 4].map(|()| world.spawn_empty().id());
    let mut preview = WorldInteractorState3d::default();
    let base = Vec3::new(48_000.0, 14_000.0, 0.0);
    let initial = GlobalTransform::from_transform(Transform::from_translation(base));
    let interactor = WorldInteractor3d::default();
    preview.extract(
        0.125,
        WorldOriginOffset3d::default(),
        [still, moving, teleported, overridden]
            .into_iter()
            .map(|entity| (entity, &interactor, &initial)),
    );
    let origin = WorldOriginOffset3d {
        accumulated_offset: base.as_dvec3().to_array(),
        generation: 1,
        last_delta: base,
    };
    preview.rebase(
        &WorldOriginRebaseEvent {
            delta: base,
            accumulated_offset: origin.accumulated_offset,
            generation: origin.generation,
        },
        &WorldOriginRebasePoses3d::default(),
    );
    let moved = GlobalTransform::from_transform(Transform::from_xyz(0.0, -0.25, 0.5));
    let reset = WorldInteractor3d {
        reset_velocity: true,
        ..interactor
    };
    let explicit = WorldInteractor3d {
        velocity_override: Some(Vec3::X * 3.0),
        ..reset
    };
    preview.extract(
        0.125,
        origin,
        [
            (still, &interactor, &GlobalTransform::IDENTITY),
            (moving, &interactor, &moved),
            (teleported, &reset, &moved),
            (overridden, &explicit, &moved),
        ]
        .into_iter(),
    );
    assert_eq!(preview.rows().len(), 4);
    for (row, velocity) in
        preview
            .rows()
            .iter()
            .zip([[0.0; 3], [0.0, -2.0, 4.0], [0.0; 3], [3.0, 0.0, 0.0]])
    {
        assert_eq!(row.velocity_strength[..3], velocity);
    }

    preview.extract(
        0.125,
        origin,
        [(teleported, &interactor, &moved)].into_iter(),
    );
    let (entity, row) = preview.samples().next().unwrap();
    assert_eq!(entity, teleported);
    assert_eq!(&row.velocity_strength[..3], &[0.0; 3]);
}

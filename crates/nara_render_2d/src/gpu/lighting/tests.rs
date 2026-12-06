use nara_core::{Mat3, Vec2};
use nara_ecs::{Schedule, World};
use nara_render_core::shader::builtin::TRAIL_VERTEX_2D;
use nara_scene::spatial::{Transform2d, Visibility, propagate_spatial, register_spatial};

use crate::{
    RenderLayers,
    lighting::{
        LightOccluder2d, LightingBudgetCount2d, LightingDiagnostics2d, LightingStats2d,
        PointLight2d, SpotLight2d, ViewLightingStats2d, capture_lighting_2d,
        capture_view_lighting_2d,
    },
};

use super::*;

#[test]
fn captured_masks_use_the_circle_of_each_light() {
    let mut world = World::new();
    let light = PointLight2d {
        radius: 1.0,
        ..Default::default()
    };
    world.spawn(light);
    world.spawn((light, Transform2d::from_xy(1.5, 1.0)));
    world.spawn((LightOccluder2d::default(), Transform2d::from_xy(1.25, 1.25)));
    register_spatial(&mut world);
    let mut schedule = Schedule::default();
    schedule.add_systems(propagate_spatial);
    schedule.run(&mut world);

    let lighting = capture_lighting_2d(&world).unwrap();
    assert_eq!(lighting.occluders().len(), 1);
    let viewport = ViewportRect::new(0, 0, 4, 4).unwrap();
    let mapping = ViewMapping2d::orthographic(Mat3::IDENTITY, 2.0, viewport).unwrap();
    let data = LightingUniform::capture(viewport, mapping, &lighting);
    assert_eq!(data.light_count, 2);
    for light in &data.lights[..2] {
        assert_eq!(
            light.occluder_mask,
            u32::from(light.position != Vec2::ZERO.to_array())
        );
    }
}

#[test]
fn per_view_budget_counts_match_packed_lights_and_recover() {
    let mut world = World::new();
    world.init_resource::<LightingDiagnostics2d>();
    let diagnostics = world.resource::<LightingDiagnostics2d>().clone();
    let spot_center = Vec2::new(20.0, 0.0);
    let point = PointLight2d {
        radius: 2.0,
        ..Default::default()
    };
    let spot = SpotLight2d {
        radius: 2.0,
        ..Default::default()
    };
    for _ in 0..10 {
        world.spawn(point);
    }
    let spots: Vec<_> = (0..10)
        .map(|_| {
            world
                .spawn((spot, Transform2d::from_translation(spot_center)))
                .id()
        })
        .collect();
    world.spawn((point, RenderLayers::layer(1)));
    world.spawn((point, Visibility::Hidden));
    world.spawn(SpotLight2d {
        enabled: false,
        ..spot
    });

    let camera = world.spawn_empty().id();
    let viewport = ViewportRect::new(0, 0, 8, 8).unwrap();
    let target = RenderTarget::PrimaryWindow;
    let views = [Vec2::ZERO, spot_center].map(|center| {
        ExtractedView::from_camera(
            RenderViewId::try_acquire().unwrap(),
            camera,
            target,
            viewport,
            ViewMapping2d::orthographic(Mat3::from_translation(center), 2.0, viewport).unwrap(),
            0,
            None,
        )
    });
    register_spatial(&mut world);
    let mut schedule = Schedule::default();
    schedule.add_systems(propagate_spatial);
    schedule.run(&mut world);

    let record =
        |pass: &mut LightPass2d, world: &World, submitted_spots, applied: [(usize, usize); 2]| {
            pass.begin_frame();
            assert!(diagnostics.views().is_empty());
            let expected: Vec<_> = views
                .into_iter()
                .zip(applied)
                .map(|(view, (points, spots))| {
                    let lighting = capture_view_lighting_2d(world, &view).unwrap();
                    let data =
                        LightingUniform::capture(viewport, view.mapping_2d().unwrap(), &lighting);
                    let light_count = data.light_count as usize;
                    assert_eq!(light_count, points + spots);
                    assert_eq!(
                        data.lights[..light_count]
                            .iter()
                            .filter(|light| light.cone[0] == 1.0)
                            .count(),
                        spots
                    );
                    pass.record_budget(view.id, target, &lighting);
                    ViewLightingStats2d {
                        view: view.id,
                        target,
                        counts: LightingStats2d {
                            point_lights: LightingBudgetCount2d {
                                submitted: 10,
                                applied: points,
                            },
                            spot_lights: LightingBudgetCount2d {
                                submitted: submitted_spots,
                                applied: spots,
                            },
                            ..Default::default()
                        },
                    }
                })
                .collect();
            assert_eq!(diagnostics.views(), expected);
        };

    let mut pass = LightPass2d::default();
    record(&mut pass, &world, 10, [(10, 6), (6, 10)]);
    let overflow = diagnostics.views();
    assert_eq!(overflow[0].counts.spot_lights.dropped(), 4);
    assert_eq!(overflow[1].counts.point_lights.dropped(), 4);

    for entity in spots.into_iter().take(7) {
        assert!(world.despawn(entity));
    }
    schedule.run(&mut world);
    record(&mut pass, &world, 3, [(10, 3), (10, 3)]);
    assert!(
        diagnostics
            .views()
            .iter()
            .all(|view| !view.counts.has_overflow())
    );
    pass.abort_frame();
    assert!(diagnostics.views().is_empty());
}

#[test]
fn overflow_warns_once_per_view_until_recovery_or_absence() {
    let mut pass = LightPass2d::default();
    let view = RenderViewId::try_acquire().unwrap();
    let overflow = ViewLightingStats2d {
        view,
        target: RenderTarget::PrimaryWindow,
        counts: LightingStats2d {
            point_lights: LightingBudgetCount2d {
                submitted: 17,
                applied: 16,
            },
            ..Default::default()
        },
    };
    let other_view = ViewLightingStats2d {
        view: view.subview(0),
        ..overflow
    };
    let both_budgets = ViewLightingStats2d {
        counts: LightingStats2d {
            occluders: LightingBudgetCount2d {
                submitted: 33,
                applied: 32,
            },
            ..overflow.counts
        },
        ..overflow
    };

    pass.begin_frame();
    assert!(pass.should_warn(overflow));
    assert!(!pass.should_warn(overflow));
    assert!(pass.should_warn(other_view));
    pass.finish_target(overflow.target);
    pass.begin_frame();
    let other_target = ViewLightingStats2d {
        target: RenderTarget::Window(nara_window::WindowId::new(2)),
        ..overflow
    };
    assert!(pass.should_warn(other_target));
    pass.finish_target(other_target.target);
    pass.begin_frame();
    assert!(!pass.should_warn(overflow));
    assert!(pass.should_warn(both_budgets));
    assert!(!pass.should_warn(both_budgets));
    assert!(!pass.should_warn(ViewLightingStats2d {
        counts: LightingStats2d::default(),
        ..overflow
    }));
    pass.finish_target(overflow.target);
    pass.begin_frame();
    assert!(pass.should_warn(overflow));
    assert!(pass.should_warn(other_view));
    assert!(!pass.should_warn(other_target));
}

#[test]
fn lighting_and_trail_wgsl_validate_and_match_the_lighting_uniform_layout() {
    for source in [LIGHTING_2D, TRAIL_VERTEX_2D] {
        let module = naga::front::wgsl::parse_str(source).unwrap();
        naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::empty(),
        )
        .validate(&module)
        .unwrap();
        if source == LIGHTING_2D {
            let uniform = module
                .types
                .iter()
                .find(|(_, ty)| ty.name.as_deref() == Some("Lighting"))
                .unwrap()
                .1;
            let naga::TypeInner::Struct { span, members } = &uniform.inner else {
                panic!("lighting uniform struct")
            };
            assert_eq!(*span as u64, UNIFORM_BYTES);
            assert_eq!(
                members[4].offset as usize,
                std::mem::offset_of!(LightingUniform, lights)
            );
            assert_eq!(
                members[5].offset as usize,
                std::mem::offset_of!(LightingUniform, occluders)
            );
        }
    }
}

#[cfg(not(target_family = "wasm"))]
mod native {
    use std::{sync::mpsc, time::Duration};

    use nara_ecs::Entity;
    use nara_render_core::gpu::{
        GpuContext, GpuFrameResources, WgpuNativeWorkStats, begin_color_pass,
    };

    use crate::lighting::{Lighting2d, LightingDefaults2d};
    use nara_render_core::{
        Color, Extent2d, ExtractedViews, RenderFrameSourceGeneration, RenderImage2d,
        RenderImagePacket, RenderTarget, ViewLoadOp, build_image_render_frame_packet,
    };

    use super::*;

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn lighting_budget_boundaries_match_gpu_pixel_contributions() {
        let gpu = GpuContext::request(
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
            None,
        )
        .unwrap();
        let adapter = gpu.adapter().get_info();
        println!(
            "2D budget pixels on {} ({:?}, {:?})",
            adapter.name, adapter.backend, adapter.device_type
        );
        let device = gpu.device();
        let extent = Extent2d::new(1, 1).unwrap();
        let viewport = ViewportRect::from_extent(extent).unwrap();
        let image =
            RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
        let target = RenderTarget::Image(image.image());
        let views = std::array::from_fn::<_, 4, _>(|index| {
            ExtractedView::from_camera(
                RenderViewId::try_acquire().unwrap(),
                Entity::PLACEHOLDER,
                target,
                viewport,
                ViewMapping2d::orthographic(Mat3::IDENTITY, 2.0, viewport).unwrap(),
                index as i32,
                Some(Color::BLACK),
            )
        });
        let mut extracted = ExtractedViews::default();
        for view in views {
            extracted.push(view);
        }
        let packet = build_image_render_frame_packet(
            RenderFrameSourceGeneration::try_acquire().unwrap(),
            1,
            &extracted,
            image,
        )
        .unwrap()
        .unwrap();

        let mut world = World::new();
        world.init_resource::<LightingDiagnostics2d>();
        world.insert_resource(LightingDefaults2d(Lighting2d {
            ambient: Color::BLACK,
        }));
        register_spatial(&mut world);
        let mut propagate = Schedule::default();
        propagate.add_systems(propagate_spatial);
        let mut lights = (0..17)
            .map(|_| {
                world
                    .spawn((
                        PointLight2d {
                            color: Color::rgb(0.0, 0.0, 1.0),
                            radius: 4.0,
                            intensity: 0.01,
                        },
                        Transform2d::from_xy(2.0, 0.0),
                    ))
                    .id()
            })
            .collect::<Vec<_>>();
        lights.sort_by_key(|entity| entity.to_bits());
        world.get_mut::<PointLight2d>(lights[15]).unwrap().color = Color::rgb(1.0, 0.0, 0.0);
        world.get_mut::<PointLight2d>(lights[15]).unwrap().intensity = 2.0;
        world.get_mut::<PointLight2d>(lights[16]).unwrap().color = Color::rgb(0.0, 1.0, 0.0);
        world.get_mut::<PointLight2d>(lights[16]).unwrap().intensity = 2.0;
        let mut blockers = (0..33)
            .map(|_| {
                world
                    .spawn((
                        LightOccluder2d {
                            half_extents: Vec2::splat(0.1),
                        },
                        Transform2d::from_xy(1.0, 1.0),
                    ))
                    .id()
            })
            .collect::<Vec<_>>();
        blockers.sort_by_key(|entity| entity.to_bits());
        let blocked = Transform2d::from_xy(1.0, 0.0);
        world.entity_mut(blockers[32]).insert(blocked);
        propagate.run(&mut world);

        let overflow = capture_view_lighting_2d(&world, &views[0]).unwrap();
        world.entity_mut(blockers[31]).insert(blocked);
        propagate.run(&mut world);
        let blocked_at_capacity = capture_view_lighting_2d(&world, &views[1]).unwrap();
        world.despawn(blockers[31]);
        world.despawn(blockers[32]);
        world.despawn(lights[16]);
        propagate.run(&mut world);
        let exactly_full = capture_view_lighting_2d(&world, &views[2]).unwrap();
        world.despawn(lights[15]);
        propagate.run(&mut world);
        let under = capture_view_lighting_2d(&world, &views[3]).unwrap();

        let texture = |format, usage| {
            device.create_texture(&wgpu::TextureDescriptor {
                label: Some("2D lighting budget probe"),
                size: wgpu::Extent3d {
                    width: 1,
                    height: 1,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | usage,
                view_formats: &[],
            })
        };
        let targets = std::array::from_fn(|_| {
            texture(
                wgpu::TextureFormat::Rgba8Unorm,
                wgpu::TextureUsages::COPY_SRC,
            )
        });
        let source = texture(SOURCE_FORMAT, wgpu::TextureUsages::TEXTURE_BINDING);
        let source_view = source.create_view(&Default::default());
        let mut encoder = device.create_command_encoder(&Default::default());
        begin_color_pass(
            &mut encoder,
            &source_view,
            LABEL,
            wgpu::LoadOp::Clear(wgpu::Color::WHITE),
        );
        let mut resources = GpuFrameResources::new(&gpu);
        let mut lighting = LightPass2d::default();
        lighting.begin_frame();
        for ((view, texture), capture) in
            views
                .iter()
                .zip(&targets)
                .zip([overflow, blocked_at_capacity, exactly_full, under])
        {
            let attachment = texture.create_view(&Default::default());
            let mut work = WgpuNativeWorkStats::default();
            let mut context = RenderPassContext::new(
                &gpu,
                &mut encoder,
                RenderTargetView {
                    view: &attachment,
                    extent,
                    format: texture.format(),
                },
                &packet,
                &mut work,
                &mut resources,
            );
            lighting
                .execute(
                    &mut context,
                    view,
                    RenderTargetView {
                        view: &source_view,
                        extent,
                        format: SOURCE_FORMAT,
                    },
                    &capture,
                )
                .unwrap();
        }
        let stats = world.resource::<LightingDiagnostics2d>().views();
        for (index, (submitted_lights, applied_lights, submitted_blockers, applied_blockers)) in [
            (17, 16, 33, 32),
            (17, 16, 33, 32),
            (16, 16, 31, 31),
            (15, 15, 31, 31),
        ]
        .into_iter()
        .enumerate()
        {
            let entry = stats[index];
            assert_eq!((entry.target, entry.view), (target, views[index].id));
            assert_eq!(
                entry.counts.point_lights,
                LightingBudgetCount2d {
                    submitted: submitted_lights,
                    applied: applied_lights
                }
            );
            assert_eq!(
                entry.counts.occluders,
                LightingBudgetCount2d {
                    submitted: submitted_blockers,
                    applied: applied_blockers
                }
            );
            assert_eq!(
                entry.counts.point_lights.dropped(),
                submitted_lights - applied_lights
            );
            assert_eq!(
                entry.counts.occluders.dropped(),
                submitted_blockers - applied_blockers
            );
        }
        let pixels = pixels(&gpu, encoder, &targets);
        let [overflow, blocked, full, under] = pixels.as_chunks::<4>().0 else {
            panic!("four readback pixels")
        };
        assert!(
            overflow[0] >= 125 && overflow[2] > 5 && overflow[1] == 0,
            "{overflow:?}"
        );
        assert_eq!(blocked, &[0, 0, 0, 255]);
        assert_eq!(overflow, full);
        assert_eq!(under[0..2], [0, 0]);
        assert_eq!(under[2..4], full[2..4]);
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn lighting_bindings_reuse_views_and_isolate_captures_and_layouts() {
        let gpu = GpuContext::request(
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
            None,
        )
        .unwrap();
        let adapter = gpu.adapter().get_info();
        println!("2D lighting on {:?} ({})", adapter.backend, adapter.name);
        let device = gpu.device();
        let extent = Extent2d::new(1, 1).unwrap();
        let viewport = ViewportRect::from_extent(extent).unwrap();
        let image =
            RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
        let view = ExtractedView {
            id: RenderViewId::try_acquire().unwrap(),
            camera_entity: Entity::PLACEHOLDER,
            target: RenderTarget::Image(image.image()),
            viewport,
            mapping: ViewMapping2d::orthographic(Mat3::IDENTITY, 2.0, viewport)
                .unwrap()
                .into(),
            order: 0,
            load: ViewLoadOp::Clear(Color::TRANSPARENT),
        };
        let other_camera = ExtractedView {
            id: view.id.subview(0),
            order: 1,
            load: ViewLoadOp::Load,
            ..view
        };
        let mut views = ExtractedViews::default();
        views.push(view);
        views.push(other_camera);
        let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
        let packet = build_image_render_frame_packet(generation, 1, &views, image)
            .unwrap()
            .unwrap();

        let targets = [
            wgpu::TextureFormat::Rgba8Unorm,
            wgpu::TextureFormat::Rgba8Unorm,
            wgpu::TextureFormat::Bgra8Unorm,
            wgpu::TextureFormat::Rgba8Unorm,
        ]
        .map(|format| {
            device.create_texture(&wgpu::TextureDescriptor {
                label: None,
                size: wgpu::Extent3d {
                    width: extent.width,
                    height: extent.height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            })
        });
        let target_views = targets
            .each_ref()
            .map(|texture| texture.create_view(&Default::default()));
        let mut world = World::new();
        world.init_resource::<LightingDiagnostics2d>();
        let diagnostics = world.resource::<LightingDiagnostics2d>().clone();
        world.insert_resource(LightingDefaults2d(Lighting2d {
            ambient: Color::rgb(1.0, 0.25, 1.0),
        }));
        let dim_green = capture_lighting_2d(&world).unwrap();
        world.resource_mut::<LightingDefaults2d>().0.ambient = Color::rgb(0.0, 1.0, 0.0);
        let bright_green = capture_lighting_2d(&world).unwrap();

        let mut resources = GpuFrameResources::new(&gpu);
        let mut lighting = LightPass2d::default();
        let source = device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: targets[0].size(),
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: SOURCE_FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        let source_view = source.create_view(&Default::default());
        let mut draw = |lighting: &mut LightPass2d,
                        encoder: &mut wgpu::CommandEncoder,
                        target_index: usize,
                        view: &ExtractedView,
                        tint: wgpu::Color,
                        snapshot: &LightingSnapshot2d,
                        alias_source_view: bool| {
            let mut work = WgpuNativeWorkStats::default();
            let mut ctx = RenderPassContext::new(
                &gpu,
                encoder,
                RenderTargetView {
                    view: &target_views[target_index],
                    extent,
                    format: targets[target_index].format(),
                },
                &packet,
                &mut work,
                &mut resources,
            );
            let alias = alias_source_view.then(|| source.create_view(&Default::default()));
            if let Some(alias) = &alias {
                assert_ne!(alias, &source_view);
            }
            let source = RenderTargetView {
                view: alias.as_ref().unwrap_or(&source_view),
                format: SOURCE_FORMAT,
                extent,
            };
            ctx.clear(Color::TRANSPARENT);
            begin_color_pass(ctx.encoder, source.view, LABEL, wgpu::LoadOp::Clear(tint));
            lighting.execute(&mut ctx, view, source, snapshot).unwrap();
            (lighting.bindings.groups.back().unwrap().group.clone(), work)
        };

        lighting.begin_frame();
        let mut encoder = device.create_command_encoder(&Default::default());
        let red = wgpu::Color::RED;
        let green = wgpu::Color::GREEN;
        let [
            (first, cold),
            (warm, steady),
            (other_source, source_work),
            (other_layout, layout_work),
            (updated, update_work),
            (other_view, view_work),
        ] = [
            (0, &view, red, &dim_green, false),
            (0, &view, red, &dim_green, false),
            (1, &view, green, &dim_green, true),
            (2, &view, red, &dim_green, false),
            (3, &view, green, &bright_green, false),
            (3, &other_camera, green, &bright_green, false),
        ]
        .map(|(target, view, tint, snapshot, alias)| {
            draw(
                &mut lighting,
                &mut encoder,
                target,
                view,
                tint,
                snapshot,
                alias,
            )
        });
        assert_eq!(cold.created_buffer_calls, 1);
        assert_eq!(cold.issued_buffer_write_calls, 1);
        assert_eq!(warm, first);
        assert_eq!(steady, WgpuNativeWorkStats::default());
        assert_ne!(other_source, first);
        assert_eq!(source_work, WgpuNativeWorkStats::default());
        assert_ne!(other_layout, first);
        assert_eq!(layout_work, WgpuNativeWorkStats::default());
        assert_ne!(updated, first);
        assert_eq!(update_work.created_buffer_calls, 1);
        assert_eq!(update_work.issued_buffer_write_calls, 1);
        assert_ne!(other_view, updated);
        assert_eq!(view_work.created_buffer_calls, 1);
        assert_eq!(
            diagnostics.views(),
            [view, other_camera].map(|view| ViewLightingStats2d {
                view: view.id,
                target: view.target,
                counts: LightingStats2d::default(),
            })
        );

        assert_eq!(
            pixels(&gpu, encoder, &targets),
            [
                255, 0, 0, 255, 0, 64, 0, 255, 0, 0, 255, 255, 0, 255, 0, 255
            ]
        );

        for x in [1.0, 2.0, 3.0] {
            lighting.begin_frame();
            let mut encoder = device.create_command_encoder(&Default::default());
            let moved = ExtractedView {
                mapping: ViewMapping2d::orthographic(
                    Mat3::from_translation(Vec2::new(x, 0.0)),
                    2.0,
                    viewport,
                )
                .unwrap()
                .into(),
                ..view
            };
            let [(moved_group, moved_work), (same_capture, same_work)] = [(0, &moved), (3, &view)]
                .map(|(target, view)| {
                    draw(
                        &mut lighting,
                        &mut encoder,
                        target,
                        view,
                        green,
                        &bright_green,
                        false,
                    )
                });
            assert_eq!(moved_group, first);
            assert_eq!(
                moved_work,
                WgpuNativeWorkStats {
                    issued_buffer_write_calls: 1,
                    ..Default::default()
                }
            );
            assert_eq!(same_capture, updated);
            assert_eq!(same_work, WgpuNativeWorkStats::default());
            assert_eq!(
                pixels(&gpu, encoder, &targets),
                [
                    0, 255, 0, 255, 0, 64, 0, 255, 0, 0, 255, 255, 0, 255, 0, 255
                ]
            );
        }

        lighting.begin_frame();
        let mut rejected = device.create_command_encoder(&Default::default());
        let (alias, alias_work) = draw(
            &mut lighting,
            &mut rejected,
            3,
            &view,
            green,
            &bright_green,
            true,
        );
        assert_ne!(alias, updated);
        assert_eq!(alias_work, WgpuNativeWorkStats::default());
        drop(rejected);
        lighting.abort_frame();
        assert!(diagnostics.views().is_empty());
        assert_eq!(lighting.bindings.groups.len(), 1);
        assert_eq!(lighting.bindings.groups[0].group, first);
        assert_eq!(lighting.bindings.uniforms.len(), 2);

        lighting.begin_frame();
        let moved = ExtractedView {
            mapping: ViewMapping2d::orthographic(
                Mat3::from_translation(Vec2::new(3.0, 0.0)),
                2.0,
                viewport,
            )
            .unwrap()
            .into(),
            ..view
        };
        let mut encoder = device.create_command_encoder(&Default::default());
        let (untouched, work) = draw(
            &mut lighting,
            &mut encoder,
            0,
            &moved,
            green,
            &bright_green,
            false,
        );
        assert_eq!(untouched, first);
        assert_eq!(work, WgpuNativeWorkStats::default());
        let (retried, work) = draw(
            &mut lighting,
            &mut encoder,
            3,
            &view,
            green,
            &bright_green,
            false,
        );
        assert_ne!(retried, updated);
        assert_eq!(work.issued_buffer_write_calls, 1);
        assert_eq!(&pixels(&gpu, encoder, &targets)[12..], [0, 255, 0, 255]);

        for _ in 0..RETAIN_BINDING_FRAMES {
            lighting.begin_frame();
            assert_eq!(lighting.bindings.groups.len(), 2);
        }
        lighting.begin_frame();
        assert!(lighting.bindings.groups.is_empty());
        assert_eq!(lighting.bindings.uniforms.len(), 3);
    }

    fn pixels(
        gpu: &GpuContext,
        mut encoder: wgpu::CommandEncoder,
        targets: &[wgpu::Texture; 4],
    ) -> Vec<u8> {
        let readback = gpu.device().create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: targets.len() as u64 * 4,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        for (index, texture) in targets.iter().enumerate() {
            encoder.copy_texture_to_buffer(
                texture.as_image_copy(),
                wgpu::TexelCopyBufferInfo {
                    buffer: &readback,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: index as u64 * 4,
                        bytes_per_row: None,
                        rows_per_image: None,
                    },
                },
                texture.size(),
            );
        }
        let submission = gpu.queue().submit([encoder.finish()]);
        let (send, recv) = mpsc::channel();
        let slice = readback.slice(..);
        slice.map_async(wgpu::MapMode::Read, move |result| {
            send.send(result).unwrap()
        });
        gpu.device()
            .poll(wgpu::PollType::Wait {
                submission_index: Some(submission),
                timeout: Some(Duration::from_secs(5)),
            })
            .unwrap();
        recv.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
        gpu.check_signal(&mut 0).unwrap();
        slice.get_mapped_range().unwrap().to_vec()
    }
}

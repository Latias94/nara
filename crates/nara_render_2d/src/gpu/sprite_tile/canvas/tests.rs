use super::*;
#[test]
fn webgpu_core_canvas_and_sprite_mask_layouts() {
    use crate::gpu::binding_budget::check_layout;
    check_layout("clip mask", &[&composite::stencil_entries()]);
    check_layout("canvas", &[&composite::composite_entries()]);
    check_layout(
        "sprite mask",
        &[
            &super::super::textures::sprite_entries(),
            &mask::threshold_entries(),
        ],
    );
}

#[test]
fn stencil_falls_back_only_when_stencil8_cannot_be_attached() {
    use wgpu::{Features, TextureFormat as T, TextureUsages};
    assert_eq!(stencil_format(|_| None), T::Stencil8);
    let mut caps = T::Stencil8.guaranteed_format_features(Features::empty());
    assert_eq!(stencil_format(|_| Some(caps)), T::Stencil8);
    caps.allowed_usages.remove(TextureUsages::RENDER_ATTACHMENT);
    assert_eq!(
        stencil_format(|f| {
            assert_eq!(f, T::Stencil8);
            Some(caps)
        }),
        T::Depth24PlusStencil8
    );
}

#[test]
fn canvas_admission_checks_only_the_requested_passes() {
    use super::super::pipeline::CutoffMode;
    use nara_render_core::gpu::PipelineRequirementsExt;
    use wgpu::{Features, TextureFormat as T, TextureFormatFeatureFlags as Flags, TextureUsages};
    let format = T::Rgba8Unorm;
    let caps = format.guaranteed_format_features(Features::empty());
    let admit = |view: &CanvasView, stencil, caps, variables, buffers| {
        let limits = wgpu::Limits {
            max_inter_stage_shader_variables: variables,
            max_vertex_buffers: buffers,
            ..Default::default()
        };
        view.admit_with(
            format,
            stencil,
            caps,
            &limits,
            CutoffMode::Constant,
            |target, label, groups, layouts| {
                target
                    .requirements(groups)
                    .with_vertex_layouts(layouts)
                    .check_against_device(&limits, wgpu::DownlevelFlags::all(), Features::empty())
                    .map_err(|violation| WgpuRenderError::PipelineRequirements { label, violation })
            },
        )
    };
    let mut view = CanvasView {
        depth: 1,
        ..Default::default()
    };
    let mut restricted = caps;
    restricted
        .allowed_usages
        .remove(TextureUsages::TEXTURE_BINDING);
    assert!(matches!(
        admit(&view, None, restricted, 8, 2),
        Err(WgpuRenderError::InvalidTarget(_))
    ));
    restricted = caps;
    restricted.flags.remove(Flags::BLENDABLE);
    assert!(matches!(
        admit(&view, None, restricted, 8, 2),
        Err(WgpuRenderError::InvalidTarget(_))
    ));
    restricted = caps;
    restricted.flags.remove(Flags::FILTERABLE);
    admit(&view, None, restricted, 7, 0).unwrap();
    view.copies.push(PainterOrder::default());
    assert!(matches!(
        admit(&view, None, restricted, 8, 2),
        Err(WgpuRenderError::InvalidTarget(_))
    ));
    admit(&view, Some(T::Stencil8), caps, 7, 0).unwrap();
    view.receivers
        .insert(Entity::PLACEHOLDER, SpriteMaskReceiver2d::default());
    admit(&view, None, caps, 7, 0).unwrap();
    for stencil in [Some(T::Stencil8), Some(T::Depth24PlusStencil8)] {
        assert!(matches!(
            admit(&view, stencil, caps, 7, 2),
            Err(WgpuRenderError::Capacity(_))
        ));
        assert!(matches!(
            admit(&view, stencil, caps, 8, 1),
            Err(WgpuRenderError::PipelineRequirements {
                label: "nara.2d.sprite_mask",
                ..
            })
        ));
        admit(&view, stencil, caps, 8, 2).unwrap();
    }
}

#[test]
fn water_mesh_snapshot_obeys_copy_barriers_and_group_anchors() {
    use crate::{
        BackBufferSprite2d, CanvasGroup2d,
        material::{SamplerDescriptor, water_2d},
        mesh2d::{Mesh2d, Mesh2dAsset},
    };
    use nara_core::Color;
    use nara_render_core::{
        ExtractedViews, RenderFrameSourceGeneration, build_image_render_frame_packet,
        gpu::RenderViewPass,
    };
    use nara_scene::spatial::ChildOf;
    let (mut app, target) = crate::water2d::tests::scene();
    let world = app.world_mut().unwrap();
    let rect = nara_asset::add_asset(
        world,
        Mesh2dAsset::try_rect(Vec2::ONE, Color::WHITE).unwrap(),
    )
    .unwrap();
    let mat = water_2d(Default::default()).unwrap();
    let mesh = Mesh2d::new(rect);
    let equal = world
        .spawn((mesh.clone(), mat.clone(), BackBufferSprite2d))
        .id();
    let later = world
        .spawn((
            mesh.clone().with_z_order(2.).with_texture(target.image()),
            mat.clone(),
            BackBufferSprite2d,
        ))
        .id();
    let group = world.spawn(CanvasGroup2d::default()).id();
    let child = world
        .spawn((
            mesh.clone().with_z_order(3.),
            mat.clone(),
            BackBufferSprite2d,
            ChildOf(group),
        ))
        .id();
    world.spawn((mesh.with_z_order(-1.), ChildOf(group)));
    app.update_with_delta(std::time::Duration::ZERO).unwrap();
    let world = app.world();
    let packet = build_image_render_frame_packet(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        world.resource::<ExtractedViews>(),
        target,
    )
    .unwrap()
    .unwrap();
    let mut pass = crate::gpu::SpriteTilePass::default();
    pass.begin_frame_extraction(world, &[&packet], true);
    pass.extract(world, &packet, &|_, _| false);
    let capture = &pass.captures[&packet.target().logical_id()];
    assert!(capture.geometry_error.is_none());
    let aux = capture.auxiliary.for_view(0);
    let sampler = |entity| {
        let i = aux.iter().position(|draw| draw.entity == entity).unwrap();
        capture
            .canvas
            .snapshot_sampler(DrawSource::Aux(i), &capture.sprites, aux)
    };
    assert_eq!(sampler(equal), None);
    assert_eq!(sampler(child), None);
    assert_eq!(sampler(later), Some(SamplerDescriptor::LINEAR_CLAMP));
    assert_eq!(capture.auxiliary.custom_meshes(0).count(), 3);
    capture.auxiliary.read_frame_images(|_| true, &mut |_| {
        panic!("replaced primary created a target cycle")
    });
    let mut prepared = PreparedView::default();
    capture
        .canvas
        .build_commands(0, &packet.views()[0], &capture.sprites, aux, &mut prepared);
    assert!(matches!(
        &prepared.canvas_commands.scopes[0].commands[..],
        [Command::Composite(_), Command::Copy]
    ));
}

#[test]
fn water_reflection_is_projected_for_each_view() {
    use nara_render_core::{
        ExtractedViews, RenderFrameSourceGeneration, ViewportRect, build_image_render_frame_packet,
        gpu::RenderViewPass,
    };
    use nara_scene::spatial::Transform;
    let (mut app, target) = crate::water2d::tests::scene();
    let world = app.world_mut().unwrap();
    let camera = *world.query::<&crate::Camera>().single(world).unwrap();
    world.spawn((
        camera
            .with_order(1)
            .with_viewport(ViewportRect::new(32, 40, 400, 300).unwrap())
            .with_viewport_clear(true),
        Transform::from_xy(0., 2.),
    ));
    world.spawn((
        crate::WaterSurface2d::new(8., 3.),
        Transform::from_xy(0., 1.),
    ));
    app.update_with_delta(std::time::Duration::from_millis(20))
        .unwrap();
    let world = app.world();
    let packet = build_image_render_frame_packet(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        world.resource::<ExtractedViews>(),
        target,
    )
    .unwrap()
    .unwrap();
    let mut pass = crate::gpu::SpriteTilePass::default();
    pass.begin_frame_extraction(world, &[&packet], true);
    pass.extract(world, &packet, &|_, _| false);
    let capture = &pass.captures[&packet.target().logical_id()];
    for (index, line) in [0.4, 0.6].into_iter().enumerate() {
        let mesh = capture.auxiliary.custom_meshes(index).next().unwrap();
        let binding = mesh.material.as_ref().unwrap();
        assert!((binding.get_f32("surface_screen_y").unwrap() - line).abs() < 1e-6);
        assert!((binding.get_f32("screen_height_uv").unwrap() - 0.3).abs() < 1e-6);
        assert!(capture.auxiliary.for_view(index)[0].samples_snapshot());
    }
}

#[test]
fn combined_stencil_fallback_keeps_depth_read_only() {
    use wgpu::TextureFormat::{Depth24PlusStencil8, Stencil8};
    for write in [false, true] {
        let combined = stencil_state(Depth24PlusStencil8, write);
        let standalone = stencil_state(Stencil8, write);
        assert_eq!(combined.depth_write_enabled, Some(false));
        assert_eq!(standalone.depth_write_enabled, None);
        assert_eq!(combined.stencil, standalone.stencil);
    }
}

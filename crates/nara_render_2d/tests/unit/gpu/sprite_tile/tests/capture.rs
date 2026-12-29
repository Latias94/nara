use super::*;
use crate::sprite::PainterOrder;
use crate::sprite_render::{
    PreparedTexture2d,
    scene::{CanvasNode, ExtractedScene2d},
    subtrees::ExtractedSubtrees,
};
use nara_render_core::{
    ExtractedViews, RenderFrameBuilder, RenderFrameSourceGeneration, RenderImagePacket,
};
use nara_render_data::{RenderLayers, SpriteMask2d, SpriteMaskReceiver2d};

fn packets() -> [RenderFramePacket; 2] {
    let targets = std::array::from_fn::<_, 2, _>(|_| {
        RenderImagePacket::new(
            RenderImage2d::allocate_handle().unwrap(),
            Extent2d::new(4, 4).unwrap(),
        )
        .unwrap()
    });
    let mut views = ExtractedViews::default();
    for target in targets {
        views.push(view(
            RenderTarget::Image(target.image()),
            0,
            0,
            ViewLoadOp::Clear(Color::BLACK),
        ));
    }
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let mut builder = RenderFrameBuilder::new(generation, 1, &views);
    for target in targets {
        builder.add_image(target);
    }
    let frame = builder.build().unwrap();
    targets.map(|target| {
        frame
            .packets()
            .iter()
            .find(|packet| packet.target().logical_id() == RenderTarget::Image(target.image()))
            .unwrap()
            .clone()
    })
}

fn node() -> CanvasNode {
    CanvasNode {
        parent: None,
        group: None,
        clip: None,
        affine: None,
        layers: RenderLayers::DEFAULT,
        visible: true,
        writer: None,
        receiver: None,
        sample: true,
    }
}

fn copy_scene(world: &mut World) -> nara_ecs::Entity {
    let entity = world.spawn_empty().id();
    let mut scene = ExtractedScene2d::default();
    scene.canvas.insert(entity, node());
    world.insert_resource(scene);
    world.insert_resource(ExtractedSubtrees {
        has_effects: true,
        copies: vec![(PainterOrder::default(), RenderLayers::DEFAULT)],
        ..Default::default()
    });
    entity
}

#[test]
fn painter_runs_split_a_batch_after_equal_keys_and_keep_groups_atomic() {
    let [packet, _] = packets();
    let mut world = World::new();
    let owner = copy_scene(&mut world);
    let RenderTarget::Image(image) = packet.target().logical_id() else {
        unreachable!()
    };
    let mut sprite = batch(&packet.views()[0], 0, Color::WHITE, None);
    sprite.image = Some(PreparedTexture2d::RenderTarget(image));
    sprite.instances = vec![sprite.instances[0]; 3].into();
    let mut batches = SpriteBatches::default();
    batches.replace(vec![sprite]);
    batches.owners = Some(Arc::from([owner; 3]));
    let orders = |keys: [i32; 3]| {
        Arc::from(keys.map(|sort_key| PainterOrder {
            sort_key,
            ..Default::default()
        }))
    };
    for (keys, grouped, expected) in [
        ([-1, 0, 1], false, 2),
        ([-1, 0, 1], true, 3),
        ([1, 2, 3], true, 0),
    ] {
        batches.painter_orders = orders(keys);
        world.insert_resource(batches.clone());
        world
            .resource_mut::<ExtractedScene2d>()
            .canvas
            .get_mut(&owner)
            .unwrap()
            .group = grouped.then(Default::default);
        let mut pass = SpriteTilePass::default();
        pass.extract(&world, &packet, &|_, _| false);
        let capture = pass.active();
        let mut reads = Vec::new();
        capture.read_frame_images(&mut |id| reads.push(id));
        assert_eq!(
            reads.as_slice(),
            (expected != 0).then_some(image).as_slice()
        );
        let runs = capture.canvas.runs(0);
        assert_eq!(runs.len(), if expected == 2 { 2 } else { 1 });
        for i in 0..3 {
            assert_eq!(
                capture.canvas.run(DrawPosition(0, i)).needs_original(),
                i < expected
            );
        }
    }
}

#[test]
fn tilemap_shares_placement_but_never_sprite_mask_or_snapshot() {
    let [packet, _] = packets();
    let mut world = World::new();
    let owner = copy_scene(&mut world);
    let mut sprite = batch(&packet.views()[0], 0, Color::WHITE, None);
    sprite.sort_key = 1;
    let mut tile = sprite.clone();
    tile.kind = SpriteBatchKind::Tilemap;
    let mut batches = SpriteBatches::default();
    batches.replace(vec![sprite, tile]);
    batches.owners = Some(Arc::from([owner; 2]));
    world.insert_resource(batches);
    for visible in [false, true] {
        let mut scene = world.resource_mut::<ExtractedScene2d>();
        let node = scene.canvas.get_mut(&owner).unwrap();
        node.writer = Some(SpriteMask2d {
            visible,
            ..Default::default()
        });
        node.receiver = Some(SpriteMaskReceiver2d::default());
        let mut pass = SpriteTilePass::default();
        pass.extract(&world, &packet, &|_, _| false);
        let canvas = &pass.active().canvas;
        let sprite = canvas.run(DrawPosition(0, 0));
        let tile = canvas.run(DrawPosition(1, 0));
        assert!(sprite.needs_original());
        assert_eq!(sprite.samples_snapshot(), visible);
        assert!(!tile.samples_snapshot());
        assert!(sprite.has_mask_effect());
        assert!(!tile.has_mask_effect());
    }
}

#[test]
fn non_member_views_and_invisible_instances_cannot_promote_mips() {
    use nara_asset::image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat};
    use nara_render_core::image::PreparedImageResource;
    let [a, b] = packets();
    let mut world = World::new();
    let owner = copy_scene(&mut world);
    let hidden = world.spawn_empty().id();
    world.resource_mut::<ExtractedScene2d>().canvas.insert(
        hidden,
        CanvasNode {
            visible: false,
            group: Some(Default::default()),
            ..node()
        },
    );
    let extent = ImageExtent::new(64, 64);
    let levels = extent.mip_level_count();
    let bytes = (0..levels)
        .map(|level| extent.mip_extent(level).unwrap().pixel_count() as usize * 4)
        .sum();
    let image = ImageAsset::with_mips(
        extent,
        ImageFormat::Rgba8,
        ImageColorSpace::Srgb,
        levels,
        vec![255; bytes],
    )
    .unwrap();
    let mut sprite = batch(
        &a.views()[0],
        a.extraction_view_index(0).unwrap(),
        Color::WHITE,
        None,
    );
    sprite.image = Some(PreparedTexture2d::Inline(
        PreparedImageResource::from_image(&image),
    ));
    sprite.material.sampler = SamplerDescriptor::LINEAR_CLAMP;
    let mut small = sprite.instances[0];
    small.x_axis = Vec2::X * 0.25;
    small.y_axis = Vec2::Y * 0.25;
    let mut large = small;
    large.x_axis *= 64.;
    sprite.instances = vec![small, large].into();
    let mut batches = SpriteBatches::default();
    batches.replace(vec![sprite]);
    batches.owners = Some(Arc::from([owner, hidden]));
    world.insert_resource(batches);
    let mut pass = SpriteTilePass::default();
    pass.extract(&world, &a, &|_, _| false);
    pass.extract(&world, &b, &|_, _| false);
    let mut demands = Vec::new();
    pass.collect_mip_demands(&mut demands);
    assert_eq!(demands.len(), 1);
    assert_eq!(demands[0].desired_mip(), 6);
    pass.finish_frame_extraction(true);
    demands.clear();
    pass.collect_mip_demands(&mut demands);
    assert!(demands.is_empty());
}

#[test]
fn aborted_and_busy_targets_preserve_last_submission_and_drop_partial_picks() {
    let [a, b] = packets();
    let world = World::new();
    let mut pass = SpriteTilePass::default();
    let old = ViewMsaa::Off.diagnostic(LightingTier::Tiled);
    let new = ViewMsaa::X4.diagnostic(LightingTier::Tiled);
    let diagnostic = |pass: &SpriteTilePass, frame: &RenderFramePacket| {
        pass.view_raster_diagnostics(frame.target().logical_id(), frame.views()[0].id)
    };
    for frame in [&a, &b] {
        pass.view_diagnostics
            .insert((frame.target().logical_id(), frame.views()[0].id), old);
    }
    for abort in [true, false] {
        pass.begin_frame_extraction(&world, &[&a, &b], true);
        pass.begin_frame(&world, &[&a, &b]);
        for frame in [&a, &b] {
            pass.extract(&world, frame, &|_, _| false);
        }
        for frame in [&b, &a] {
            pass.begin_target(frame.target());
            let target = frame.target().logical_id();
            assert_eq!(pass.active_target, Some(target));
            pass.captures
                .get_mut(&target)
                .unwrap()
                .raster
                .push((frame.views()[0].id, new));
            pass.recorded_picks
                .insert(pick_key(frame), PresentedTarget2d::capture(frame));
        }
        pass.prepared_ready = true;
        pass.finish_unpresented_target(&a, false);
        assert!(!pass.prepared_ready);
        assert!(!pass.recorded_picks.contains_key(&pick_key(&a)));
        assert!(pass.recorded_picks.contains_key(&pick_key(&b)));
        if abort {
            pass.abort_frame();
            assert!(pass.recorded_picks.is_empty());
        }
        pass.finish_frame_extraction(!abort);
        assert_eq!(diagnostic(&pass, &a), Some(old));
        assert_eq!(diagnostic(&pass, &b), Some(if abort { old } else { new }));
        assert_eq!(pass.recycled_captures.len(), 2);
        assert!(pass.captures.is_empty());
    }
    pass.begin_frame_extraction(&world, &[&a], false);
    pass.extract(&world, &a, &|_, _| false);
    assert!(pass.active().raster.is_empty());
    pass.finish_frame_extraction(true);
    assert_eq!(diagnostic(&pass, &b), Some(new));
}

#[test]
fn snapshot_replaces_only_the_primary_render_image() {
    let [packet, _] = packets();
    let mut world = World::new();
    let owner = copy_scene(&mut world);
    let extra = RenderImage2d::allocate_handle().unwrap();
    let id = "0193a100-1111-7000-8000-000000000001".parse().unwrap();
    let binding = Material2dAsset::from_cooked(&fixture::color(id, [1.; 4]))
        .unwrap()
        .bind_cooked_shader(include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/sprite_hook.txt"
        )))
        .unwrap();
    let mut sprite = batch(&packet.views()[0], 0, Color::WHITE, None);
    sprite.sort_key = 1;
    sprite.image = Some(PreparedTexture2d::RenderTarget(
        RenderImage2d::allocate_handle().unwrap(),
    ));
    sprite.material_extension = Some(Arc::new(PreparedMaterial2d {
        binding,
        textures: vec![(1, PreparedTexture2d::RenderTarget(extra))],
    }));
    let mut batches = SpriteBatches::default();
    batches.replace(vec![sprite]);
    batches.owners = Some(Arc::from([owner]));
    assert!(batches.has_frame_images(&packet));
    world.insert_resource(batches);
    let mut pass = SpriteTilePass::default();
    pass.extract(&world, &packet, &|_, _| false);
    let mut reads = Vec::new();
    pass.active().read_frame_images(&mut |id| reads.push(id));
    assert_eq!(reads, [extra]);
}

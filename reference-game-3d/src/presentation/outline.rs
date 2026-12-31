use nara::{
    ecs::schedule::IntoScheduleConfigs,
    prelude::*,
    render_core::{CameraCanvasSet, CanvasCandidate, graph::PassId, view::RenderExtractSet},
    render_wgpu::{PostProcessStage, RenderPassRegistry, SelectionOutline},
    render3d::SelectionMask3dPass,
    window::{PrimaryWindowId, Window},
};

use crate::{
    GameResult,
    simulation::{Phase, Run},
};

const MASK: PassId = PassId("relay_vault.selection_mask");
const OUTLINE: PassId = PassId("relay_vault.selection_outline");

/// Renders the active objective and the level geometry that can occlude it into a mask.
#[derive(Component)]
pub(crate) enum OutlineGeometry {
    Occluder,
    Objective(Phase),
}

#[derive(Clone, Copy, Resource)]
pub(crate) struct ObjectiveMask {
    pub(crate) image: Handle<RenderImage2d>,
    target: RenderTarget,
}

pub(super) fn install(app: &mut App, camera: Entity, target: RenderTarget) -> GameResult<()> {
    let image = RenderImage2d::allocate_handle()?;
    let world = app.world_mut()?;
    world.insert_resource(ObjectiveMask { image, target });
    let mut passes = world
        .get_non_send_mut::<RenderPassRegistry>()
        .ok_or("Relay Vault needs the 3D render pass registry")?;
    passes.register_overlay(
        MASK,
        SelectionMask3dPass::new(image, camera, |world, entity| {
            let phase = world.resource::<Run>().phase;
            if !matches!(phase, Phase::FindCell | Phase::ChargeGate) { return None; }
            Some(matches!(world.get::<OutlineGeometry>(entity)?, OutlineGeometry::Objective(objective) if *objective == phase))
        }),
    )?;
    passes.register_post_process(
        OUTLINE,
        PostProcessStage::AfterToneMapping,
        SelectionOutline::from_frame_image(Color::rgb(0.10, 0.90, 0.85), image),
    )?;
    install_systems(app)
}

pub(super) fn install_systems(app: &mut App) -> GameResult<()> {
    app.add_systems(
        RenderExtract,
        resize_mask
            .after(CameraCanvasSet::Resolve)
            .before(RenderExtractSet::AdditionalViews),
    )?;
    Ok(())
}

fn resize_mask(
    mask: Res<ObjectiveMask>,
    primary: Option<Res<PrimaryWindowId>>,
    candidate: Res<CanvasCandidate>,
    windows: Query<&Window>,
    mut targets: ResMut<RenderImageTargets>,
) {
    if candidate.failed() {
        // Merge keeps the last coherent extraction, including its image targets.
        return;
    }
    let extent = match mask.target {
        RenderTarget::Image(image) => targets.get(image).map(|packet| packet.extent()),
        target => target
            .window_id(primary.map(|primary| primary.0))
            .and_then(|id| {
                let resolution = windows.iter().find(|window| window.id == id)?.resolution;
                let extent = Extent2d::new(resolution.physical_width, resolution.physical_height)?;
                Some(candidate.canvas().map_or(extent, WorldCanvas::extent))
            }),
    };
    let Some(packet) = extent.and_then(|extent| RenderImagePacket::new(mask.image, extent).ok())
    else {
        if targets.get(mask.image).is_some() {
            targets.remove(mask.image);
        }
        return;
    };
    let packet = packet.with_post_process_mode(PostProcessMode::Disabled);
    if targets.get(mask.image) != Some(packet) {
        targets.insert(packet);
        targets.add_dependency(RenderTargetDependency {
            producer: mask.image,
            consumer: mask.target,
        });
    }
}

#[test]
fn mask_follows_every_resolved_raster_before_presentation() -> GameResult<()> {
    use nara::{
        render_core::{
            CameraCanvasInputs, ExtractedViews, PixelArtPreset2d, RenderFrameBuilder, RenderPlugin,
        },
        render3d::install_pbr_view_extraction,
        scene::spatial::SpatialPlugin,
        window::{WindowId, WindowResolution},
    };
    let mut app = App::new();
    app.add_plugin(SpatialPlugin)?;
    install_pbr_view_extraction(&mut app)?;
    app.add_plugin(RenderPlugin::default())?;
    let id = WindowId::PRIMARY;
    let target = RenderTarget::Window(id);
    let image = RenderImage2d::allocate_handle()?;
    app.insert_resource(PrimaryWindowId(id))?
        .insert_resource(ObjectiveMask { image, target })?;
    let window = app
        .world_mut()?
        .spawn(Window::new("Vault", WindowResolution::new(1120, 720)).with_id(id))
        .id();
    app.world_mut()?
        .spawn((Camera::pbr_3d(), Transform::default()));
    install_systems(&mut app)?;
    let sizes = [(1120, 720), (1064, 684), (980, 630), (1120, 720)];
    let mut declarations = sizes.into_iter();
    app.add_systems(
        RenderExtract,
        (move |mut inputs: ResMut<CameraCanvasInputs>| {
            let (width, height) = declarations.next().unwrap();
            if width < 1120 {
                let preset = PixelArtPreset2d::new([width, height].into())
                    .with_integer_scaling(false)
                    .with_pixel_snap(false)
                    .with_nearest_sampling(false);
                inputs.declarations.push((window, target, preset));
            }
        })
        .after(CameraCanvasSet::Collect)
        .before(CameraCanvasSet::Resolve),
    )?;
    let generation = nara::render_core::RenderFrameSourceGeneration::try_acquire().unwrap();
    for (index, (width, height)) in sizes.into_iter().enumerate() {
        app.update_with_delta(std::time::Duration::ZERO)?;
        let world = app.world();
        let views = world.resource::<ExtractedViews>();
        let mut builder = RenderFrameBuilder::new(generation, index as u64, views);
        builder.primary_window(Some(id));
        builder.add_window(world.get::<Window>(window).unwrap(), false);
        builder.add_image_targets(views.image_targets());
        let frame = builder.build()?;
        let packet = frame.packet(target).unwrap();
        let expected = Extent2d::new(width, height).unwrap();
        let raster = packet.views()[0].viewport.extent();
        assert_eq!(raster, expected);
        assert_eq!(packet.image_input(image).unwrap().extent(), raster);
        // Emulate the delayed publication that the following extraction must ignore.
        if let Some(canvas) = packet.world_canvas() {
            app.world_mut()?.insert_resource(canvas.canvas());
        }
    }
    Ok(())
}

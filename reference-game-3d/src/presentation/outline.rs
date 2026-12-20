use nara::{
    ecs::schedule::IntoScheduleConfigs,
    prelude::*,
    render_core::{graph::PassId, view::RenderExtractSet},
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
        resize_mask.before(RenderExtractSet::AdditionalViews),
    )?;
    Ok(())
}

fn resize_mask(
    mask: Res<ObjectiveMask>,
    primary: Option<Res<PrimaryWindowId>>,
    canvas: Option<Res<WorldCanvas>>,
    windows: Query<&Window>,
    mut targets: ResMut<RenderImageTargets>,
) {
    let extent = match mask.target {
        RenderTarget::Image(image) => targets.get(image).map(|packet| packet.extent()),
        target => target
            .window_id(primary.map(|primary| primary.0))
            .and_then(|id| {
                let resolution = windows.iter().find(|window| window.id == id)?.resolution;
                let extent = Extent2d::new(resolution.physical_width, resolution.physical_height)?;
                Some(canvas.as_ref().map_or(extent, |canvas| canvas.extent()))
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

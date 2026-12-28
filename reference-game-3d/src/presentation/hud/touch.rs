use crate::simulation::{FIRE, SCREEN_MOVE};
use nara::{
    core::Vec2,
    ecs::{Res, ResMut, Resource},
    input::*,
};

#[derive(Resource, Default)]
pub(super) struct Layout {
    revision: u64,
    retired: bool,
}

pub(super) fn layout(
    mut state: ResMut<Layout>,
    frame: Res<InputFrame>,
    #[cfg(not(target_arch = "wasm32"))] handles: Option<
        Res<nara::window::backend::BackendWindowHandles>,
    >,
    maps: Res<ActionMaps>,
    mut controls: ResMut<VirtualControls>,
    mut actions: ResMut<ActionState>,
) -> nara::ecs::bevy_ecs::error::Result {
    if frame.is_resolved() {
        return Ok(());
    }
    let installed = controls
        .layout(InputWindowId::PRIMARY, InputSeatId::PRIMARY)
        .is_some();
    let mut rect = (!installed && !state.retired).then_some((Vec2::ZERO, Vec2::new(1120., 720.)));
    for edge in frame
        .edges()
        .iter()
        .filter(|edge| edge.window == InputWindowId::PRIMARY)
    {
        if let InputEdgeKind::Window(event) = edge.kind {
            match event {
                InputWindowEvent::SurfaceRetired => {
                    state.retired = true;
                    rect = None;
                }
                InputWindowEvent::Resized { logical_size } => {
                    rect = Some((Vec2::ZERO, logical_size))
                }
                InputWindowEvent::ViewportMetricsChanged {
                    geometry_revision,
                    usable_min,
                    usable_max,
                    ..
                } => {
                    state.revision = geometry_revision;
                    rect = Some((usable_min.into(), usable_max.into()));
                }
                _ => {}
            }
        }
    }
    // Native hosts may already have a viewport when the HUD is mounted. Use the
    // same logical interaction region as the window input projection.
    #[cfg(not(target_arch = "wasm32"))]
    if let Some(handles) = handles
        && handles.is_surface_target_active(nara::window::WindowId::PRIMARY)
        && let Some(metrics) = handles.viewport_metrics(nara::window::WindowId::PRIMARY)
        && (!installed || state.revision != metrics.geometry_revision || rect.is_some())
    {
        state.revision = metrics.geometry_revision;
        rect = metrics
            .usable_region(Default::default())
            .largest_rect()
            .map(|r| {
                (
                    Vec2::from_array(r.min.map(|v| v as f32)),
                    Vec2::from_array(r.max.map(|v| v as f32)),
                )
            });
    }
    if let Some((min, max)) = rect
        && min.cmplt(max).all()
    {
        controls.install(vault_layout(min, max, state.revision), &maps, &mut actions)?;
        state.retired = false;
    }
    Ok(())
}

pub(crate) fn vault_layout(min: Vec2, max: Vec2, geometry_revision: u64) -> VirtualControlLayout {
    let side = ((max.x - min.x) * 0.25)
        .min((max.y - min.y) * 0.32)
        .min(180.0);
    let control = |id, name, x, kind| VirtualControl {
        id: VirtualControlId(id),
        action: ActionId::new(name).unwrap(),
        context: ActionContext::gameplay(),
        region: TouchRegion {
            min: Vec2::new(x, max.y - side),
            max: Vec2::new(x + side, max.y),
        },
        kind,
    };
    VirtualControlLayout {
        window: InputWindowId::PRIMARY,
        seat: InputSeatId::PRIMARY,
        geometry_revision,
        usable: TouchRegion { min, max },
        controls: vec![
            control(
                1,
                SCREEN_MOVE,
                min.x,
                VirtualControlKind::Stick(VirtualStick {
                    mode: StickAnchorMode::Fixed,
                    radius: side * 0.5,
                    deadzone: 0.15,
                }),
            ),
            control(
                2,
                FIRE,
                max.x - side,
                VirtualControlKind::Button(Default::default()),
            ),
        ],
    }
}

use super::{PointerPick2d, PointerPickEvent2d, RayPickHit2d, sources::PickSources};
use crate::{
    focus::WindowFocus,
    origin::subtract,
    pointer::{PointerKey, PointerRoutes, geometry_retired},
};
use nara_core::Vec2;
use nara_ecs::{Entity, MessageWriter, Query, Res, ResMut, Resource};
use nara_input::{InputFrame, InputWindowEvent};
use nara_render_frame::{RenderPresentationStamp, WorldPointer};
use nara_scene::{WorldOriginRebaseEvent, WorldOriginRebasePoses3d};
use nara_window::{Window, WindowId};
use std::collections::BTreeMap;

#[derive(Default, Resource)]
pub(super) struct PickWindows2d {
    focus: WindowFocus,
    stale: BTreeMap<WindowId, RenderPresentationStamp>,
}

pub(super) fn rebase_pointer_routes(
    event: Res<WorldOriginRebaseEvent>,
    poses: Res<WorldOriginRebasePoses3d>,
    mut routes: ResMut<PointerRoutes<RayPickHit2d>>,
) {
    routes.for_each_pick_mut(|pick| {
        pick.hit.world_position = poses
            .translate_position(
                pick.hit.entity,
                pick.hit.world_position.extend(0.0),
                -event.delta,
            )
            .truncate();
    });
}

pub(super) fn capture_window_focus(
    input: Res<InputFrame>,
    windows: Query<(Entity, &Window)>,
    mut state: ResMut<PickWindows2d>,
    mut routes: ResMut<PointerRoutes<RayPickHit2d>>,
    mut events: MessageWriter<PointerPickEvent2d>,
) {
    // Full frames dispatch in First. Exact fixed steps capture and dispatch in FrameIntent.
    if input.is_resolved() {
        return;
    }
    let retired = state.focus.capture(&windows);
    routes.cancel_windows(&retired, &mut events);
}

pub(super) fn dispatch_2d_picks(
    input: Res<InputFrame>,
    pointer: WorldPointer<'_, '_>,
    sources: PickSources,
    mut state: ResMut<PickWindows2d>,
    mut routes: ResMut<PointerRoutes<RayPickHit2d>>,
    mut events: MessageWriter<PointerPickEvent2d>,
) {
    if input.is_resolved() {
        return;
    }
    state
        .stale
        .retain(|window, stamp| pointer.presentation_stamp(*window) == Some(*stamp));
    routes.prune(
        sources.entities,
        &sources.enabled,
        |window, pick| pointer.is_2d_view_presented(window, pick.view),
        &mut events,
    );
    routes.dispatch_edges(
        &input,
        &mut *state,
        |state, window, event| {
            if geometry_retired(event)
                && let Some(stamp) = pointer.presentation_stamp(window)
            {
                state.stale.insert(window, stamp);
            }
            match event {
                InputWindowEvent::Focused(value) => state.focus.set(window, value),
                InputWindowEvent::ApplicationSuspended => state.focus.suspend(|id| {
                    if let Some(stamp) = pointer.presentation_stamp(id) {
                        state.stale.insert(id, stamp);
                    }
                }),
                _ => {}
            }
        },
        |state, _index, key, logical_position| {
            resolve_pointer(&pointer, &sources, state, key, logical_position)
        },
        |camera| {
            sources
                .cameras
                .get(camera)
                .ok()
                .filter(|(_, camera)| camera.is_none_or(|c| c.flat().is_some()))
                .map_or(4.0, |(pick, _)| pick.drag_threshold)
        },
        &mut events,
    );
    routes.refresh_hover(
        |key, logical_position| resolve_pointer(&pointer, &sources, &state, key, logical_position),
        &mut events,
    );
}

fn resolve_pointer(
    pointer: &WorldPointer<'_, '_>,
    sources: &PickSources<'_, '_>,
    state: &PickWindows2d,
    (window, seat, source): PointerKey,
    logical_position: Vec2,
) -> Option<PointerPick2d> {
    if state.stale.contains_key(&window) || !state.focus.is_focused(window) {
        return None;
    }
    let projected = pointer.topmost_point_2d(window, logical_position)?;
    let (epoch, offset, frame) =
        sources
            .history
            .window_origin(window, projected.presentation, projected.view)?;
    let current = sources
        .world_origin
        .as_ref()
        .map_or([0.; 3], |o| o.accumulated_offset);
    let shift = sources
        .history
        .since(epoch, subtract(offset, current))
        .ok()?;
    Some(PointerPick2d {
        window,
        camera: projected.camera,
        view: projected.view,
        seat,
        pointer: source,
        logical_position,
        hit: sources.pick(projected, shift, &frame)?,
    })
}

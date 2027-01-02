use super::*;

pub(crate) fn window_ime(
    surfaces: &mut BTreeMap<UiId, Surface>,
    window: WindowId,
    stamp: Option<RenderPresentationStamp>,
    scale: f32,
    current: WindowImeClient,
    menus: Option<&crate::navigation::MenuScopes>,
    seats: (nara_input::InputSeatId, Option<&crate::UiInputSeats>),
) -> Option<(WindowImeState, WindowImeClient)> {
    let next = resolve_window_ime(surfaces, window, stamp, scale, current, menus, seats);
    for surface in surfaces.values_mut() {
        if let Some((_, _, client)) = surface.ime_client {
            if let Some((state, owner)) = next
                && owner == client
            {
                let tree = surface.document.tree();
                let composing = tree
                    .ime_target_for_seat(surface.document.root(), fret_core::SeatId::PRIMARY)
                    .is_some_and(|node| tree.marked_range_utf16(node).is_some());
                surface.document.inner.observation.ime = crate::UiImeSnapshot {
                    enabled: state.enabled,
                    candidate_valid: state.candidate_rect.is_some(),
                    client_current: true,
                    composing,
                };
            } else if client == current {
                surface.document.inner.observation.ime = Default::default();
                surface.ime_client = None;
            }
        }
    }
    next
}
pub(crate) enum PrimaryImeResolution {
    ModalScreen(UiId),
    RetainedWorldIme(UiId),
    PresentedWorldIme(UiId),
    ScreenIme(UiId),
    None,
}

pub(crate) fn resolve_primary_ime(
    surfaces: &BTreeMap<UiId, Surface>,
    window: WindowId,
    stamp: Option<RenderPresentationStamp>,
    current: WindowImeClient,
    admitted: impl Fn(UiId) -> bool,
    screen_eligible: impl Fn(UiId, &Surface) -> bool,
) -> PrimaryImeResolution {
    if let Some(modal_id) = surfaces
        .iter()
        .filter(|&(&id, surface)| screen_eligible(id, surface) && surface.has_interactive_modal())
        .max_by_key(|(_, surface)| surface.overlay_order())
        .map(|(&id, _)| id)
    {
        return PrimaryImeResolution::ModalScreen(modal_id);
    }
    // Between resize and the next confirmed world frame, retain only the exact
    // editor that already owns this window. Never select a different stale panel.
    if let Some(id) = surfaces.iter().find_map(|(&id, surface)| {
        (admitted(id)
            && surface.owns_world_ime(window, current)
            && stamp.is_none_or(|stamp| surface.world_focus_presentation(window, stamp).is_none()))
        .then_some(id)
    }) {
        return PrimaryImeResolution::RetainedWorldIme(id);
    }
    if let Some(id) = surfaces.iter().rev().find_map(|(&id, surface)| {
        (admitted(id)
            && surface.has_primary_ime_target()
            && stamp.is_some_and(|stamp| surface.world_focus_presentation(window, stamp).is_some()))
        .then_some(id)
    }) {
        return PrimaryImeResolution::PresentedWorldIme(id);
    }
    if let Some(id) = surfaces
        .iter()
        .filter(|&(&id, surface)| screen_eligible(id, surface) && surface.has_primary_ime_target())
        .max_by_key(|(_, surface)| surface.overlay_order())
        .map(|(&id, _)| id)
    {
        return PrimaryImeResolution::ScreenIme(id);
    }
    PrimaryImeResolution::None
}

fn resolve_window_ime(
    surfaces: &mut BTreeMap<UiId, Surface>,
    window: WindowId,
    stamp: Option<RenderPresentationStamp>,
    scale: f32,
    current: WindowImeClient,
    menus: Option<&crate::navigation::MenuScopes>,
    seats: (nara_input::InputSeatId, Option<&crate::UiInputSeats>),
) -> Option<(WindowImeState, WindowImeClient)> {
    let admitted = |id: UiId| {
        let Some(seat) = seats
            .1
            .map_or(Some(seats.0), |multiple| multiple.pointer_seat(id, seats.0))
        else {
            return false;
        };
        menus.is_none_or(|menus| menus.admits(window, seat, id, true))
    };
    let screen_eligible = |id: UiId, surface: &Surface| {
        admitted(id)
            && surface.world.visible
            && matches!(surface.mode, UiSurfaceMode::ScreenOverlay { .. })
            && (surface.screen_owner == Some(window)
                || surface
                    .route_owner
                    .is_some_and(|(owner, _)| owner == window))
    };
    let id = match resolve_primary_ime(surfaces, window, stamp, current, admitted, screen_eligible)
    {
        PrimaryImeResolution::ModalScreen(modal_id) => surfaces
            .get(&modal_id)
            .is_some_and(Surface::has_primary_ime_target)
            .then_some(modal_id)?,
        PrimaryImeResolution::RetainedWorldIme(id) => {
            let surface = surfaces.get(&id)?;
            return Some((
                WindowImeState {
                    enabled: true,
                    candidate_rect: None,
                },
                surface.ime_client?.2,
            ));
        }
        PrimaryImeResolution::PresentedWorldIme(id) | PrimaryImeResolution::ScreenIme(id) => id,
        PrimaryImeResolution::None => return None,
    };
    ime_state(surfaces.get_mut(&id)?, window, stamp, scale)
}

impl Surface {
    pub(crate) fn has_primary_ime_target(&self) -> bool {
        self.document
            .tree()
            .ime_target_for_seat(self.document.root(), fret_core::SeatId::PRIMARY)
            .is_some()
    }

    pub(crate) fn owns_world_ime(&self, window: WindowId, current: WindowImeClient) -> bool {
        self.world.visible
            && self.world.interactive
            && matches!(self.mode, UiSurfaceMode::WorldSpace3d { .. })
            && self.world_focus.is_some_and(|(w, _)| w == window)
            && self.ime_client.is_some_and(|(occupant, node, client)| {
                let tree = self.document.tree();
                client == current
                    && occupant.is_live_in(tree)
                    && tree.ime_target_for_seat(self.document.root(), fret_core::SeatId::PRIMARY)
                        == Some(node)
            })
    }
}
fn ime_state(
    surface: &mut Surface,
    window: WindowId,
    stamp: Option<RenderPresentationStamp>,
    scale: f32,
) -> Option<(WindowImeState, WindowImeClient)> {
    let query = surface.document.ime_query()?;
    let tree = surface.document.tree().occupant_id(query.node())?;
    if !surface
        .ime_client
        .is_some_and(|(previous_tree, node, _)| previous_tree == tree && node == query.node())
    {
        surface.ime_client = Some((tree, query.node(), WindowImeClient::allocate()));
    }
    let area = query.ime_anchor_rect();
    let candidate_rect = if query.clipped() {
        None
    } else if matches!(surface.mode, UiSurfaceMode::WorldSpace3d { .. }) {
        stamp
            .and_then(|stamp| surface.world_focus_presentation(window, stamp))
            .and_then(|presented| project_ime_rect(&presented.view, presented.mode, area, scale))
    } else if surface.screen_owner == Some(window)
        && surface.screen_receipt.is_some_and(|r| {
            Some(r.stamp) == stamp
                && r.binding == surface.binding_generation
                && r.layout == surface.document.settled_layout_revision()
        })
    {
        [area.x, area.y, area.width, area.height]
            .into_iter()
            .all(f32::is_finite)
            .then(|| WindowImeRect::new([area.x, area.y], [area.width, area.height]))
    } else {
        None
    };
    Some((
        WindowImeState {
            enabled: true,
            candidate_rect,
        },
        surface.ime_client?.2,
    ))
}

pub(super) fn project_ime_rect(
    view: &ExtractedView,
    mode: UiSurfaceMode,
    area: fret_render::Rect,
    scale: f32,
) -> Option<WindowImeRect> {
    let UiSurfaceMode::WorldSpace3d {
        transform,
        size_meters,
        resolution,
        ..
    } = mode
    else {
        return None;
    };
    if !scale.is_finite() || scale <= 0.0 {
        return None;
    }
    let extent = Vec2::new(resolution.width as f32, resolution.height as f32);
    let mut min = Vec2::splat(f32::INFINITY);
    let mut max = Vec2::splat(f32::NEG_INFINITY);
    for x in [area.x, area.x + area.width] {
        for y in [area.y, area.y + area.height] {
            let local = (Vec2::new(x, y) / extent - Vec2::splat(0.5)) * size_meters;
            let world = transform.transform_point3(Vec3::new(local.x, -local.y, 0.0));
            let point = view.world_to_viewport_3d(world)?.truncate() / scale;
            if !point.is_finite() {
                return None;
            }
            min = min.min(point);
            max = max.max(point);
        }
    }
    let size = max - min;
    size.is_finite()
        .then(|| WindowImeRect::new(min.to_array(), size.to_array()))
}

pub(super) fn window_is_focused(world: &mut World, id: WindowId) -> bool {
    let native_focused = world
        .query::<&Window>()
        .iter(world)
        .find(|window| window.id == id)
        .is_some_and(|window| window.focused);
    world
        .get_resource::<crate::native_ui::WorldUiRoutes>()
        .map_or(native_focused, |routes| {
            routes.window_focused(id, native_focused)
        })
}

pub(super) fn set_ime(
    world: &mut World,
    id: WindowId,
    (ime, client): (WindowImeState, WindowImeClient),
) {
    let focused = window_is_focused(world, id);
    if let Some((_, mut current, mut current_client)) = world
        .query::<(&Window, &mut WindowImeState, &mut WindowImeClient)>()
        .iter_mut(world)
        .find(|(window, ..)| window.id == id)
    {
        let (ime, client) = if focused {
            (ime, client)
        } else {
            Default::default()
        };
        current.set_if_neq(ime);
        current_client.set_if_neq(client);
    }
}

pub(super) fn clear_cursor(world: &mut World, id: WindowId) {
    if let Some((_, mut cursor)) = world
        .query::<(&Window, &mut WindowCursorHint)>()
        .iter_mut(world)
        .find(|(window, _)| window.id == id)
    {
        cursor.set_if_neq(WindowCursorHint::Inherit);
    }
}

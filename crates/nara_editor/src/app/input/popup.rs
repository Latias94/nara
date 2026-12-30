use super::*;

impl EditorApp {
    // Fret blurs the previous dock surface before focusing the next one. Both
    // events belong to one native dispatch, so settle unmatched blur at frame start.
    pub(in crate::app) fn settle_popup_focus(&mut self) {
        if self.blurred_pane.take().is_some() {
            self.open_menu = None;
            self.context_open = false;
        }
    }

    pub(in crate::app) fn dismiss_popups(&mut self, commands: &mut Vec<HostCommand>) {
        self.blurred_pane = None;
        if self.open_menu.take().is_some() {
            commands.extend([HEADER, OVERLAY].map(HostCommand::Redraw));
        }
        if std::mem::take(&mut self.context_open) {
            commands.push(HostCommand::Redraw(HIERARCHY));
        }
    }

    pub(in crate::app) fn align_menu(&mut self, header: &HostedSurface) {
        let Some(id) = self.open_menu else {
            return;
        };
        let width = header.tree.bounds(header.root).unwrap_or_default().width;
        let mut triggers = Vec::new();
        let mut pending = vec![header.root];
        while let Some(node) = pending.pop() {
            match header.tree.key(node) {
                Some("history-toggle") if id == HISTORY_MENU => {
                    if let Some(bounds) = header.tree.bounds(node) {
                        self.menu_x = PopupPlacement::HISTORY.place([bounds.x, 0.], [width, 0.])[0];
                    }
                    return;
                }
                Some("menu-trigger") => {
                    if let Some(bounds) = header.tree.bounds(node) {
                        triggers.push(bounds.x);
                    }
                }
                _ => pending.extend_from_slice(header.tree.children(node)),
            }
        }
        triggers.sort_by(f32::total_cmp);
        // Extension groups use a separate ID range but share header ordering.
        let index = if id >= 1000 {
            id - 1000
        } else {
            id.saturating_sub(1)
        };
        if let Some(x) = triggers.get(index as usize) {
            self.menu_x = PopupPlacement::MENU.place([*x, 0.], [width, 0.])[0];
        }
    }

    pub(in crate::app) fn outside_popup(
        &self,
        id: SurfaceId,
        ui: &HostedSurface,
        event: &InputEvent,
    ) -> bool {
        if self.open_menu.is_none() && !self.context_open {
            return false;
        }
        match event {
            InputEvent::PointerDown { .. } if self.context_open => id != HIERARCHY,
            InputEvent::PointerDown { button, .. } if id == OVERLAY => {
                *button != fret_core::PointerButton::Primary
            }
            InputEvent::PointerDown { point, .. } if id == HEADER => {
                // Keep the current menu until the next trigger receives its click.
                let mut nodes = vec![ui.root];
                let mut trigger = false;
                while let Some(node) = nodes.pop() {
                    if matches!(
                        ui.tree.key(node),
                        Some("menu-trigger" | "history-toggle" | "palette-open")
                    ) && ui.tree.visual_bounds(node).is_some_and(|b| {
                        (b.x..b.x + b.width).contains(&point[0])
                            && (b.y..b.y + b.height).contains(&point[1])
                    }) {
                        trigger = true;
                        break;
                    }
                    nodes.extend_from_slice(ui.tree.children(node));
                }
                !trigger
            }
            InputEvent::PointerDown { .. } => true,
            _ => false,
        }
    }
}

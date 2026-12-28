use std::collections::HashMap;

use nara_ecs::{Entity, Query};
use nara_window::{Window, WindowId};

#[derive(Default)]
pub(crate) struct WindowFocus {
    focus: HashMap<WindowId, bool>,
    observed: HashMap<WindowId, (Entity, bool)>,
}

impl WindowFocus {
    /// Captures host state before ingress mutates it. Exact steps may get focus updates
    /// only through input edges, so preserve edge state until the host observation changes.
    pub(crate) fn capture(&mut self, windows: &Query<(Entity, &Window)>) {
        self.observed.retain(|id, (entity, _)| {
            windows
                .get(*entity)
                .is_ok_and(|(_, window)| window.id == *id)
        });
        self.focus.retain(|id, _| self.observed.contains_key(id));
        for (entity, window) in windows {
            let observed = (entity, window.focused);
            if self.observed.insert(window.id, observed) != Some(observed) {
                self.set(window.id, window.focused);
            }
        }
    }

    pub(crate) fn suspend(&mut self) {
        for focused in self.focus.values_mut() {
            *focused = false;
        }
    }

    pub(crate) fn set(&mut self, window: WindowId, focused: bool) {
        self.focus.insert(window, focused);
    }

    pub(crate) fn is_focused(&self, window: WindowId) -> bool {
        self.focus.get(&window).copied().unwrap_or(false)
    }
}

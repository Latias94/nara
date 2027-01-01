use nara_ecs::{DetectChangesMut, Entity, Query, Resource, bevy_ecs::entity::EntityHashSet};
use nara_window::{CursorGrabMode, CursorOptions, Window};
use std::collections::HashMap;

#[derive(Default, Resource)]
pub(super) struct CursorGrabLeases(HashMap<Entity, CursorGrabLease>);

struct CursorGrabLease {
    original_visible: bool,
    original_grab: CursorGrabMode,
    active_holders: EntityHashSet,
}

impl CursorGrabLeases {
    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    pub(super) fn begin(&mut self) {
        for lease in self.0.values_mut() {
            lease.active_holders.clear();
        }
    }
    pub(super) fn acquire(
        &mut self,
        window_entity: Entity,
        cursor: &CursorOptions,
        holder: Entity,
    ) {
        self.0
            .entry(window_entity)
            .or_insert_with(|| CursorGrabLease {
                original_visible: cursor.visible,
                original_grab: cursor.grab_mode,
                active_holders: EntityHashSet::default(),
            })
            .active_holders
            .insert(holder);
    }
    pub(super) fn finish(&mut self, windows: &mut Query<(Entity, &Window, &mut CursorOptions)>) {
        self.0.retain(|&window, lease| {
            let Ok((_, _, mut cursor)) = windows.get_mut(window) else {
                return false;
            };
            let active = !lease.active_holders.is_empty();
            let mut next = *cursor;
            next.visible = !active && lease.original_visible;
            next.grab_mode = if active {
                CursorGrabMode::Locked
            } else {
                lease.original_grab
            };
            cursor.set_if_neq(next);
            active
        });
    }
}

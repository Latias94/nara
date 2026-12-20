//! Headless commands. Bind world methods at construction so the editor does not depend on
//! a particular renderer or own a second implementation of snapping and terrain editing.
use nara_animation::timeline::{SharedTimelinePreviewSession, TimelineAsset, TimelinePreviewFrame};
use nara_core::EntityUuid;

enum KitCommand<I> {
    Place(I),
    Remove(EntityUuid),
    Swap(EntityUuid, String),
}

/// Bind the layout's place, remove and swap_piece methods. The stack owns the layout so
/// external mutation cannot invalidate inverse commands.
pub struct LevelKitUndoStack<L, I, E> {
    layout: L,
    place: fn(&mut L, I) -> Result<EntityUuid, E>,
    remove: fn(&mut L, EntityUuid) -> Result<I, E>,
    swap: fn(&mut L, EntityUuid, &str) -> Result<String, E>,
    undo: Vec<KitCommand<I>>,
    redo: Vec<KitCommand<I>>,
}

impl<L, I: Clone, E> LevelKitUndoStack<L, I, E> {
    pub fn new(
        layout: L,
        place: fn(&mut L, I) -> Result<EntityUuid, E>,
        remove: fn(&mut L, EntityUuid) -> Result<I, E>,
        swap: fn(&mut L, EntityUuid, &str) -> Result<String, E>,
    ) -> Self {
        Self {
            layout,
            place,
            remove,
            swap,
            undo: Vec::new(),
            redo: Vec::new(),
        }
    }

    pub fn layout(&self) -> &L {
        &self.layout
    }

    pub fn place(&mut self, instance: I) -> Result<EntityUuid, E> {
        let id = (self.place)(&mut self.layout, instance)?;
        self.undo.push(KitCommand::Remove(id));
        self.redo.clear();
        Ok(id)
    }

    pub fn swap_piece(&mut self, id: EntityUuid, piece: &str) -> Result<(), E> {
        let old = (self.swap)(&mut self.layout, id, piece)?;
        if old != piece {
            self.undo.push(KitCommand::Swap(id, old));
            self.redo.clear();
        }
        Ok(())
    }

    pub fn undo(&mut self) -> Result<bool, E> {
        self.transfer(true)
    }

    pub fn redo(&mut self) -> Result<bool, E> {
        self.transfer(false)
    }

    fn transfer(&mut self, undo: bool) -> Result<bool, E> {
        let (from, to) = if undo {
            (&mut self.undo, &mut self.redo)
        } else {
            (&mut self.redo, &mut self.undo)
        };
        let Some(command) = from.last() else {
            return Ok(false);
        };
        let inverse = match command {
            KitCommand::Place(instance) => {
                KitCommand::Remove((self.place)(&mut self.layout, instance.clone())?)
            }
            KitCommand::Remove(id) => KitCommand::Place((self.remove)(&mut self.layout, *id)?),
            KitCommand::Swap(id, piece) => {
                KitCommand::Swap(*id, (self.swap)(&mut self.layout, *id, piece)?)
            }
        };
        from.pop();
        to.push(inverse);
        Ok(true)
    }
}

/// A single patch log with a cursor. Each successful edit, undo or redo returns the exact
/// patch whose dirty regions the host must invalidate. Empty strokes retain redo history.
pub struct TerrainBrushUndoStack<G, S, P, E> {
    grid: G,
    apply: fn(&mut G, S) -> Result<P, E>,
    undo: fn(&mut G, &P) -> Result<(), E>,
    redo: fn(&mut G, &P) -> Result<(), E>,
    is_empty: fn(&P) -> bool,
    patches: Vec<P>,
    cursor: usize,
}

impl<G, S, P, E> TerrainBrushUndoStack<G, S, P, E> {
    pub fn new(
        grid: G,
        apply: fn(&mut G, S) -> Result<P, E>,
        undo: fn(&mut G, &P) -> Result<(), E>,
        redo: fn(&mut G, &P) -> Result<(), E>,
        is_empty: fn(&P) -> bool,
    ) -> Self {
        Self {
            grid,
            apply,
            undo,
            redo,
            is_empty,
            patches: Vec::new(),
            cursor: 0,
        }
    }

    pub fn grid(&self) -> &G {
        &self.grid
    }

    pub fn apply_stroke(&mut self, stroke: S) -> Result<Option<&P>, E> {
        let patch = (self.apply)(&mut self.grid, stroke)?;
        if (self.is_empty)(&patch) {
            return Ok(None);
        }
        self.patches.truncate(self.cursor);
        self.patches.push(patch);
        self.cursor += 1;
        Ok(self.patches.last())
    }

    pub fn undo(&mut self) -> Result<Option<&P>, E> {
        let Some(index) = self.cursor.checked_sub(1) else {
            return Ok(None);
        };
        let patch = &self.patches[index];
        (self.undo)(&mut self.grid, patch)?;
        self.cursor = index;
        Ok(Some(patch))
    }

    pub fn redo(&mut self) -> Result<Option<&P>, E> {
        let Some(patch) = self.patches.get(self.cursor) else {
            return Ok(None);
        };
        (self.redo)(&mut self.grid, patch)?;
        self.cursor += 1;
        Ok(Some(patch))
    }
}

/// Transient transport commands never enter the document undo history.
pub struct SharedTimelinePreviewController {
    session: SharedTimelinePreviewSession,
}

impl SharedTimelinePreviewController {
    pub fn new(asset: TimelineAsset) -> Self {
        Self {
            session: SharedTimelinePreviewSession::new(asset),
        }
    }

    pub fn session(&self) -> &SharedTimelinePreviewSession {
        &self.session
    }

    pub fn play(&mut self) {
        self.session.play();
    }

    pub fn pause(&mut self) {
        self.session.pause();
    }

    pub fn restart(&mut self) {
        self.session.restart();
    }

    pub fn tick(&mut self, dt: f32) -> TimelinePreviewFrame {
        self.session.tick(dt)
    }

    pub fn step_fixed(&mut self, dt: f32) -> TimelinePreviewFrame {
        self.session.step_fixed(dt)
    }

    pub fn scrub(&mut self, time: f32) -> TimelinePreviewFrame {
        self.session.seek(time)
    }

    pub fn set_audio_muted(&mut self, muted: bool) {
        self.session.audio_muted = muted;
    }

    pub fn set_window_focused(&mut self, focused: bool) {
        self.session.set_window_focused(focused);
    }
}

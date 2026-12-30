//! Headless commands. Bind world methods at construction so the editor does not depend on
//! a particular renderer or own a second implementation of snapping and terrain editing.
use crate::{
    DocumentWorkspaceEdit, EditorTool, ToolActionOutcome,
    viewport::{
        GizmoDrag2D, GizmoHandle, GizmoSelection2D, GizmoSnap, GizmoTransformError, PanelPoint,
    },
};
use nara_animation::timeline::{SharedTimelinePreviewSession, TimelineAsset, TimelinePreviewFrame};
use nara_core::{DocumentId, EntityUuid};

/// Keep the press-time document, solver and selection together throughout capture.
#[must_use = "finish the transform to commit or cancel its gesture"]
pub struct TransformTool<D, S> {
    document: DocumentId,
    drag: D,
    selection: S,
}

macro_rules! impl_transform_tool {
    ($drag:ty, $selection:ty, $handle:ty) => {
        impl $drag {
            pub fn bind(
                self,
                document: DocumentId,
                selection: $selection,
            ) -> TransformTool<Self, $selection> {
                TransformTool {
                    document,
                    drag: self,
                    selection,
                }
            }
        }

        impl EditorTool for TransformTool<$drag, $selection> {
            type Context<'a> = DocumentWorkspaceEdit<'a>;
            type Input = (PanelPoint, GizmoSnap);
            type Preview<'a> = $handle;
            type Error = GizmoTransformError;

            fn preview(&self) -> $handle {
                self.drag.handle()
            }

            fn update_preview(
                &mut self,
                documents: Self::Context<'_>,
                (point, snap): Self::Input,
            ) -> Result<ToolActionOutcome, Self::Error> {
                let Some(delta) = self.drag.update(point, snap) else {
                    return Ok(ToolActionOutcome::Unchanged);
                };
                self.selection
                    .apply_in_workspace(documents, self.document, delta)
                    .map(ToolActionOutcome::preview)
            }

            fn finish(
                self,
                documents: Self::Context<'_>,
                commit: bool,
            ) -> Result<ToolActionOutcome, Self::Error> {
                self.selection
                    .finish_in_workspace(documents, self.document, commit)
                    .map(|changed| ToolActionOutcome::finished(commit, changed))
            }
        }
    };
}

impl_transform_tool!(GizmoDrag2D, GizmoSelection2D, GizmoHandle);
impl_transform_tool!(
    crate::viewport3d::GizmoDrag3d,
    crate::viewport3d::GizmoSelection3d,
    crate::viewport3d::GizmoHandle3d
);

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

    pub fn begin_stroke(&mut self, stroke: S) -> TerrainStroke<'_, G, S, P, E> {
        TerrainStroke {
            stack: self,
            stroke,
        }
    }

    pub fn apply_stroke(&mut self, stroke: S) -> Result<Option<&P>, E> {
        match self.begin_stroke(stroke).finish((), true)? {
            ToolActionOutcome::Committed => Ok(self.patches.last()),
            _ => Ok(None),
        }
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

/// A preview holds a complete candidate stroke. Replacing or discarding it never
/// mutates terrain or truncates redo history.
#[must_use = "finish the stroke to publish its patch"]
pub struct TerrainStroke<'a, G, S, P, E> {
    stack: &'a mut TerrainBrushUndoStack<G, S, P, E>,
    stroke: S,
}

impl<G, S, P, E> EditorTool for TerrainStroke<'_, G, S, P, E> {
    type Context<'a> = ();
    type Input = S;
    type Preview<'a>
        = &'a S
    where
        Self: 'a;
    type Error = E;

    fn preview(&self) -> &S {
        &self.stroke
    }

    fn update_preview(&mut self, (): (), stroke: S) -> Result<ToolActionOutcome, E> {
        self.stroke = stroke;
        Ok(ToolActionOutcome::PreviewChanged)
    }

    fn finish(self, (): (), commit: bool) -> Result<ToolActionOutcome, E> {
        if !commit {
            return Ok(ToolActionOutcome::Cancelled);
        }
        let stack = self.stack;
        let patch = (stack.apply)(&mut stack.grid, self.stroke)?;
        if (stack.is_empty)(&patch) {
            return Ok(ToolActionOutcome::Unchanged);
        }
        stack.patches.truncate(stack.cursor);
        stack.patches.push(patch);
        stack.cursor += 1;
        Ok(ToolActionOutcome::Committed)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replacing_and_cancelling_a_terrain_preview_preserves_redo() {
        let mut stack = TerrainBrushUndoStack::new(
            0,
            |grid: &mut i32, stroke: i32| {
                *grid += stroke;
                Ok::<_, ()>(stroke)
            },
            |grid, patch| {
                *grid -= *patch;
                Ok(())
            },
            |grid, patch| {
                *grid += *patch;
                Ok(())
            },
            |patch| *patch == 0,
        );
        assert_eq!(stack.apply_stroke(3).unwrap(), Some(&3));
        assert_eq!(stack.undo().unwrap(), Some(&3));
        let mut gesture = stack.begin_stroke(4);
        assert_eq!(
            gesture.update_preview((), 5).unwrap(),
            ToolActionOutcome::PreviewChanged
        );
        assert_eq!(*gesture.preview(), 5);
        assert_eq!(
            gesture.finish((), false).unwrap(),
            ToolActionOutcome::Cancelled
        );
        assert_eq!(*stack.grid(), 0);
        assert_eq!(stack.redo().unwrap(), Some(&3));
        assert_eq!(*stack.grid(), 3);
    }
}

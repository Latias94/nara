//! Self-contained unit/integration tests for `nara_editor_core::level_tools`.

use std::collections::{BTreeMap, BTreeSet};

use nara_animation::timeline::{AudioCueMarker, TimelineAsset, TimelineTarget, TimelineTrack};
use nara_core::EntityUuid;
use nara_editor_core::level_tools::{
    LevelKitUndoStack, SharedTimelinePreviewController, TerrainBrushUndoStack,
};

#[derive(Clone, Debug, PartialEq, Eq)]
struct StubKitInstance {
    id: EntityUuid,
    piece: String,
    overrides: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct StubKitLayout {
    allowed_pieces: BTreeSet<String>,
    instances: BTreeMap<EntityUuid, StubKitInstance>,
}

impl StubKitLayout {
    fn new(pieces: &[&str]) -> Self {
        Self {
            allowed_pieces: pieces.iter().map(|s| (*s).to_string()).collect(),
            instances: BTreeMap::new(),
        }
    }

    fn place(&mut self, instance: StubKitInstance) -> Result<EntityUuid, &'static str> {
        if !self.allowed_pieces.contains(&instance.piece) {
            return Err("unknown piece");
        }
        let id = instance.id;
        self.instances.insert(id, instance);
        Ok(id)
    }

    fn remove(&mut self, id: EntityUuid) -> Result<StubKitInstance, &'static str> {
        self.instances.remove(&id).ok_or("missing instance")
    }

    fn swap_piece(&mut self, id: EntityUuid, piece: &str) -> Result<String, &'static str> {
        if !self.allowed_pieces.contains(piece) {
            return Err("unknown piece");
        }
        let entry = self.instances.get_mut(&id).ok_or("missing instance")?;
        Ok(std::mem::replace(&mut entry.piece, piece.to_string()))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct StubTerrainPatch {
    dirty_tiles: BTreeSet<[u32; 2]>,
    deltas: Vec<(usize, i32, i32)>,
}

impl StubTerrainPatch {
    fn is_empty(&self) -> bool {
        self.deltas.is_empty()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct StubTerrainGrid {
    cells: Vec<i32>,
}

impl StubTerrainGrid {
    fn new(len: usize) -> Self {
        Self {
            cells: vec![0; len],
        }
    }

    fn apply_stroke(&mut self, edits: Vec<(usize, i32)>) -> Result<StubTerrainPatch, &'static str> {
        let mut dirty_tiles = BTreeSet::new();
        let mut deltas = Vec::new();
        for (idx, delta) in edits {
            let slot = self.cells.get_mut(idx).ok_or("out of bounds")?;
            let before = *slot;
            let after = before + delta;
            if after != before {
                *slot = after;
                dirty_tiles.insert([(idx / 4) as u32, 0]);
                deltas.push((idx, before, after));
            }
        }
        Ok(StubTerrainPatch {
            dirty_tiles,
            deltas,
        })
    }

    fn undo_patch(&mut self, patch: &StubTerrainPatch) -> Result<(), &'static str> {
        for &(idx, before, _) in &patch.deltas {
            *self.cells.get_mut(idx).ok_or("out of bounds")? = before;
        }
        Ok(())
    }

    fn redo_patch(&mut self, patch: &StubTerrainPatch) -> Result<(), &'static str> {
        for &(idx, _, after) in &patch.deltas {
            *self.cells.get_mut(idx).ok_or("out of bounds")? = after;
        }
        Ok(())
    }
}

fn uuid(n: u64) -> EntityUuid {
    format!("0193f601-0000-7000-8000-{n:012x}").parse().unwrap()
}

#[test]
fn place_swap_and_replay_preserve_identity_and_overrides() {
    let mut stack = LevelKitUndoStack::new(
        StubKitLayout::new(&["corridor", "narrow", "wide"]),
        StubKitLayout::place,
        StubKitLayout::remove,
        StubKitLayout::swap_piece,
    );
    let mut overrides = BTreeMap::new();
    overrides.insert("trim".into(), "brass".into());
    let middle = stack
        .place(StubKitInstance {
            id: uuid(2),
            piece: "corridor".into(),
            overrides: overrides.clone(),
        })
        .unwrap();
    let original = stack.layout().clone();

    stack.swap_piece(middle, "narrow").unwrap();
    let swapped = stack.layout().clone();
    assert_eq!(swapped.instances[&middle].piece, "narrow");
    assert_eq!(swapped.instances[&middle].overrides, overrides);

    assert!(stack.undo().unwrap());
    assert_eq!(stack.layout(), &original);
    assert!(stack.swap_piece(middle, "unknown").is_err());
    assert!(stack.redo().unwrap());
    assert_eq!(stack.layout(), &swapped);

    while stack.undo().unwrap() {}
    assert!(stack.layout().instances.is_empty());
    while stack.redo().unwrap() {}
    assert_eq!(stack.layout(), &swapped);

    stack.undo().unwrap();
    stack.swap_piece(middle, "wide").unwrap();
    assert!(!stack.redo().unwrap());
}

#[test]
fn patch_history_preserves_dirty_sets_and_empty_noop_redo() {
    let initial = StubTerrainGrid::new(12);
    let mut stack = TerrainBrushUndoStack::new(
        initial.clone(),
        StubTerrainGrid::apply_stroke,
        StubTerrainGrid::undo_patch,
        StubTerrainGrid::redo_patch,
        StubTerrainPatch::is_empty,
    );
    let raised = stack
        .apply_stroke(vec![(3, 2), (4, 2)])
        .unwrap()
        .unwrap()
        .dirty_tiles
        .clone();
    assert_eq!(raised.len(), 2);

    let second = stack
        .apply_stroke(vec![(8, -1)])
        .unwrap()
        .unwrap()
        .dirty_tiles
        .clone();
    assert_eq!(stack.undo().unwrap().unwrap().dirty_tiles, second);
    // Empty stroke must be a no-op and keep the redo stack intact.
    assert!(stack.apply_stroke(vec![(8, 0)]).unwrap().is_none());
    assert_eq!(stack.redo().unwrap().unwrap().dirty_tiles, second);
    assert_eq!(stack.undo().unwrap().unwrap().dirty_tiles, second);
    assert_eq!(stack.undo().unwrap().unwrap().dirty_tiles, raised);
    assert_eq!(stack.grid(), &initial);
    assert_eq!(stack.redo().unwrap().unwrap().dirty_tiles, raised);
    // Applying a new non-empty stroke truncates stale redo history.
    stack.apply_stroke(vec![(1, 5)]).unwrap();
    assert!(stack.redo().unwrap().is_none());
}

#[test]
fn transport_commands_do_not_backfill_muted_or_unfocused_cues() {
    let cue = AudioCueMarker {
        time_secs: 0.5,
        clip: "87ff874b-ee5c-4757-929b-fd069e1c62bf".parse().unwrap(),
        bus: "fx".into(),
        volume: 0.7,
        pitch: 1.0,
        target: TimelineTarget::SelfEntity,
    };
    let asset =
        TimelineAsset::new(1.0, vec![TimelineTrack::AudioCue { markers: vec![cue] }]).unwrap();
    let mut controller = SharedTimelinePreviewController::new(asset);
    controller.play();
    controller.set_window_focused(false);
    assert_eq!(controller.tick(1.0).time_secs, 0.0);
    controller.set_window_focused(true);
    assert!(controller.session().is_playing());
    controller.set_audio_muted(true);
    let muted = controller.tick(0.5);
    assert!(muted.audition_queue.is_empty());
    assert_eq!(muted.bus_levels["fx"], 0.7);
    controller.set_audio_muted(false);
    controller.pause();
    assert_eq!(controller.tick(0.25).time_secs, 0.5);
    assert!(controller.step_fixed(0.25).audition_queue.is_empty());
    assert!(controller.scrub(0.25).audition_queue.is_empty());
    assert_eq!(controller.step_fixed(0.25).audition_queue.len(), 1);
    controller.restart();
    assert_eq!(controller.tick(0.5).audition_queue.len(), 1);
}

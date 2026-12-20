//! Compile the two CPU-only world modules in this integration test. The editor has no
//! dependency on the world crate, whose default feature enables rendering.
#[path = "../../nara_world_3d/tests/level_tools/fixtures.rs"]
mod fixtures;
#[path = "../../nara_world_3d/src/modular_kit.rs"]
mod modular_kit;
#[path = "../../nara_world_3d/src/terrain_brush.rs"]
mod terrain_brush;
use fixtures::*;
use modular_kit::*;
use nara_animation::timeline::*;
use nara_editor_core::level_tools::*;
use terrain_brush::{TerrainBrushKind::*, *};

#[test]
fn place_swap_and_replay_preserve_identity_and_connections() {
    let mut stack = LevelKitUndoStack::new(
        layout(),
        ModularKitLayout::place,
        ModularKitLayout::remove,
        ModularKitLayout::swap_piece,
    );
    let root = stack.place(instance(1)).unwrap();
    let middle = stack.place(connected(stack.layout(), root, 2)).unwrap();
    stack.place(connected(stack.layout(), middle, 3)).unwrap();
    let original = stack.layout().clone();
    stack.swap_piece(middle, "narrow").unwrap();
    assert!(stack.layout().validate_kit_clearances(0.5, 1.8).is_err());
    let swapped = stack.layout().clone();
    assert_eq!(
        swapped.instances()[&middle].overrides,
        original.instances()[&middle].overrides
    );
    assert!(stack.undo().unwrap());
    assert_eq!(stack.layout(), &original);
    stack.layout().validate_kit_clearances(0.5, 1.8).unwrap();
    assert!(stack.swap_piece(middle, "unknown").is_err());
    assert!(stack.redo().unwrap());
    assert_eq!(stack.layout(), &swapped);
    while stack.undo().unwrap() {}
    assert!(stack.layout().instances().is_empty());
    while stack.redo().unwrap() {}
    assert_eq!(stack.layout(), &swapped);
    stack.undo().unwrap();
    stack.swap_piece(middle, "wide").unwrap();
    assert!(!stack.redo().unwrap());
}

#[test]
fn patch_history_preserves_dirty_sets_and_reopen_parity() {
    let initial = EditableTerrainGrid::new([5, 3], 8, 1.0, 99).unwrap();
    let mut stack = TerrainBrushUndoStack::new(
        initial.clone(),
        EditableTerrainGrid::apply_stroke,
        EditableTerrainGrid::undo_patch,
        EditableTerrainGrid::redo_patch,
        TerrainStrokePatch::is_empty,
    );
    let raised = stack.apply_stroke(stroke(Raise)).unwrap().unwrap();
    assert_eq!(raised.dirty.affected_tiles.len(), 2);
    assert_eq!(raised.sample_deltas().len(), 9);
    let raised = raised.dirty.clone();
    let erase = stack.apply_stroke(stroke(EraseFoliage)).unwrap().unwrap();
    assert!(!erase.foliage_deltas().is_empty());
    let erase = erase.dirty.clone();
    let bytes = stack.grid().to_bytes();
    assert_eq!(stack.undo().unwrap().unwrap().dirty, erase);
    assert!(stack.grid().deleted_foliage_ids().is_empty());
    assert!(
        stack
            .apply_stroke(stroke(RestoreFoliage))
            .unwrap()
            .is_none()
    );
    assert_eq!(stack.undo().unwrap().unwrap().dirty, raised);
    assert_eq!(stack.grid(), &initial);
    assert_eq!(stack.redo().unwrap().unwrap().dirty, raised);
    assert_eq!(stack.redo().unwrap().unwrap().dirty, erase);
    let mut reopened = EditableTerrainGrid::from_bytes(&bytes).unwrap();
    assert_eq!(&reopened, stack.grid());
    assert!(reopened.foliage().eq(stack.grid().foliage()));
    assert_eq!(
        reopened.tile_sample([0, 0], [8, 4]),
        reopened.tile_sample([1, 0], [0, 4])
    );
    assert_eq!(reopened.foliage_seed(), 99);
    reopened.reseed(23);
    assert_eq!(
        reopened.deleted_foliage_ids(),
        stack.grid().deleted_foliage_ids()
    );
    stack.undo().unwrap();
    for kind in [Flatten, Smooth, Lower, WeightLayer(1)] {
        stack.apply_stroke(stroke(kind)).unwrap();
    }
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

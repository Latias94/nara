use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use nara_sprite_anim::TextureRegion;
use nara_sprite_anim::{
    Clip, ClipError, Frame, PlaybackMode, SpriteAnimationAssetError, SpriteAnimationSet,
};
use thiserror::Error;

/// One frame's position in the forward traversal of the active clip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FlipbookFrameTiming {
    pub frame: usize,
    pub start_ms: u64,
    pub end_ms: u64,
}

#[derive(Debug, Error)]
pub enum FlipbookEditorError {
    #[error(transparent)]
    Asset(#[from] SpriteAnimationAssetError),
    #[error(transparent)]
    Clip(#[from] ClipError),
    #[error("clip '{0}' does not exist")]
    MissingClip(String),
    #[error("frame {frame} does not exist in clip '{clip}'")]
    MissingFrame { clip: String, frame: usize },
    #[error("frame order target {target} is outside clip '{clip}'")]
    InvalidFrameOrder { clip: String, target: usize },
    #[error("the flipbook path has no filename")]
    MissingFilename,
    #[error("asset changed on disk: {0}. Revert to reload it before saving")]
    ExternalModification(PathBuf),
    #[cfg(any(unix, windows))]
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[cfg(not(any(unix, windows)))]
    #[error("flipbook disk save is unavailable on this target")]
    DiskSaveUnavailable,
}

#[derive(Debug, Clone)]
struct FlipbookSnapshot {
    set: SpriteAnimationSet,
}

/// Headless authoring state for a `.flipbook.ron` document.
pub struct FlipbookEditorSession {
    path: PathBuf,
    #[cfg(any(unix, windows))]
    baseline: Option<crate::asset_baseline::AssetBaseline>,
    current: SpriteAnimationSet,
    saved: SpriteAnimationSet,
    selected_clip: Option<String>,
    history: Vec<FlipbookSnapshot>,
    cursor: usize,
}

/// An undoable edit accepted by [`FlipbookEditorSession`].
#[derive(Debug, Clone)]
pub enum FlipbookCommand {
    SelectClip(String),
    AddClip {
        name: String,
        mode: PlaybackMode,
    },
    RenameClip {
        from: String,
        to: String,
    },
    DeleteClip {
        name: String,
    },
    SetPlaybackMode {
        clip: String,
        mode: PlaybackMode,
    },
    SetFrameDurationMs {
        clip: String,
        frame: usize,
        duration_ms: u64,
    },
    ReorderFrame {
        clip: String,
        from_frame: usize,
        to_frame: usize,
    },
    DuplicateFrame {
        clip: String,
        frame: usize,
    },
    DeleteFrame {
        clip: String,
        frame: usize,
    },
    SetFrameEvent {
        clip: String,
        frame: usize,
        event: String,
    },
    MoveFrameEvent {
        clip: String,
        from_frame: usize,
        to_frame: usize,
    },
    ClearFrameEvent {
        clip: String,
        frame: usize,
    },
}

impl FlipbookEditorSession {
    #[must_use]
    pub fn new(path: impl Into<PathBuf>, set: SpriteAnimationSet) -> Self {
        let selected_clip = set.clips().next().map(|(name, _)| name.to_owned());
        Self {
            path: path.into(),
            #[cfg(any(unix, windows))]
            baseline: None,
            saved: set.clone(),
            current: set.clone(),
            selected_clip,
            history: vec![FlipbookSnapshot { set }],
            cursor: 0,
        }
    }

    #[cfg(any(unix, windows))]
    pub fn open(path: impl AsRef<Path>) -> Result<Self, FlipbookEditorError> {
        let path = path.as_ref();
        let (baseline, bytes) = crate::asset_baseline::AssetBaseline::read(
            path,
            nara_sprite_anim::MAX_SPRITE_ANIMATION_SOURCE_BYTES,
        )?;
        let text = std::str::from_utf8(&bytes)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        let mut session = Self::new(path, SpriteAnimationSet::from_ron(text)?);
        session.baseline = Some(baseline);
        Ok(session)
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    #[must_use]
    pub fn animation_set(&self) -> &SpriteAnimationSet {
        &self.current
    }

    #[must_use]
    pub fn selected_clip_name(&self) -> Option<&str> {
        self.selected_clip.as_deref()
    }

    #[must_use]
    pub fn selected_clip(&self) -> Option<&Clip> {
        self.selected_clip
            .as_deref()
            .and_then(|name| self.current.get(name))
    }

    #[must_use]
    pub fn clip_duration_ms(&self, clip: &str) -> Option<u64> {
        self.current
            .get(clip)
            .map(|value| value.duration().as_millis() as u64)
    }

    #[must_use]
    pub fn frame_timings(&self, clip: &str) -> Option<Vec<FlipbookFrameTiming>> {
        let clip = self.current.get(clip)?;
        let mut start = 0_u64;
        let mut result = Vec::with_capacity(clip.frames().len());
        for (frame, value) in clip.frames().iter().enumerate() {
            let end = start + value.duration().as_millis() as u64;
            result.push(FlipbookFrameTiming {
                frame,
                start_ms: start,
                end_ms: end,
            });
            start = end;
        }
        Some(result)
    }

    #[must_use]
    pub fn is_dirty(&self) -> bool {
        self.current != self.saved
    }

    #[must_use]
    pub fn can_undo(&self) -> bool {
        self.cursor > 0
    }

    #[must_use]
    pub fn can_redo(&self) -> bool {
        self.cursor + 1 < self.history.len()
    }

    pub fn apply(&mut self, command: FlipbookCommand) -> Result<bool, FlipbookEditorError> {
        if let FlipbookCommand::SelectClip(name) = &command {
            if self.current.get(name).is_none() {
                return Err(FlipbookEditorError::MissingClip(name.clone()));
            }
            let changed = self.selected_clip.as_deref() != Some(name.as_str());
            self.selected_clip = Some(name.clone());
            return Ok(changed);
        }
        let next = self.mutate(command)?;
        if next == self.current {
            return Ok(false);
        }
        self.current = next.clone();
        self.history.truncate(self.cursor + 1);
        self.history.push(FlipbookSnapshot { set: next });
        self.cursor += 1;
        self.retain_valid_selection();
        Ok(true)
    }

    pub fn undo(&mut self) -> bool {
        if !self.can_undo() {
            return false;
        }
        self.cursor -= 1;
        self.current = self.history[self.cursor].set.clone();
        self.retain_valid_selection();
        true
    }

    pub fn redo(&mut self) -> bool {
        if !self.can_redo() {
            return false;
        }
        self.cursor += 1;
        self.current = self.history[self.cursor].set.clone();
        self.retain_valid_selection();
        true
    }

    pub fn revert(&mut self) {
        let _ = self.try_revert();
    }

    /// Keep local edits intact if the latest disk version cannot be loaded.
    pub fn try_revert(&mut self) -> Result<(), FlipbookEditorError> {
        #[cfg(any(unix, windows))]
        if self.baseline.is_some() {
            *self = Self::open(&self.path)?;
            return Ok(());
        }
        self.current = self.saved.clone();
        self.history = vec![FlipbookSnapshot {
            set: self.current.clone(),
        }];
        self.cursor = 0;
        self.retain_valid_selection();
        Ok(())
    }

    #[cfg(any(unix, windows))]
    pub fn save(&mut self) -> Result<(), FlipbookEditorError> {
        let text = self.current.to_ron()?;
        let name = self
            .path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or(FlipbookEditorError::MissingFilename)?;
        crate::asset_baseline::AssetBaseline::publish(
            &mut self.baseline,
            &self.path,
            name,
            text.as_bytes(),
        )
        .map_err(|error| match error.kind() {
            std::io::ErrorKind::AlreadyExists | std::io::ErrorKind::NotFound => {
                FlipbookEditorError::ExternalModification(self.path.clone())
            }
            _ => FlipbookEditorError::Io(error),
        })?;
        self.saved = self.current.clone();
        Ok(())
    }

    #[cfg(not(any(unix, windows)))]
    pub fn save(&mut self) -> Result<(), FlipbookEditorError> {
        Err(FlipbookEditorError::DiskSaveUnavailable)
    }

    fn retain_valid_selection(&mut self) {
        if self
            .selected_clip
            .as_deref()
            .is_none_or(|name| self.current.get(name).is_none())
        {
            self.selected_clip = self.current.clips().next().map(|(name, _)| name.to_owned());
        }
    }

    fn mutate(&self, command: FlipbookCommand) -> Result<SpriteAnimationSet, FlipbookEditorError> {
        match command {
            FlipbookCommand::AddClip { name, mode } => {
                let frame = Frame::new(TextureRegion::FULL, Duration::from_millis(100))?;
                let mut clips: Vec<_> = self
                    .current
                    .clips()
                    .map(|(clip_name, clip)| (clip_name.to_owned(), clip.clone()))
                    .collect();
                clips.push((name, Clip::new(mode, [frame])?));
                Ok(SpriteAnimationSet::new(clips)?)
            }
            FlipbookCommand::RenameClip { from, to } => {
                let clip = self.clip(&from)?.clone();
                self.replace_clip_set(from, None, |clips| {
                    clips.push((to, clip));
                    Ok(())
                })
            }
            FlipbookCommand::DeleteClip { name } => self.replace_clip_set(name, None, |_| Ok(())),
            FlipbookCommand::SetPlaybackMode { clip, mode } => {
                let source = self.clip(&clip)?;
                let replacement = Clip::new(mode, source.frames().iter().cloned())?;
                self.replace_clip_set(clip, Some(replacement), |_| Ok(()))
            }
            FlipbookCommand::SetFrameDurationMs {
                clip,
                frame,
                duration_ms,
            } => self.edit_frame(&clip, frame, |value| {
                value
                    .clone()
                    .with_duration(Duration::from_millis(duration_ms))
            }),
            FlipbookCommand::ReorderFrame {
                clip,
                from_frame,
                to_frame,
            } => self.edit_frames(&clip, from_frame, to_frame, |frames| {
                let value = frames.remove(from_frame);
                frames.insert(to_frame, value);
                Ok(())
            }),
            FlipbookCommand::DuplicateFrame { clip, frame } => {
                self.edit_frames(&clip, frame, frame, |frames| {
                    let value = frames[frame].clone();
                    frames.insert(frame + 1, value);
                    Ok(())
                })
            }
            FlipbookCommand::DeleteFrame { clip, frame } => {
                self.edit_frames(&clip, frame, frame, |frames| {
                    frames.remove(frame);
                    Ok(())
                })
            }
            FlipbookCommand::SetFrameEvent { clip, frame, event } => {
                self.edit_frame(&clip, frame, |value| value.clone().with_event(event))
            }
            FlipbookCommand::MoveFrameEvent {
                clip,
                from_frame,
                to_frame,
            } => {
                let source = self.clip(&clip)?;
                if from_frame >= source.frames().len() {
                    return Err(self.missing_frame(&clip, from_frame));
                }
                if to_frame >= source.frames().len() {
                    return Err(FlipbookEditorError::InvalidFrameOrder {
                        clip: clip.clone(),
                        target: to_frame,
                    });
                }
                let event = source
                    .frames()
                    .get(from_frame)
                    .expect("frame index was checked above")
                    .event()
                    .map(str::to_owned);
                let Some(event) = event else {
                    return Ok(self.current.clone());
                };
                self.edit_frames(&clip, from_frame, to_frame, |frames| {
                    let source = frames[from_frame].clone();
                    frames[from_frame] = source.clear_event();
                    let target = frames[to_frame].clone();
                    frames[to_frame] = target.with_event(event)?;
                    Ok(())
                })
            }
            FlipbookCommand::ClearFrameEvent { clip, frame } => {
                self.edit_frame(&clip, frame, |value| Ok(value.clone().clear_event()))
            }
            FlipbookCommand::SelectClip(_) => unreachable!("selection is handled before mutation"),
        }
    }

    fn clip(&self, name: &str) -> Result<&Clip, FlipbookEditorError> {
        self.current
            .get(name)
            .ok_or_else(|| FlipbookEditorError::MissingClip(name.to_owned()))
    }

    fn missing_frame(&self, clip: &str, frame: usize) -> FlipbookEditorError {
        FlipbookEditorError::MissingFrame {
            clip: clip.to_owned(),
            frame,
        }
    }

    fn replace_clip_set(
        &self,
        removed: String,
        replacement: Option<Clip>,
        add: impl FnOnce(&mut Vec<(String, Clip)>) -> Result<(), FlipbookEditorError>,
    ) -> Result<SpriteAnimationSet, FlipbookEditorError> {
        self.clip(&removed)?;
        let mut clips: Vec<_> = self
            .current
            .clips()
            .filter(|(name, _)| *name != removed)
            .map(|(name, clip)| (name.to_owned(), clip.clone()))
            .collect();
        if let Some(replacement) = replacement {
            clips.push((removed, replacement));
        }
        add(&mut clips)?;
        Ok(SpriteAnimationSet::new(clips)?)
    }

    fn edit_frame(
        &self,
        clip: &str,
        frame: usize,
        edit: impl FnOnce(&Frame) -> Result<Frame, ClipError>,
    ) -> Result<SpriteAnimationSet, FlipbookEditorError> {
        self.edit_frames(clip, frame, frame, |frames| {
            frames[frame] = edit(&frames[frame])?;
            Ok(())
        })
    }

    fn edit_frames(
        &self,
        clip: &str,
        first: usize,
        target: usize,
        edit: impl FnOnce(&mut Vec<Frame>) -> Result<(), FlipbookEditorError>,
    ) -> Result<SpriteAnimationSet, FlipbookEditorError> {
        let source = self.clip(clip)?;
        if first >= source.frames().len() {
            return Err(self.missing_frame(clip, first));
        }
        if target >= source.frames().len() {
            return Err(FlipbookEditorError::InvalidFrameOrder {
                clip: clip.to_owned(),
                target,
            });
        }
        let mut frames = source.frames().to_vec();
        edit(&mut frames)?;
        let replacement = Clip::new(source.mode(), frames)?;
        self.replace_clip_set(clip.to_owned(), Some(replacement), |_| Ok(()))
    }
}

#[cfg(all(test, any(unix, windows)))]
#[test]
fn frame_commands_preserve_layout_through_history_and_disk() {
    use nara_sprite_anim::FrameLayout;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("walk.flipbook.ron");
    let frames = [1, 2].map(|x| {
        Frame::new(TextureRegion::FULL, Duration::from_millis(30))
            .unwrap()
            .with_layout(FrameLayout {
                source_size: [16, 20],
                sprite_source_offset: [x, 3],
                trimmed_size: [9, 12],
                pivot: Some([8., 15.]),
                sockets: [("hand".into(), [x as f32, 4.])].into(),
            })
            .unwrap()
    });
    let clip = Clip::new(PlaybackMode::Loop, frames.clone()).unwrap();
    let mut session = FlipbookEditorSession::new(
        &path,
        SpriteAnimationSet::new([("walk".into(), clip)]).unwrap(),
    );
    use FlipbookCommand::*;
    for command in [
        SetFrameDurationMs {
            clip: "walk".into(),
            frame: 0,
            duration_ms: 55,
        },
        SetFrameEvent {
            clip: "walk".into(),
            frame: 0,
            event: "step".into(),
        },
        MoveFrameEvent {
            clip: "walk".into(),
            from_frame: 0,
            to_frame: 1,
        },
        ClearFrameEvent {
            clip: "walk".into(),
            frame: 1,
        },
    ] {
        let before = session.animation_set().clone();
        assert!(session.apply(command).unwrap());
        let after = session.animation_set().clone();
        for (old, new) in frames.iter().zip(after.get("walk").unwrap().frames()) {
            assert!(std::sync::Arc::ptr_eq(
                old.layout().unwrap(),
                new.layout().unwrap()
            ));
        }
        assert!(session.undo());
        assert_eq!(session.animation_set(), &before);
        assert!(session.redo());
        assert_eq!(session.animation_set(), &after);
        session.save().unwrap();
        let loaded = FlipbookEditorSession::open(&path).unwrap();
        assert_eq!(loaded.animation_set(), &after);
        assert_eq!(
            SpriteAnimationSet::from_cooked(&loaded.animation_set().encode_cooked().unwrap())
                .unwrap(),
            after
        );
    }
}

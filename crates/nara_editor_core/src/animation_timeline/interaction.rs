use super::*;
use dopesheet::{FrameRate, TickReal, interaction::SelectionIntent};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FrameGrid {
    #[default]
    Free,
    Fps24,
    Fps30,
    Fps60,
}

impl FrameGrid {
    pub fn fps(self) -> Option<u32> {
        match self {
            Self::Free => None,
            Self::Fps24 => Some(24),
            Self::Fps30 => Some(30),
            Self::Fps60 => Some(60),
        }
    }

    pub fn snap(self, time: Duration) -> Result<Duration> {
        check_time(time)?;
        let Some(fps) = self.fps() else {
            return Ok(time);
        };
        let rate = FrameRate::try_new(fps, 1)?;
        let frame = rate.tick_to_frame_nearest(tick(time), FLICKS_PER_SECOND)?;
        let at = rate.frame_to_tick(frame, FLICKS_PER_SECOND)?;
        Ok(Duration::from_nanos(tick_to_ns(at)))
    }

    /// Step strictly from the cursor, with the exact clip boundary as the final stop.
    pub fn adjacent_frame(self, cursor: Duration, duration: Duration, forward: bool) -> Duration {
        let stride = FLICKS_PER_SECOND / i64::from(self.fps().unwrap_or(60));
        let current = tick(cursor.min(duration)).as_i64();
        let frame = if forward {
            current / stride + 1
        } else {
            (current - 1).max(0) / stride
        };
        let target = Tick::new(frame.saturating_mul(stride));
        if target >= tick(duration) {
            duration
        } else {
            Duration::from_nanos(tick_to_ns(target))
        }
    }

    fn step(self) -> i64 {
        FLICKS_PER_SECOND / i64::from(self.fps().unwrap_or(1000))
    }
}

/// A normalized viewport keeps the same framing when an edit extends the clip.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TimelineView(Viewport2D);

impl Default for TimelineView {
    fn default() -> Self {
        Self(Viewport2D {
            time_spanned: 1.,
            canvas_px: (640., 1.),
            ..Default::default()
        })
    }
}

impl TimelineView {
    pub fn width(self) -> f64 {
        f64::from(self.0.canvas_px.0)
    }

    pub fn x(self, fraction: f64) -> f64 {
        (fraction - self.0.time_min.to_f64()) * self.0.px_per_tick()
    }

    pub fn fraction(self, x: f64) -> f64 {
        (self.0.time_min.to_f64() + x / self.0.px_per_tick()).clamp(0., 1.)
    }

    pub fn zoom_at(&mut self, x: f32, factor: f64) -> Result<()> {
        let mut next = self.0;
        next.zoom_x_at(x.clamp(0., next.canvas_px.0), factor, 1. / 64., 1.)?;
        self.clamp_to_clip(next)
    }

    pub fn pan(&mut self, pixels: f32) -> Result<()> {
        let mut next = self.0;
        next.pan_x(pixels.clamp(-next.canvas_px.0, next.canvas_px.0))?;
        self.clamp_to_clip(next)
    }

    fn clamp_to_clip(&mut self, mut next: Viewport2D) -> Result<()> {
        let start = next.time_min.to_f64().clamp(0., 1. - next.time_spanned);
        next.time_min = TickReal::try_from_f64(start)?;
        self.0 = next;
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeySelectionEdit {
    Nudge { grid: FrameGrid, forward: bool },
    Duplicate(FrameGrid),
    Delete,
}

pub(super) struct SelectionPlan {
    pub(super) label: &'static str,
    pub(super) end: Duration,
    pub(super) focus: Option<Duration>,
    pub(super) copies: Vec<(usize, Tick)>,
}

impl AnimationTimelineSession {
    // A property diamond represents every synchronized channel. Only its first
    // channel needs a selection handle, even for a four-component property.
    fn handles(&self, index: usize) -> Result<(TrackId, &[KeyId])> {
        let binding = self.bindings.get(index).ok_or(Error::MissingTrack(index))?;
        let track = binding.tracks[0];
        let ids = match self.kind(track)? {
            TrackKind::Curve(curve) => curve.dense_to_key(),
            TrackKind::Discrete(discrete) => discrete.dense_to_key(),
            _ => return Err(Error::InvalidBinding),
        };
        Ok((track, ids))
    }

    pub fn selected_key_count(&self) -> usize {
        self.workspace.session().selection.keys.len()
    }

    pub fn key_selected(&self, index: usize, key: usize) -> bool {
        let Ok((track, ids)) = self.handles(index) else {
            return false;
        };
        ids.get(key).is_some_and(|&id| {
            self.workspace
                .session()
                .selection
                .keys
                .contains(&(track, id))
        })
    }

    pub fn clear_key_selection(&mut self) {
        self.workspace.session_mut().selection.clear();
    }

    /// Resolve a UI tick before changing the active track or the selection.
    pub fn select_key(&mut self, index: usize, tick_id: u64, toggle: bool) -> Result<()> {
        let keys = self.track(index)?.keyframes();
        let i = keys
            .binary_search_by_key(&tick_id, |key| tick(key.time).as_i64() as u64)
            .map_err(|_| Error::InvalidBinding)?;
        let time = keys[i].time;
        let (track, ids) = self.handles(index)?;
        let id = ids[i];
        if self.selected_track_index() != Some(index) {
            self.apply(AnimationTimelineCommand::SelectTrack(index))?;
        }
        let intent = if toggle {
            SelectionIntent::Toggle
        } else {
            SelectionIntent::Replace
        };
        self.workspace
            .session_mut()
            .selection
            .select_key(track, id, intent);
        self.seek(time);
        Ok(())
    }

    pub(super) fn select_copies(&mut self, copies: Vec<(usize, Tick)>) {
        self.clear_key_selection();
        for (index, at) in copies {
            let track = self.bindings[index].tracks[0];
            let Ok(TrackKind::Curve(curve)) = self.kind(track) else {
                continue;
            };
            if let Ok(i) = curve.times().binary_search(&at) {
                let id = curve.dense_to_key()[i];
                self.workspace.session_mut().selection.select_key(
                    track,
                    id,
                    SelectionIntent::Extend,
                );
            }
        }
    }

    pub(super) fn plan_selection(
        &self,
        edit: KeySelectionEdit,
        tracks: &mut [PropertyTrack],
        ops: &mut Vec<EditOp>,
    ) -> Result<SelectionPlan> {
        let selection = &self.workspace.session().selection;
        if selection.is_empty() {
            return Err(Error::EmptySelection);
        }
        let (label, delta) = match edit {
            KeySelectionEdit::Nudge { grid, forward } => (
                "Nudge keys",
                if forward { grid.step() } else { -grid.step() },
            ),
            KeySelectionEdit::Duplicate(grid) => ("Duplicate keys", grid.step()),
            KeySelectionEdit::Delete => ("Delete keys", 0),
        };
        let mut plan = SelectionPlan {
            label,
            end: Duration::ZERO,
            focus: None,
            copies: Vec::new(),
        };
        for (index, track) in tracks.iter_mut().enumerate() {
            let (lane, ids) = self.handles(index)?;
            if !selection.keys.iter().any(|&(track, _)| track == lane) {
                continue;
            }
            let mut keys = Vec::with_capacity(ids.len());
            let mut moved = Vec::new();
            for (&id, key) in ids.iter().zip(track.keyframes()) {
                if !selection.keys.contains(&(lane, id)) {
                    keys.push(key.clone());
                    continue;
                }
                if edit == KeySelectionEdit::Delete {
                    continue;
                }
                if editable_channels(&key.value) == 0 {
                    return Err(Error::InvalidChannels);
                }
                let old = tick(key.time);
                let target = old.as_i64().checked_add(delta).ok_or(Error::TimeOverflow)?;
                if target < 0 {
                    return Err(Error::TimeOverflow);
                }
                let at = Tick::new(target);
                let mut next = key.clone();
                next.time = Duration::from_nanos(tick_to_ns(at));
                plan.end = plan.end.max(next.time);
                if selection.primary_key() == Some((lane, id)) {
                    plan.focus = Some(next.time);
                }
                if matches!(edit, KeySelectionEdit::Duplicate(_)) {
                    // Imported Hermite derivatives are keyed by original ID.
                    if key.tangents.is_some() {
                        return Err(Error::FixedInterpolation);
                    }
                    keys.push(key.clone());
                    plan.copies.push((index, at));
                } else {
                    moved.push((old, at));
                }
                keys.push(next);
            }
            keys.sort_by_key(|key| key.time);
            if keys.windows(2).any(|w| tick(w[0].time) == tick(w[1].time)) {
                return Err(Error::TickCollision);
            }
            *track = self.plan_key_changes(index, keys, ops, &moved)?;
        }
        Ok(plan)
    }
}

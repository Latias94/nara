//! Validate the complete clip before deriving one history delta from the live lanes.
use super::*;
use AnimationTimelineCommand as Cmd;

enum KeyEdit {
    Set(KeyframeValue),
    Move(Duration),
    Cycle,
    Remove,
}

// A nudge applies one offset to sorted keys. Both columns stay ordered.
type Moves = Vec<(Tick, Tick)>;

#[derive(Default)]
pub(super) struct KeyEdits {
    pub(super) end: Duration,
    pub(super) focus: Option<Duration>,
    pub(super) copies: Vec<(usize, Tick)>,
    replacements: std::collections::BTreeMap<usize, PropertyTrack>,
    changes: Vec<(usize, Moves)>,
    fresh: Option<(usize, usize)>,
    updated: Option<(usize, usize)>,
}

impl KeyEdits {
    pub(super) fn replace(
        &mut self,
        index: usize,
        track: &PropertyTrack,
        mut keys: Vec<PropertyKeyframe>,
        moved: Vec<(Tick, Tick)>,
    ) -> Result<()> {
        if !moved.is_empty() || keys.len() > track.keyframes().len() {
            keys.sort_unstable_by_key(|key| key.time);
            check_ticks(&keys)?;
        }
        self.replacements.insert(index, replace_keys(track, keys)?);
        self.changes.push((index, moved));
        Ok(())
    }

    fn edit(
        &mut self,
        track: &PropertyTrack,
        i: usize,
        j: usize,
        edit: KeyEdit,
    ) -> Result<&'static str> {
        let mut keys = track.keyframes().to_vec();
        let key = keys.get_mut(j).ok_or(Error::MissingKey(j))?;
        let mut moved = Vec::new();
        let label = match edit {
            KeyEdit::Remove => {
                keys.remove(j);
                "Remove key"
            }
            KeyEdit::Cycle => {
                if key.tangents.is_some() || channels(&key.value) == 0 {
                    return Err(Error::FixedInterpolation);
                }
                key.easing = match key.easing {
                    Easing::Linear => Easing::QuadInOut,
                    Easing::QuadInOut => Easing::CubicIn,
                    Easing::CubicIn => Easing::Step,
                    _ => Easing::Linear,
                };
                "Cycle key easing"
            }
            KeyEdit::Move(time) => {
                if editable_channels(&key.value) == 0 {
                    return Err(Error::InvalidChannels);
                }
                check_time(time)?;
                self.focus = Some(time);
                let old = tick(key.time);
                if old == tick(time) {
                    return Ok("Move key");
                }
                moved.push((old, tick(time)));
                key.time = time;
                self.end = time;
                "Move key"
            }
            KeyEdit::Set(value) => {
                if editable_channels(&value) == 0
                    || std::mem::discriminant(&value) != std::mem::discriminant(&key.value)
                {
                    return Err(Error::InvalidChannels);
                }
                key.value = value;
                self.focus = Some(key.time);
                self.updated = Some((i, j));
                "Update key"
            }
        };
        self.replace(i, track, keys, moved)?;
        Ok(label)
    }

    fn insert(
        &mut self,
        track: &PropertyTrack,
        index: usize,
        time: Duration,
        scalar: Option<(f32, Easing)>,
    ) -> Result<&'static str> {
        let original = track.keyframes();
        if scalar.is_some() && !matches!(original[0].value, KeyframeValue::F32(_)) {
            return Err(Error::NotScalar);
        }
        check_time(time)?;
        if editable_channels(&original[0].value) == 0 {
            return Err(Error::InvalidChannels);
        }
        self.focus = Some(time);
        let mut keys = original.to_vec();
        let label = match keys.binary_search_by_key(&tick(time), |k| tick(k.time)) {
            Ok(i) => {
                let Some((value, easing)) = scalar else {
                    return Ok("Insert key");
                };
                keys[i].value = KeyframeValue::F32(value);
                keys[i].easing = easing;
                "Update key"
            }
            Err(i) => {
                let (value, easing) = match scalar {
                    Some((v, easing)) => (KeyframeValue::F32(v), easing),
                    None => {
                        self.fresh = Some((index, i));
                        (
                            track.sample(time).into_owned(),
                            keys[i.saturating_sub(1)].easing,
                        )
                    }
                };
                let mut key = PropertyKeyframe::new(time, value, easing);
                if keys[0].tangents.is_some() {
                    key = with_zero_tangents(key)?;
                }
                keys.insert(i, key);
                self.end = time;
                "Insert key"
            }
        };
        self.replace(index, track, keys, Vec::new())?;
        Ok(label)
    }
}

impl AnimationTimelineSession {
    /// Commit one edit or scrub the playhead without affecting content history.
    pub fn apply(&mut self, command: AnimationTimelineCommand) -> Result<bool> {
        let mut selected = self.selected;
        let mut plan = KeyEdits::default();
        let mut ops = Vec::new();
        let mut duration = self.current.duration();
        let mut mode = self.mode();
        let mut markers = std::borrow::Cow::Borrowed(self.current.markers());
        let label = match command {
            Cmd::SetPlayheadMs(ms) => return Ok(self.seek(Duration::from_millis(ms))),
            Cmd::SetPlayhead(time) => return Ok(self.seek(time)),
            Cmd::SelectTrack(i) => {
                self.track(i)?;
                selected = Some(i);
                "Select track"
            }
            Cmd::SetPlaybackMode(value) => {
                mode = value;
                "Change playback mode"
            }
            Cmd::SetDurationMs(ms) => {
                duration = Duration::from_millis(ms);
                "Change clip duration"
            }
            Cmd::EditSelection(edit) => self.plan_selection(edit, &mut plan)?,
            Cmd::InsertAt {
                track_index: i,
                time,
            } => plan.insert(self.track(i)?, i, time, None)?,
            Cmd::InsertSampledKey {
                track_index: i,
                time_ms,
            } => plan.insert(self.track(i)?, i, Duration::from_millis(time_ms), None)?,
            Cmd::UpsertScalarKey {
                track_index: i,
                time_ms,
                value,
                easing,
            } => plan.insert(
                self.track(i)?,
                i,
                Duration::from_millis(time_ms),
                Some((value, easing)),
            )?,
            Cmd::SetKeyValue {
                track_index: i,
                key_index: j,
                value,
            } => plan.edit(self.track(i)?, i, j, KeyEdit::Set(value))?,
            Cmd::SetKeyChannel {
                track_index: i,
                key_index: j,
                channel,
                value,
            } => {
                let track = self.track(i)?;
                let key = track.keyframes().get(j).ok_or(Error::MissingKey(j))?;
                let value = curves::with_channel(&key.value, channel, value)?;
                plan.edit(track, i, j, KeyEdit::Set(value))?
            }
            Cmd::MoveKey {
                track_index: i,
                key_index: j,
                time_ms,
            } => plan.edit(
                self.track(i)?,
                i,
                j,
                KeyEdit::Move(Duration::from_millis(time_ms)),
            )?,
            Cmd::MoveTo {
                track_index: i,
                key_index: j,
                time,
            } => plan.edit(self.track(i)?, i, j, KeyEdit::Move(time))?,
            Cmd::CycleKeyEasing {
                track_index: i,
                key_index: j,
            } => plan.edit(self.track(i)?, i, j, KeyEdit::Cycle)?,
            Cmd::RemoveKey {
                track_index: i,
                key_index: j,
            } => plan.edit(self.track(i)?, i, j, KeyEdit::Remove)?,
            Cmd::AddMarker { time_ms, name } => {
                let time = Duration::from_millis(time_ms);
                check_time(time)?;
                let value = PropertyMarker { time, name };
                ops.push(EditOp::AddMarker {
                    track: self.markers,
                    marker: marker(&value)?,
                });
                markers.to_mut().push(value);
                plan.end = time;
                "Add marker"
            }
            Cmd::RemoveMarker { index } => {
                let value = markers.get(index).ok_or(Error::MissingMarker(index))?;
                // Dopesheet orders simultaneous markers by ID, Nara by name.
                let found = self
                    .markers()?
                    .find(|m| m.payload.0 == value.time.as_nanos() as u64 && m.label == value.name)
                    .ok_or(Error::InvalidBinding)?;
                ops.push(EditOp::RemoveMarker {
                    track: self.markers,
                    id: found.id,
                });
                markers.to_mut().remove(index);
                "Remove marker"
            }
        };
        duration = duration.max(plan.end);
        check_time(duration)?;
        let next = if plan.changes.is_empty()
            && ops.is_empty()
            && duration == self.current.duration()
            && mode == self.mode()
        {
            self.current.clone()
        } else {
            let tracks = self
                .current
                .tracks()
                .iter()
                .enumerate()
                .map(|(i, original)| {
                    plan.replacements
                        .remove(&i)
                        .unwrap_or_else(|| original.clone())
                })
                .collect();
            PropertyAnimationClip::new(duration, mode, tracks, markers.into_owned())?
        };
        let playhead = plan.focus.unwrap_or(self.playhead);
        if next == self.current && selected == self.selected {
            return Ok(self.seek(playhead));
        }
        // A sampled key and its first value edit share one history step. Rebuild
        // the neighbouring handles against the previous head, after validation.
        let merge = plan.updated.is_some() && plan.updated == self.fresh_key;
        let selection = if merge {
            let addresses = self.selection_addresses()?;
            self.workspace.undo()?;
            Some(addresses)
        } else {
            None
        };
        let label = if merge { "Insert key" } else { label };
        if let Err(error) = self.commit(&next, selected, label, plan.changes, ops) {
            if let Some(addresses) = selection {
                self.workspace.redo()?;
                self.restore_selection(addresses);
            }
            return Err(error);
        }
        self.selected = selected;
        self.fresh_key = plan.fresh;
        self.dirty = next != self.saved;
        self.current = next;
        self.seek(playhead);
        if let Some(addresses) = selection {
            self.restore_selection(addresses);
        } else if !plan.copies.is_empty() {
            self.restore_selection(plan.copies);
        }
        Ok(true)
    }

    fn commit(
        &mut self,
        next: &PropertyAnimationClip,
        selected: Option<usize>,
        label: &str,
        changes: Vec<(usize, Moves)>,
        mut ops: Vec<EditOp>,
    ) -> Result<()> {
        for (index, moved) in changes {
            self.diff_keys(index, next.tracks()[index].keyframes(), &mut ops, &moved)?;
        }
        self.diff_discrete(self.settings, &setting_values(next, selected), &mut ops)?;
        let delta = EditDelta::new(self.workspace.doc(), ops);
        self.workspace.apply_edit(&delta, label)?;
        Ok(())
    }
}

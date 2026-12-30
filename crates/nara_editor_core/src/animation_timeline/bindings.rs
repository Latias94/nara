//! Translate between the clip and its synchronized Dopesheet lanes.
use super::*;
use std::collections::HashMap;

// Original IDs retain imported derivatives. A hidden discrete lane stores only
// sub-tick exceptions, in the same transaction as the synchronized curves.
pub(super) struct Binding {
    pub(super) tracks: Vec<TrackId>,
    original_ids: HashMap<KeyId, usize>,
    exact_times: Option<TrackId>,
}

impl Binding {
    pub(super) fn build(doc: &mut TimelineDoc, source: &PropertyTrack) -> Result<Self> {
        let keys = source.keyframes();
        check_ticks(keys)?;
        let mut tracks = Vec::new();
        let mut original_ids = HashMap::new();
        let preserve_ids =
            keys[0].tangents.is_some() || matches!(keys[0].value, KeyframeValue::Quat(_));
        for channel in 0..channels(&keys[0].value) {
            let mut curve = CurveTrack::default();
            for index in 0..keys.len() {
                let id = curve.insert_key(curve_key(keys, index, channel))?;
                if preserve_ids && channel == 0 {
                    original_ids.insert(id, index);
                }
            }
            tracks.push(doc.add_track(None, TrackKind::Curve(curve))?);
        }
        if tracks.is_empty() {
            let mut discrete = DiscreteTrack::default();
            for (index, key) in keys.iter().enumerate() {
                discrete.insert_key(tick(key.time), PayloadId(index as u64))?;
            }
            tracks.push(doc.add_track(None, TrackKind::Discrete(discrete))?);
        }
        let exact_times = if editable_channels(&keys[0].value) > 0 {
            let mut lane = DiscreteTrack::default();
            for (at, payload) in sub_tick_times(keys) {
                lane.insert_key(at, payload)?;
            }
            Some(hidden_lane(doc, lane)?)
        } else {
            None
        };
        Ok(Self {
            tracks,
            original_ids,
            exact_times,
        })
    }
}

pub(super) fn hidden_lane(doc: &mut TimelineDoc, lane: DiscreteTrack) -> Result<TrackId> {
    let id = doc.add_track(None, TrackKind::Discrete(lane))?;
    doc.set_track_properties(
        id,
        TrackProperties {
            flags: TrackFlags::HIDDEN,
            ..Default::default()
        },
    )?;
    Ok(id)
}

fn sub_tick_times(keys: &[PropertyKeyframe]) -> impl Iterator<Item = (Tick, PayloadId)> + '_ {
    keys.iter().filter_map(|key| {
        let at = tick(key.time);
        let ns = key.time.as_nanos() as u64;
        (tick_to_ns(at) != ns).then_some((at, PayloadId(ns)))
    })
}

impl AnimationTimelineSession {
    pub(super) fn kind(&self, track: TrackId) -> Result<&TrackKind> {
        Ok(self
            .workspace
            .doc()
            .track(track)
            .ok_or(Error::InvalidBinding)?
            .kind())
    }

    pub(super) fn settings(&self) -> Result<&DiscreteTrack> {
        self.discrete_lane(self.settings)
    }

    fn discrete_lane(&self, id: TrackId) -> Result<&DiscreteTrack> {
        match self.kind(id)? {
            TrackKind::Discrete(settings) => Ok(settings),
            _ => Err(Error::InvalidBinding),
        }
    }

    pub(super) fn markers(&self) -> Result<impl Iterator<Item = &Marker>> {
        let TrackKind::Marker(track) = self.kind(self.markers)? else {
            return Err(Error::InvalidBinding);
        };
        Ok(track
            .markers()
            .iter()
            .filter_map(|&id| self.workspace.doc().marker(id)))
    }

    /// Recombine synchronized channel tracks and keep original sub-tick timestamps.
    pub fn to_clip(&self) -> Result<PropertyAnimationClip> {
        let settings = self.settings()?.payloads();
        let duration = Duration::from_nanos(settings[0].0);
        let mode = match settings[1].0 {
            0 => PropertyPlaybackMode::Once,
            1 => PropertyPlaybackMode::Loop,
            2 => PropertyPlaybackMode::PingPong,
            _ => return Err(Error::InvalidBinding),
        };
        let mut tracks = Vec::with_capacity(self.bindings.len());
        for (binding, template) in self.bindings.iter().zip(self.source.tracks()) {
            let original = template.keyframes();
            let keys = match self.kind(binding.tracks[0])? {
                TrackKind::Discrete(track) => track
                    .payloads()
                    .iter()
                    .map(|p| {
                        original
                            .get(p.0 as usize)
                            .cloned()
                            .ok_or(Error::InvalidBinding)
                    })
                    .collect::<Result<Vec<_>>>()?,
                TrackKind::Curve(curve) => self.read_curve(binding, curve, original)?,
                _ => return Err(Error::InvalidBinding),
            };
            tracks.push(replace_keys(template, keys)?);
        }
        let markers = self
            .markers()?
            .map(|m| PropertyMarker {
                time: Duration::from_nanos(m.payload.0),
                name: m.label.clone(),
            })
            .collect();
        Ok(PropertyAnimationClip::new(duration, mode, tracks, markers)?)
    }

    fn read_curve(
        &self,
        binding: &Binding,
        curve: &CurveTrack,
        original: &[PropertyKeyframe],
    ) -> Result<Vec<PropertyKeyframe>> {
        let lanes = binding
            .tracks
            .iter()
            .map(|&id| match self.kind(id)? {
                TrackKind::Curve(lane) if lane.times() == curve.times() => Ok(lane.values()),
                _ => Err(Error::InvalidBinding),
            })
            .collect::<Result<Vec<_>>>()?;
        let exact = binding
            .exact_times
            .map(|id| self.discrete_lane(id))
            .transpose()?;
        let mut keys = Vec::with_capacity(curve.times().len());
        for (i, &time) in curve.times().iter().enumerate() {
            let id = curve.dense_to_key()[i];
            let source = binding.original_ids.get(&id).map(|&j| &original[j]);
            let mut key = if let Some(lane) = exact {
                let mut values = [0.; 4];
                for (slot, channel) in values.iter_mut().zip(&lanes) {
                    *slot = channel[i] as f32;
                }
                let value = key_from_channels(&original[0].value, &values[..lanes.len()])?;
                let ns = lane
                    .times()
                    .binary_search(&time)
                    .map_or_else(|_| tick_to_ns(time), |j| lane.payloads()[j].0);
                let mut key =
                    PropertyKeyframe::new(Duration::from_nanos(ns), value, Easing::Linear);
                if let Some(imported) = source {
                    key.tangents.clone_from(&imported.tangents);
                } else if original[0].tangents.is_some() {
                    key = with_zero_tangents(key)?;
                }
                key
            } else {
                // Quaternion channels are read-only. Preserve the exact unit rotation.
                source.ok_or(Error::InvalidBinding)?.clone()
            };
            if key.tangents.is_none() {
                key.easing = easing(curve.tangents()[i].interpolation)?;
            }
            keys.push(key);
        }
        Ok(keys)
    }

    pub(super) fn diff_discrete(
        &self,
        track: TrackId,
        exact: &[(Tick, PayloadId)],
        ops: &mut Vec<EditOp>,
    ) -> Result<()> {
        let lane = self.discrete_lane(track)?;
        for (i, &at) in lane.times().iter().enumerate() {
            if exact.binary_search_by_key(&at, |&(time, _)| time).is_err() {
                ops.push(EditOp::RemoveDiscreteKey {
                    track,
                    id: lane.dense_to_key()[i],
                });
            }
        }
        for &(tick, payload) in exact {
            match lane.times().binary_search(&tick) {
                Ok(i) if lane.payloads()[i] == payload => {}
                Ok(i) => ops.push(EditOp::UpdateDiscreteKey {
                    track,
                    id: lane.dense_to_key()[i],
                    tick,
                    payload,
                }),
                Err(_) => ops.push(EditOp::InsertDiscreteKey {
                    track,
                    tick,
                    payload,
                }),
            }
        }
        Ok(())
    }

    // Diff by tick so existing handles survive updates. Neighbouring Bezier
    // handles can also change when a key is inserted, removed or re-eased.
    pub(super) fn diff_keys(
        &self,
        index: usize,
        keys: &[PropertyKeyframe],
        ops: &mut Vec<EditOp>,
        moved: &[(Tick, Tick)],
    ) -> Result<()> {
        if let Some(track) = self.bindings[index].exact_times {
            let exact: Vec<_> = sub_tick_times(keys).collect();
            self.diff_discrete(track, &exact, ops)?;
        }
        for (channel, &track) in self.bindings[index].tracks.iter().enumerate() {
            match self.kind(track)? {
                TrackKind::Curve(curve) => {
                    for (i, &time) in curve.times().iter().enumerate() {
                        if moved.binary_search_by_key(&time, |&(old, _)| old).is_err()
                            && keys.binary_search_by_key(&time, |k| tick(k.time)).is_err()
                        {
                            ops.push(EditOp::RemoveCurveKey {
                                track,
                                id: curve.dense_to_key()[i],
                            });
                        }
                    }
                    // Vacate occupied destinations first when nudging adjacent keys.
                    let backward = moved.first().is_some_and(|(old, new)| old < new);
                    for offset in 0..keys.len() {
                        let i = if backward {
                            keys.len() - 1 - offset
                        } else {
                            offset
                        };
                        let key = curve_key(keys, i, channel);
                        let from = moved
                            .binary_search_by_key(&key.tick, |&(_, new)| new)
                            .map_or(key.tick, |j| moved[j].0);
                        if let Ok(j) = curve.times().binary_search(&from) {
                            let id = curve.dense_to_key()[j];
                            if curve.key(id) != Some(key) {
                                ops.push(EditOp::UpdateCurveKey { track, id, key });
                            }
                        } else {
                            ops.push(EditOp::InsertCurveKey { track, key });
                        }
                    }
                }
                TrackKind::Discrete(discrete) => {
                    for (i, &time) in discrete.times().iter().enumerate() {
                        if keys.binary_search_by_key(&time, |k| tick(k.time)).is_err() {
                            ops.push(EditOp::RemoveDiscreteKey {
                                track,
                                id: discrete.dense_to_key()[i],
                            });
                        }
                    }
                }
                _ => return Err(Error::InvalidBinding),
            }
        }
        Ok(())
    }
}

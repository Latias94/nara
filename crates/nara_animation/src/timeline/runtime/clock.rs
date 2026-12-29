use crate::timeline::{ActivationInterval, MAX_TIMELINE_KEYS, TimelineTrack};

use super::{TimelineLoopMode, TimelinePlaybackError};

// A single update can cross many repeats. Reject unbounded work before posing or publishing.
const MAX_CROSSINGS_PER_STEP: usize = 4 * MAX_TIMELINE_KEYS;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum CrossingKind {
    Marker(usize),
    Activation(bool),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Crossing {
    pub time: f64,
    pub track: usize,
    pub kind: CrossingKind,
    pub marker_index: u32,
}

#[derive(Debug, PartialEq)]
pub(in crate::timeline) struct EventIndex(Vec<Crossing>);

impl EventIndex {
    pub(in crate::timeline) fn new(tracks: &[TimelineTrack]) -> Self {
        let mut points = Vec::new();
        for (track, data) in tracks.iter().enumerate() {
            let mut marker = |time, index| {
                points.push(Crossing {
                    time: f64::from(time),
                    track,
                    kind: CrossingKind::Marker(index),
                    marker_index: index as u32,
                })
            };
            match data {
                TimelineTrack::Signal { markers, .. } => {
                    for (index, cue) in markers.iter().enumerate() {
                        marker(cue.time_secs, index);
                    }
                }
                TimelineTrack::AudioCue { markers } => {
                    for (index, cue) in markers.iter().enumerate() {
                        marker(cue.time_secs, index);
                    }
                }
                TimelineTrack::CameraCut { markers } => {
                    for (index, cue) in markers.iter().enumerate() {
                        marker(cue.time_secs, index);
                    }
                }
                TimelineTrack::Activation { intervals, .. } => {
                    for (index, interval) in intervals.iter().enumerate() {
                        if index == 0 || intervals[index - 1].end_secs != interval.start_secs {
                            points.push(Crossing {
                                time: f64::from(interval.start_secs),
                                track,
                                marker_index: 2 * index as u32,
                                kind: CrossingKind::Activation(true),
                            });
                        }
                        if intervals
                            .get(index + 1)
                            .is_none_or(|next| next.start_secs != interval.end_secs)
                        {
                            points.push(Crossing {
                                time: f64::from(interval.end_secs),
                                track,
                                marker_index: 2 * index as u32 + 1,
                                kind: CrossingKind::Activation(false),
                            });
                        }
                    }
                }
                TimelineTrack::Property { .. } => {}
            }
        }
        // Preserve track and record order for coincident events, including reverse playback.
        points.sort_by(|a, b| {
            a.time
                .partial_cmp(&b.time)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        Self(points)
    }

    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    pub(super) fn at<T: PartialOrd>(&self, time: T, key: impl Fn(f64) -> T) -> &[Crossing] {
        let start = self.0.partition_point(|point| key(point.time) < time);
        let end = self.0.partition_point(|point| key(point.time) <= time);
        &self.0[start..end]
    }
}

pub(super) fn active_at(intervals: &[ActivationInterval], time: f64) -> bool {
    let end = intervals.partition_point(|interval| f64::from(interval.start_secs) <= time);
    end != 0 && time < f64::from(intervals[end - 1].end_secs)
}

#[derive(Clone, Copy, PartialEq)]
pub(super) struct Cursor {
    pub time: f64,
    pub(super) ping_forward: bool,
    // Retain sub-ULP movement between clock updates without rounding authored time boundaries.
    pub(super) correction: f64,
}

impl Cursor {
    pub(super) const fn new(time: f64) -> Self {
        Self {
            time,
            ping_forward: true,
            correction: 0.0,
        }
    }

    pub(super) fn seek(&mut self, time: f64) {
        self.time = time;
        self.correction = 0.0;
    }
}

pub(super) struct ClockStep {
    pub cursor: Cursor,
    pub fixed: Option<super::FixedTimelineCursor>,
    pub crossings: Vec<Crossing>,
    pub finished: bool,
}

impl ClockStep {
    pub(super) const fn new(cursor: Cursor) -> Self {
        Self {
            cursor,
            fixed: None,
            crossings: Vec::new(),
            finished: false,
        }
    }

    pub(super) fn initial_markers(
        &mut self,
        index: &EventIndex,
    ) -> Result<(), TimelinePlaybackError> {
        self.extend(
            index
                .at(self.cursor.time, |t| t)
                .iter()
                .copied()
                .filter(is_marker),
        )
    }

    pub(super) fn seek(
        &mut self,
        index: &EventIndex,
        time: f64,
        fire_events: bool,
    ) -> Result<(), TimelinePlaybackError> {
        if fire_events {
            self.cross(index, self.cursor.time, time)?;
        }
        self.cursor.seek(time);
        Ok(())
    }

    pub(super) fn advance(
        &mut self,
        index: &EventIndex,
        duration: f64,
        mode: TimelineLoopMode,
        delta: f64,
    ) -> Result<(), TimelinePlaybackError> {
        if duration == 0.0 {
            self.finished = true;
            return Ok(());
        }
        if delta == 0.0 {
            return Ok(());
        }
        let mut forward = delta > 0.0;
        if mode == TimelineLoopMode::PingPong {
            forward = forward == self.cursor.ping_forward;
        }
        let mut distance = delta.abs();
        if mode != TimelineLoopMode::Once && index.0.is_empty() {
            let period = if mode == TimelineLoopMode::Loop {
                duration
            } else {
                2.0 * duration
            };
            let remainder = distance % period;
            distance = if remainder == 0.0 && mode == TimelineLoopMode::Loop {
                duration
            } else {
                remainder
            };
        }

        loop {
            let from = self.cursor.time;
            let boundary = if forward { duration } else { 0.0 };
            let signed_distance = if forward { distance } else { -distance };
            let adjusted = signed_distance - self.cursor.correction;
            let next = from + adjusted;
            if (forward && next < boundary) || (!forward && next > boundary) {
                self.cross(index, from, next)?;
                self.cursor.correction = (next - from) - adjusted;
                self.cursor.time = next;
                return Ok(());
            }

            self.cross(index, from, boundary)?;
            self.cursor.seek(boundary);
            if mode == TimelineLoopMode::Once {
                self.finished = true;
                return Ok(());
            }

            let consumed = (boundary - from).abs();
            let remainder = (adjusted.abs() - consumed).max(0.0);
            if consumed != 0.0 && remainder == distance && remainder > 0.0 {
                return Err(TimelinePlaybackError::CrossingLimit);
            }
            distance = remainder;
            match mode {
                TimelineLoopMode::Loop => {
                    self.cursor.time = if forward { 0.0 } else { duration };
                    self.wrap(index, forward, duration)?;
                }
                TimelineLoopMode::PingPong => {
                    self.cursor.ping_forward = !self.cursor.ping_forward;
                    forward = !forward;
                }
                TimelineLoopMode::Once => unreachable!("once playback already completed"),
            }
            if distance == 0.0 {
                return Ok(());
            }
        }
    }

    pub(super) fn extend(
        &mut self,
        points: impl IntoIterator<Item = Crossing>,
    ) -> Result<(), TimelinePlaybackError> {
        for point in points {
            if self.crossings.len() == MAX_CROSSINGS_PER_STEP {
                return Err(TimelinePlaybackError::CrossingLimit);
            }
            self.crossings.push(point);
        }
        Ok(())
    }

    fn cross(
        &mut self,
        index: &EventIndex,
        from: f64,
        to: f64,
    ) -> Result<(), TimelinePlaybackError> {
        self.cross_by(index, from, to, |t| t)
    }

    pub(super) fn cross_by<T: PartialOrd>(
        &mut self,
        index: &EventIndex,
        from: T,
        to: T,
        key: impl Fn(f64) -> T,
    ) -> Result<(), TimelinePlaybackError> {
        let points = &index.0;
        if from < to {
            let start = points.partition_point(|point| key(point.time) <= from);
            let end = points.partition_point(|point| key(point.time) <= to);
            self.extend(points[start..end].iter().copied())?;
        } else if to < from {
            let start = points.partition_point(|point| key(point.time) < to);
            let end = points.partition_point(|point| key(point.time) <= from);
            for group in points[start..end]
                .chunk_by(|a, b| key(a.time) == key(b.time))
                .rev()
            {
                // Markers fire on arrival. Activation changes when leaving the inclusive side.
                self.extend(group.iter().filter_map(|&point| match point.kind {
                    CrossingKind::Marker(_) if key(point.time) < from => Some(point),
                    CrossingKind::Activation(active) if key(point.time) > to => Some(Crossing {
                        kind: CrossingKind::Activation(!active),
                        ..point
                    }),
                    _ => None,
                }))?;
            }
        }
        Ok(())
    }

    fn wrap(
        &mut self,
        index: &EventIndex,
        forward: bool,
        duration: f64,
    ) -> Result<(), TimelinePlaybackError> {
        self.wrap_by(index, forward, duration, |t| t)
    }

    pub(super) fn wrap_by<T: PartialOrd>(
        &mut self,
        index: &EventIndex,
        forward: bool,
        duration: f64,
        key: impl Fn(f64) -> T,
    ) -> Result<(), TimelinePlaybackError> {
        if forward {
            self.extend(index.at(key(0.0), &key).iter().copied())
        } else {
            self.extend(
                index
                    .at(key(0.0), &key)
                    .iter()
                    .filter_map(|point| match point.kind {
                        CrossingKind::Activation(true) => Some(Crossing {
                            time: duration,
                            kind: CrossingKind::Activation(false),
                            ..*point
                        }),
                        _ => None,
                    }),
            )?;
            self.extend(
                index
                    .at(key(duration), &key)
                    .iter()
                    .copied()
                    .filter(is_marker),
            )
        }
    }
}

pub(super) fn is_marker(point: &Crossing) -> bool {
    matches!(point.kind, CrossingKind::Marker(_))
}

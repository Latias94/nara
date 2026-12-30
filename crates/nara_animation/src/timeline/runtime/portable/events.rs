//! Marker payloads come from the verified immutable asset. Keep the actual resolved
//! targets and occurrence order, even if bindings or playback changed after commit.
use super::*;

pub(super) struct Event {
    pub id: TimelineOccurrence,
    pub player: Key,
    pub timeline: AssetId,
    pub kind: Kind,
}

pub(super) enum Kind {
    Signal,
    Audio(Option<Key>),
    Camera(Option<Key>),
    Activation(Key, f64, bool),
    Finished(f64),
}

impl Event {
    pub(super) fn capture(
        id: TimelineOccurrence,
        event: &TimelineOutput,
        key: &mut impl FnMut(Entity) -> Result<Key>,
        asset: &mut impl FnMut(Timeline) -> Result<AssetId>,
    ) -> Result<Self> {
        let (player, timeline, kind) = match event {
            TimelineOutput::Signal(e) => (e.entity, e.timeline, Kind::Signal),
            TimelineOutput::AudioCue(e) => (
                e.entity,
                e.timeline,
                Kind::Audio(e.target.map(&mut *key).transpose()?),
            ),
            TimelineOutput::CameraCut(e) => (
                e.entity,
                e.timeline,
                Kind::Camera(e.camera.map(&mut *key).transpose()?),
            ),
            TimelineOutput::Activation(e) => (
                e.entity,
                e.timeline,
                Kind::Activation(key(e.target)?, e.time_secs, e.active),
            ),
            TimelineOutput::Finished(e) => (e.entity, e.timeline, Kind::Finished(e.time_secs)),
        };
        Ok(Self {
            id,
            player: key(player)?,
            timeline: asset(timeline)?,
            kind,
        })
    }

    pub(super) fn restore(
        &self,
        world: &World,
        timeline: Timeline,
        resolve: &mut impl FnMut(Key) -> Result<Entity>,
        budget: &mut usize,
    ) -> Result<TimelineOutput> {
        let entity = resolve(self.player)?;
        if source(world, entity)? != self.id.source {
            return Err(Error::Entity);
        }
        let asset = assets(world).get(timeline).ok_or(Error::Asset)?;
        let track = self.id.track_index as usize;
        let index = self.id.marker_index as usize;
        let data = asset.tracks().get(track);
        let mut charge = |bytes| -> Result<()> {
            *budget = budget.checked_sub(bytes).ok_or(Error::Invalid)?;
            Ok(())
        };
        let marker_cost = || {
            data.ok_or(Error::Invalid)
                .map(|t| t.marker_message_bytes(index))
        };
        Ok(match (&self.kind, data) {
            (Kind::Signal, Some(TimelineTrack::Signal { name, markers })) => {
                let marker = markers.get(index).ok_or(Error::Invalid)?;
                charge(marker_cost()?)?;
                TimelineOutput::Signal(TimelineSignalEvent {
                    entity,
                    timeline,
                    track: name.clone(),
                    marker: marker.clone(),
                })
            }
            (Kind::Audio(target), Some(TimelineTrack::AudioCue { markers })) => {
                let marker = markers.get(index).ok_or(Error::Invalid)?;
                charge(marker_cost()?)?;
                TimelineOutput::AudioCue(TimelineAudioCueEvent {
                    entity,
                    timeline,
                    target: target.map(resolve).transpose()?,
                    marker: marker.clone(),
                })
            }
            (Kind::Camera(camera), Some(TimelineTrack::CameraCut { markers })) => {
                let marker = markers.get(index).ok_or(Error::Invalid)?;
                charge(marker_cost()?)?;
                TimelineOutput::CameraCut(TimelineCameraCutEvent {
                    entity,
                    timeline,
                    camera: camera.map(resolve).transpose()?,
                    marker: marker.clone(),
                    clock: SimClock::Fixed,
                })
            }
            (
                &Kind::Activation(target, time_secs, active),
                Some(TimelineTrack::Activation { intervals, .. }),
            ) => {
                if self.id.marker_index != u32::MAX && index / 2 >= intervals.len() {
                    return Err(Error::Invalid);
                }
                charge(ACTIVATION_BYTES)?;
                TimelineOutput::Activation(TimelineActivationEvent {
                    entity,
                    timeline,
                    target: resolve(target)?,
                    time_secs,
                    active,
                    track,
                })
            }
            (&Kind::Finished(time_secs), None) if self.id.track_index == u32::MAX => {
                charge(FINISHED_BYTES)?;
                TimelineOutput::Finished(TimelineFinished {
                    entity,
                    timeline,
                    time_secs,
                })
            }
            _ => return Err(Error::Invalid),
        })
    }
}

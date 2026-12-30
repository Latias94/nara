use super::*;

impl PendingStep {
    pub(super) fn apply(
        self,
        world: &mut World,
        activations: &mut Activations,
        current: &mut BTreeSet<Entity>,
    ) {
        let mut desired = BTreeMap::new();
        let time = self.step.cursor.time;
        for (track, data) in self.asset.tracks().iter().enumerate() {
            if let TimelineTrack::Activation {
                target,
                intervals,
                restore_on_stop,
            } = data
                && let Some(target) = resolve_target(world, self.entity, target)
            {
                if let Some(start) = self.initial_activation {
                    let (start, active) = match start {
                        InitialActivation::Fixed(cursor) => (
                            Duration::from_nanos(cursor.nanos).as_secs_f64(),
                            cursor.active(intervals),
                        ),
                        InitialActivation::Frame(time) => (time, active_at(intervals, time)),
                    };
                    if active == world.get::<Disabled>(target).is_some() {
                        self.emit_activation(world, track, u32::MAX, target, start, active);
                    }
                }
                desired.insert(
                    target,
                    Activation {
                        active: self
                            .step
                            .fixed
                            .map_or_else(|| active_at(intervals, time), |c| c.active(intervals)),
                        restore: *restore_on_stop,
                    },
                );
            }
        }
        activations.apply(world, self.entity, current, desired);
        for &crossing in &self.step.crossings {
            self.emit_crossing(world, crossing);
        }
        if self.step.finished {
            self.emit(
                world,
                u32::MAX,
                0,
                TimelineOutput::Finished(TimelineFinished {
                    entity: self.entity,
                    timeline: self.controls.timeline,
                    time_secs: time,
                }),
            );
        }
    }

    fn emit_activation(
        &self,
        world: &mut World,
        track: usize,
        marker_index: u32,
        target: Entity,
        time_secs: f64,
        active: bool,
    ) {
        self.emit(
            world,
            track as u32,
            marker_index,
            TimelineOutput::Activation(TimelineActivationEvent {
                entity: self.entity,
                timeline: self.controls.timeline,
                track,
                target,
                time_secs,
                active,
            }),
        );
    }

    fn emit_crossing(&self, world: &mut World, crossing: Crossing) {
        let entity = self.entity;
        let timeline = self.controls.timeline;
        let output = match (&self.asset.tracks()[crossing.track], crossing.kind) {
            (TimelineTrack::Signal { name, markers }, CrossingKind::Marker(index)) => {
                TimelineOutput::Signal(TimelineSignalEvent {
                    entity,
                    timeline,
                    track: name.clone(),
                    marker: markers[index].clone(),
                })
            }
            (TimelineTrack::AudioCue { markers }, CrossingKind::Marker(index)) => {
                let marker = markers[index].clone();
                let target = resolve_target(world, entity, &marker.target);
                TimelineOutput::AudioCue(TimelineAudioCueEvent {
                    entity,
                    timeline,
                    target,
                    marker,
                })
            }
            (TimelineTrack::CameraCut { markers }, CrossingKind::Marker(index)) => {
                let marker = markers[index].clone();
                let camera = resolve_target(world, entity, &marker.camera);
                TimelineOutput::CameraCut(TimelineCameraCutEvent {
                    entity,
                    timeline,
                    camera,
                    marker,
                    clock: self.controls.clock,
                })
            }
            (TimelineTrack::Activation { target, .. }, CrossingKind::Activation(active)) => {
                if let Some(target) = resolve_target(world, entity, target) {
                    self.emit_activation(
                        world,
                        crossing.track,
                        crossing.marker_index,
                        target,
                        crossing.time,
                        active,
                    );
                }
                return;
            }
            _ => return,
        };
        self.emit(world, crossing.track as u32, crossing.marker_index, output);
    }
}

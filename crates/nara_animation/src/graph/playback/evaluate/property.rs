use super::*;

impl Evaluation<'_, '_> {
    pub(super) fn sample_property(
        &mut self,
        handle: Handle<PropertyAnimationClip>,
        clip: &PropertyAnimationClip,
        sample: ClipSample,
        span: Span,
        play_id: AnimationPlayId,
    ) -> Result<Pose, EvalError> {
        let ClipSample {
            mode,
            phase,
            mirror,
            traversal,
        } = sample;
        let ClipTraversal { before, after, .. } = traversal;
        let mut pose = self.scratch.poses.take();
        let mut root_tracks = (None, None);
        let mut masked_root_tracks = (None, None);
        for tracks in clip
            .tracks()
            .chunk_by(|a, b| a.target_child == b.target_child)
        {
            let authored = tracks[0].target_child;
            let masked = self
                .scratch
                .masks
                .iter()
                .any(|&slot| bone_mask(self.data, slot).weight(authored) == 0.0);
            if masked && self.root.is_none() {
                continue;
            }
            let target = match authored {
                Some(authored) if masked => {
                    let Ok((_, target)) = scene_target(self.world, self.entity, authored) else {
                        continue;
                    };
                    target
                }
                Some(authored) => scene_target(self.world, self.entity, authored)?.1,
                None => self.entity,
            };
            let is_root = self.root.is_some_and(|root| root.root() == target);
            for track in tracks {
                if nara_scene::cooked::skipped_component(self.world, target, &track.component) {
                    continue;
                }
                let channel = if is_root {
                    match root_channel(track) {
                        Err(_) if masked => None,
                        result => result?,
                    }
                } else {
                    None
                };
                if let Some(channel) = channel {
                    let tracks = if masked {
                        &mut masked_root_tracks
                    } else {
                        &mut root_tracks
                    };
                    match channel {
                        RootChannel::Translation => tracks.0 = Some(track),
                        RootChannel::Rotation => tracks.1 = Some(track),
                    }
                } else if !masked && !self.skip_pose_eval {
                    let binding = self.bindings.bind(
                        &mut self.scratch.pending_bindings,
                        self.world,
                        target,
                        track,
                    );
                    pose.insert(binding, track, phase, mirror);
                }
            }
        }
        let coverage_tracks = [
            root_tracks.0.or(masked_root_tracks.0),
            root_tracks.1.or(masked_root_tracks.1),
        ];
        if let Some(root) = self.root
            && coverage_tracks.iter().any(Option::is_some)
        {
            // Each clip supplies one rigid displacement. Use the stronger root channel if that
            // clip addresses translation and rotation through different aliases.
            let weights = self.scratch.masks.iter().map(|&slot| {
                let mask = bone_mask(self.data, slot);
                coverage_tracks
                    .into_iter()
                    .flatten()
                    .map(|track| f64::from(mask.weight(track.target_child)))
                    .fold(0.0, f64::max)
            });
            let motion = root
                .sample(root_tracks, clip.duration(), mode, before, after, mirror)
                .ok_or(AnimationGraphError::NonFiniteSample)?;
            if !self.skip_pose_eval {
                let translation = motion
                    .residual_translation
                    .map(|(a, b)| (KeyframeValue::Vec3(a), KeyframeValue::Vec3(b)));
                let rotation = motion
                    .residual_rotation
                    .map(|(a, b)| (KeyframeValue::Quat(a), KeyframeValue::Quat(b)));
                for (track, (value, reference)) in
                    [root_tracks.0.zip(translation), root_tracks.1.zip(rotation)]
                        .into_iter()
                        .flatten()
                {
                    let binding = self.bindings.bind(
                        &mut self.scratch.pending_bindings,
                        self.world,
                        root.root(),
                        track,
                    );
                    pose.fields
                        .insert(binding, Sample::new(value, reference, track.target_child));
                }
            }
            pose.motion = Some(self.scratch.motions.sample(motion.delta, weights));
        }
        let influences = &self.scratch.influences;
        let maximum: f64 = influences
            .iter()
            .map(|influence| influence.at(span.start).max(influence.at(span.end)))
            .product();
        if (traversal.first || before != after) && maximum > 0.0 && maximum >= self.marker_threshold
        {
            scan_markers(
                MarkerTracks {
                    clip,
                    overlay: self.marker_overlays.get(&handle).map_or(&[], Vec::as_slice),
                },
                mode,
                traversal.first,
                before,
                after,
                &mut self.marker_budget,
                |offset, marker| {
                    let time = traversal.crossing(offset);
                    let events = &mut self.scratch.events;
                    if events.len() == MARKER_EMISSIONS_PER_TICK
                        && events.peek().is_some_and(|last| last.order.0 <= time)
                    {
                        // Later markers in this clip cannot enter the chronological queue.
                        return ControlFlow::Break(());
                    }
                    let weight: f64 = influences
                        .iter()
                        .map(|influence| influence.at(time))
                        .product();
                    if weight > 0.0 && weight >= self.marker_threshold {
                        let order = (time, self.marker_order);
                        self.marker_order += 1;
                        if events.len() == MARKER_EMISSIONS_PER_TICK {
                            events.pop();
                        }
                        events.push(QueuedEvent {
                            order,
                            event: AnimationEvent {
                                entity: self.entity,
                                clip: handle,
                                clock: self.clock,
                                play_id,
                                marker_name: marker.name.clone(),
                                time: marker.time,
                            },
                        });
                        ControlFlow::Continue(true)
                    } else {
                        ControlFlow::Continue(false)
                    }
                },
            );
        }
        Ok(pose)
    }
}

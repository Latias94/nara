use super::*;
use nara_scene::spatial::EulerRot;

impl PreviewScene {
    // Animate a handful of preview ECS components. Restore skipped or previously bound
    // rows from the expanded authored scene on every binding or revision change.
    pub fn preview_animation(
        &mut self,
        document: &SceneDocument,
        stamp: PreviewStamp,
        preview: Option<(EntityUuid, &PropertyAnimationClip, Duration)>,
    ) -> Result<bool, PreviewError> {
        use nara_animation::PropertyAnimationError;
        use nara_editor_core::animation_timeline::KeyframeValue::*;
        use nara_reflect::{ComponentFieldPath, ComponentFieldPathSegment::Field, SchemaValue};
        let next = preview.map(|(target, clip, time)| (stamp, target, clip.clone(), time));
        if self.animation == next {
            return Ok(false);
        }
        let mut rows = BTreeMap::new();
        for (_, root, clip, _) in self.animation.iter().chain(next.iter()) {
            for track in clip.tracks() {
                let id = track.target_child.map_or(*root, |child| {
                    document.animation_targets.resolve(*root, child)
                });
                if let Some(index) = Self::find_scene_entity_index(&document.entities, id) {
                    let row = rows
                        .entry(id)
                        .or_insert_with(|| document.entities[index].clone());
                    if track.component.as_str() == Transform::COMPONENT_ID
                        && !row.components.contains_key(&track.component)
                        && let Some(pose) = SceneRow::read(row)?.preview_transform()
                    {
                        row.set(&pose).map_err(|source| PreviewError::Component {
                            entity: id,
                            component: Transform::COMPONENT_ID,
                            source,
                        })?;
                    }
                }
            }
        }
        if let Some((root, clip, elapsed)) = preview {
            // PropertyBatch is private to the runtime. Match its three rotation families
            // after UUID resolution, including quaternion member tracks, before any write.
            let mut rotations = BTreeMap::new();
            for track in clip.tracks() {
                if track.component.as_str() != Transform::COMPONENT_ID {
                    continue;
                }
                let family = match track.path.segments() {
                    [Field(name)]
                        if matches!(
                            name.as_str(),
                            "rotation" | "rotation_z" | "rotation_euler"
                        ) =>
                    {
                        name.as_str()
                    }
                    [Field(name), Field(axis)]
                        if name == "rotation" && matches!(axis.as_str(), "x" | "y" | "z" | "w") =>
                    {
                        "rotation"
                    }
                    _ => continue,
                };
                let id = track.target_child.map_or(root, |child| {
                    document.animation_targets.resolve(root, child)
                });
                if let Some(&entity) = self.entities.get(&id)
                    && rotations
                        .insert(entity, family)
                        .is_some_and(|prior| prior != family)
                {
                    return Err(PropertyAnimationError::CompetingRotationTracks { entity }.into());
                }
            }
            let time = elapsed.min(clip.duration());
            let rotation_path = ComponentFieldPath::from_fields(["rotation"]);
            for track in clip.tracks() {
                let Some(component) = rows
                    .get_mut(&track.target_child.map_or(root, |child| {
                        document.animation_targets.resolve(root, child)
                    }))
                    .and_then(|row| row.components.get_mut(&track.component))
                    .and_then(|component| component.value_mut())
                else {
                    continue;
                };
                let mut path = &track.path;
                let sample = track.sample(time);
                let encoded = match (
                    track.component.as_str(),
                    track.path.top_level_field(),
                    sample.as_ref(),
                ) {
                    (Transform::COMPONENT_ID, Some("rotation_z"), F32(angle)) => {
                        path = &rotation_path;
                        nara_core::Quat::from_rotation_z(*angle).encode()
                    }
                    (Transform::COMPONENT_ID, Some("rotation_euler"), Vec3(angles)) => {
                        path = &rotation_path;
                        nara_core::Quat::from_euler(EulerRot::XYZ, angles.x, angles.y, angles.z)
                            .encode()
                    }
                    (RenderOrder2d::COMPONENT_ID, Some("sort_group"), I64(value)) => {
                        let Ok(value) = i32::try_from(*value) else {
                            continue;
                        };
                        Some(value).encode()
                    }
                    (RenderOrder2d::COMPONENT_ID, Some("y_sort_offset"), F32(value)) => {
                        Some(*value).encode()
                    }
                    (CameraSource::COMPONENT_ID, Some("render_layers"), I64(value)) => {
                        u64::try_from(*value)
                            .map_err(|_| PreviewError::InvalidCamera)?
                            .encode()
                    }
                    (_, _, F32(value)) => value.encode(),
                    (_, _, Vec2(value)) => value.encode(),
                    (_, _, Vec3(value)) => value.encode(),
                    (_, _, Vec4(value)) => value.encode(),
                    (_, _, Quat(value)) => value.encode(),
                    (_, _, Color(value)) => value.encode(),
                    (_, _, I64(value)) => value.encode(),
                    (_, _, Bool(value)) => value.encode(),
                    _ => continue,
                };
                if let Ok(value) = encoded {
                    let _ = component.set_path(path, value);
                }
            }
        }
        let mut updates = Vec::new();
        let server = self.world().get_resource::<AssetServer>();
        for (id, source) in rows {
            if let Some(&entity) = self.entities.get(&id) {
                let row = SceneRow::read(&source)?;
                let sprite = row.renderer_sprite(&self.images, server);
                updates.push((entity, row, sprite));
            }
        }
        self.runtime.with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                for (entity, sampled, sprite) in updates {
                    self.lighting_2d.sync(sampled.id, &sampled.lighting_2d);
                    self.shaded.sync_camera(&sampled);
                    let mut row = world.entity_mut(entity);
                    set_optional(&mut row, sampled.render_layers);
                    set_optional(&mut row, sampled.render_order_2d);
                    set_optional(&mut row, sprite);
                    sync_preview_transform(&mut row, sampled.preview_transform());
                    sampled.lighting_2d.apply(&mut row);
                }
            })
        })?;
        self.propagate_scene()?;
        self.animation = next;
        Ok(true)
    }

    fn visible_animators(&self) -> impl Iterator<Item = Entity> + '_ {
        let world = self.world();
        let layers = world
            .get::<Camera>(self.shaded.camera)
            .map_or(RenderLayers::DEFAULT, |camera| camera.render_layers);
        let sets = world.resource::<Assets<SpriteAnimationSet>>();
        self.shaded
            .animated
            .values()
            .copied()
            .filter(move |&entity| {
                self.flipbook_preview
                    .as_ref()
                    .is_none_or(|(target, _)| *target != entity)
                    && world
                        .get::<InheritedVisibility>(entity)
                        .is_some_and(|v| v.get())
                    && world
                        .get::<RenderLayers>(entity)
                        .copied()
                        .unwrap_or(RenderLayers::DEFAULT)
                        .intersects(layers)
                    && world
                        .get::<nara_sprite_3d::Sprite3d>(entity)
                        .is_some_and(|s| {
                            s.tint.a > 0.0 && s.size.is_finite() && s.size.min_element() > 0.0
                        })
                    && world.get::<SpriteAnimator>(entity).is_some_and(|a| {
                        a.is_playing()
                            && sets
                                .get(a.set())
                                .and_then(|set| set.get(a.clip()))
                                .is_some_and(|clip| clip.frames().len() > 1)
                    })
            })
    }

    pub fn has_active_3d_flipbooks(&self) -> bool {
        self.projection.is_none() && self.visible_animators().next().is_some()
    }

    /// A clock tick only invalidates the viewport when it crosses a visible frame boundary.
    pub fn tick_3d_flipbooks(&mut self, delta: Duration) -> Result<bool, PreviewError> {
        if delta.is_zero() || self.projection.is_some() {
            return Ok(false);
        }
        let before: Vec<_> = self
            .visible_animators()
            .map(|e| (e, self.world().get::<SpriteFrameState>(e).cloned()))
            .collect();
        if before.is_empty() {
            return Ok(false);
        }
        self.drive_preview(delta)?;
        let changed = before
            .iter()
            .any(|(e, state)| self.world().get::<SpriteFrameState>(*e) != state.as_ref());
        if changed {
            self.pick_scene_revision = self.pick_scene_revision.wrapping_add(1);
        }
        Ok(changed)
    }

    /// Sample the unsaved clip independently of the installed asset and playback clock.
    pub fn preview_flipbook(
        &mut self,
        preview: Option<(EntityUuid, &Clip, Duration)>,
    ) -> Result<bool, PreviewError> {
        let next = preview.and_then(|(id, clip, time)| {
            let entity = *self.entities.get(&id)?;
            self.world().get::<Sprite3d>(entity)?;
            let sample = clip.sample(time);
            Some((
                entity,
                SpriteFrameState {
                    region: Some(sample.region),
                    layout: clip.frames()[sample.index].layout().cloned(),
                    frame_index: sample.index as u32,
                },
            ))
        });
        if next == self.flipbook_preview {
            return Ok(false);
        }
        let previous = self.flipbook_preview.take();
        if let Some((entity, _)) = previous
            && next.as_ref().is_none_or(|(e, _)| *e != entity)
        {
            self.runtime.with_driver_scope(|scope| {
                scope.with_world_mut(|world| {
                    if let Ok(mut object) = world.get_entity_mut(entity) {
                        if let Some(mut animator) = object.get_mut::<SpriteAnimator>() {
                            animator.resume();
                        } else {
                            object.remove::<SpriteFrameState>();
                        }
                    }
                })
            })?;
            self.runtime.drive(Duration::ZERO)?;
        }
        self.flipbook_preview = next;
        self.apply_flipbook_preview()?;
        self.pick_scene_revision = self.pick_scene_revision.wrapping_add(1);
        Ok(true)
    }

    pub(super) fn discard_missing_flipbook_preview(&mut self) {
        if let Some((entity, _)) = &self.flipbook_preview
            && self.world().get::<Sprite3d>(*entity).is_none()
        {
            self.flipbook_preview = None;
        }
    }

    pub(super) fn apply_flipbook_preview(&mut self) -> Result<(), PreviewError> {
        self.discard_missing_flipbook_preview();
        let Some((entity, frame)) = &self.flipbook_preview else {
            return Ok(());
        };
        self.runtime.with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                let mut object = world.entity_mut(*entity);
                if let Some(mut animator) = object.get_mut::<SpriteAnimator>() {
                    animator.pause();
                }
                object.insert(frame.clone());
            })
        })?;
        Ok(())
    }
}

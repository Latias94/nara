use std::{borrow::Cow, collections::HashMap, fmt, time::Duration};

use nara_core::{EntityUuid, Vec2};
use nara_ecs::{DetectChangesMut, Entity, Resource, World};
use nara_reflect::{ComponentFieldPath, ComponentFieldPathSegment, ComponentTypeId, Schema};
use nara_scene::{
    components::{Camera2dSource, TilemapSource},
    cooked::{PreparedScene, PreparedSceneRow, skipped_component},
    spatial::{MorphWeights3d, Transform2d, Transform3d, Visibility},
};

use super::{
    KeyframeValue, PropertyAnimationClip, PropertyAnimationError,
    property3d::{TransformField3d, morph_weight_index, prepare_morph_weight},
    scene_target,
    schema::validate_schema_property,
    staging::{
        CheckedCallback, CommitCallback, CommitProperty, PropertyBatch, commit_properties,
        restore_component,
    },
};

/// The result of preparing a typed property write against an immutable world.
pub enum PreparedPropertyWrite {
    /// A write that updates the addressed property. A rest reader or Schema lets batching capture
    /// its previous value for rollback. Use [`Self::Reversible`] to provide a custom restore.
    /// The preparer is checked again against the live world immediately before the write.
    Ready(CommitCallback),
    /// A fallible write with an explicit undo for properties that need custom restoration.
    Reversible(CheckedCallback, CommitCallback),
    /// The addressed property already has the requested value.
    Unchanged,
    /// The target component has yet to hydrate. Playback can retry the sample before committing it.
    Waiting,
    /// The field is left to the scene Schema.
    Unhandled,
}

impl PreparedPropertyWrite {
    /// Creates a write paired with a restore operation captured against the pre-commit world.
    /// Return `false` if the write cannot apply. The restore must also handle that case.
    pub fn reversible(
        write: impl FnOnce(&mut World) -> bool + 'static,
        restore: impl FnOnce(&mut World) + 'static,
    ) -> Self {
        Self::Reversible(Box::new(write), Box::new(restore))
    }
}

pub(super) type PrepareProperty = fn(
    &World,
    Entity,
    &ComponentFieldPath,
    &KeyframeValue,
) -> Result<PreparedPropertyWrite, PropertyAnimationError>;

type ValidateProperty = fn(
    &PreparedSceneRow<'_>,
    &ComponentFieldPath,
    &KeyframeValue,
) -> Result<bool, PropertyAnimationError>;

/// Reads the current runtime value for a layer's rest pose. A value must use the same
/// [`KeyframeValue`] variant as the authored keyframe. Return `Ok(None)` for paths handled
/// by the scene Schema, or an error for an invalid value or missing component.
pub type ReadPropertyRest = fn(
    &World,
    Entity,
    &ComponentFieldPath,
    &KeyframeValue,
) -> Result<Option<KeyframeValue>, PropertyAnimationError>;

#[derive(Clone, Copy)]
pub(super) struct PropertyApplier {
    pub(super) prepare: PrepareProperty,
    validate: ValidateProperty,
    pub(super) read_rest: Option<ReadPropertyRest>,
    native_transform: bool,
}

/// Typed field writers registered by runtime plugins. Writers borrow existing track values.
#[derive(Resource)]
pub struct PropertyAppliers(HashMap<&'static str, PropertyApplier>);

impl fmt::Debug for PropertyAppliers {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PropertyAppliers")
            .field("count", &self.0.len())
            .finish()
    }
}

impl Default for PropertyAppliers {
    fn default() -> Self {
        let mut writers = Self(HashMap::new());
        writers.0.insert(
            Transform2d::COMPONENT_ID,
            PropertyApplier {
                prepare: transform_property,
                validate: |row, path, value| {
                    validate_typed_property::<Transform2d>(
                        transform_field(path, value)?.is_some(),
                        || {
                            // Both source types require a transform when inserted by Bevy.
                            row.get::<Transform2d>().is_some()
                                || row.get::<Camera2dSource>().is_some()
                                || row.get::<TilemapSource>().is_some()
                        },
                    )
                },
                read_rest: None,
                native_transform: true,
            },
        );
        writers.register_prepared(
            Visibility::COMPONENT_ID,
            visibility_property,
            |row, path, value| {
                validate_typed_property::<Visibility>(
                    visibility_field(path, value)?.is_some(),
                    || row.get::<Visibility>().is_some(),
                )
            },
        );
        writers
    }
}

impl PropertyAppliers {
    /// Registers a side-effect-free preparer and a validator for a decoded scene row.
    /// The validator returns `false` for paths handled by the scene Schema.
    pub fn register_prepared(
        &mut self,
        component: &'static str,
        prepare: PrepareProperty,
        validate: ValidateProperty,
    ) {
        self.0.insert(
            component,
            PropertyApplier {
                prepare,
                validate,
                read_rest: None,
                native_transform: false,
            },
        );
    }

    /// Registers a preparer and validator together with a reader for layered animation.
    /// The reader should handle the same runtime paths as the preparer.
    pub fn register_prepared_with_rest(
        &mut self,
        component: &'static str,
        prepare: PrepareProperty,
        validate: ValidateProperty,
        read_rest: ReadPropertyRest,
    ) {
        self.0.insert(
            component,
            PropertyApplier {
                prepare,
                validate,
                read_rest: Some(read_rest),
                native_transform: false,
            },
        );
    }

    pub(super) fn get(&self, component: &ComponentTypeId) -> Option<PropertyApplier> {
        self.0.get(component.as_str()).copied()
    }

    pub(crate) fn has_transform_override(&self, component: &ComponentTypeId) -> bool {
        self.get(component)
            .is_some_and(|applier| !applier.native_transform)
    }
}

/// Component ID for runtime sprite fields supplied by the 2D renderer.
pub const SPRITE_COMPONENT_ID: &str = "nara.Sprite";

/// Validates every track target and keyframe against decoded scene rows before publishing a clip.
pub fn validate_prepared_animation(
    scene: &PreparedScene<'_>,
    owner: EntityUuid,
    clip: &PropertyAnimationClip,
    appliers: &PropertyAppliers,
) -> Result<(), PropertyAnimationError> {
    let owner = scene
        .row(owner)
        .ok_or(PropertyAnimationError::MissingTarget(owner))?;
    for track in clip.tracks() {
        let target = track
            .target_child
            .map(|authored| {
                scene
                    .row(owner.resolve_animation_target(authored))
                    .ok_or(PropertyAnimationError::MissingTarget(authored))
            })
            .transpose()?;
        let target = target.as_ref().unwrap_or(&owner);
        if target.skipped_component(&track.component) {
            continue;
        }
        let applier = appliers.get(&track.component);
        for keyframe in track.keyframes() {
            if let Some(applier) = applier
                && (applier.validate)(target, &track.path, &keyframe.value)?
            {
                continue;
            }
            if validate_property3d(target, &track.component, &track.path, &keyframe.value)? {
                continue;
            }
            validate_schema_property(
                target.schema_properties(&track.component)?,
                &track.path,
                &keyframe.value,
            )?;
        }
    }
    Ok(())
}

fn validate_property3d(
    row: &PreparedSceneRow<'_>,
    component: &ComponentTypeId,
    path: &ComponentFieldPath,
    value: &KeyframeValue,
) -> Result<bool, PropertyAnimationError> {
    match component.as_str() {
        Transform3d::COMPONENT_ID if let Some(field) = TransformField3d::parse(path) => {
            let transform =
                row.get::<Transform3d>()
                    .ok_or(PropertyAnimationError::MissingComponent(
                        Transform3d::COMPONENT_ID,
                    ))?;
            field.prepare(transform, path, value)?;
        }
        MorphWeights3d::COMPONENT_ID if let Some(index) = morph_weight_index(path) => {
            let morph =
                row.get::<MorphWeights3d>()
                    .ok_or(PropertyAnimationError::MissingComponent(
                        MorphWeights3d::COMPONENT_ID,
                    ))?;
            prepare_morph_weight(morph, index, path, value)?;
        }
        _ => return Ok(false),
    }
    Ok(true)
}

pub(crate) struct PropertySample<'a, T = Option<EntityUuid>> {
    pub(crate) target: T,
    pub(crate) component: &'a ComponentTypeId,
    pub(crate) path: &'a ComponentFieldPath,
    pub(crate) value: Cow<'a, KeyframeValue>,
}

pub(crate) fn apply_sample<'a>(
    world: &mut World,
    owner: Entity,
    samples: impl Iterator<Item = PropertySample<'a>>,
    is_current: impl Fn(&mut World) -> bool,
) -> Result<bool, PropertyAnimationError> {
    // A single built-in transform field needs no heap-backed transaction.
    // Keep the same flush, ownership checks and restoration as a staged write.
    let mut samples = samples;
    let first = samples.next();
    let second = samples.next();
    if let (Some(sample), None) = (&first, &second)
        && sample.component.as_str() == Transform2d::COMPONENT_ID
        && world
            .get_resource::<PropertyAppliers>()
            .and_then(|writers| writers.get(sample.component))
            .is_some_and(|writer| writer.native_transform)
    {
        let Some(entity) = property_target(world, owner, sample.target)? else {
            return Ok(false);
        };
        if !skipped_component(world, entity, sample.component)
            && let Some(field) = transform_field(sample.path, &sample.value)?
        {
            let before = *world.get::<Transform2d>(entity).ok_or(
                PropertyAnimationError::MissingComponent(Transform2d::COMPONENT_ID),
            )?;
            world.flush();
            if !is_current(world) {
                return Ok(false);
            }
            let applied = world
                .get_mut::<Transform2d>(entity)
                .map(|t| field.write(t))
                .is_some();
            world.flush();
            if is_current(world) && applied {
                return Ok(true);
            }
            restore_component(world, entity, before);
            world.flush();
            return Ok(false);
        }
    }
    apply_properties(
        world,
        first.into_iter().chain(second).chain(samples),
        |world, target| property_target(world, owner, target),
        is_current,
    )
}

fn property_target(
    world: &World,
    owner: Entity,
    target: Option<EntityUuid>,
) -> Result<Option<Entity>, PropertyAnimationError> {
    match target {
        Some(id) => scene_target(world, owner, id).map(|(_, entity)| Some(entity)),
        None => Ok(world.get_entity(owner).ok().map(|_| owner)),
    }
}

impl PropertyAnimationClip {
    /// Samples a temporary pose clip as part of its owner's transaction.
    pub(crate) fn commit_pose(
        &self,
        world: &mut World,
        owner: Entity,
        is_current: impl Fn(&World) -> bool,
    ) -> Result<bool, PropertyAnimationError> {
        let samples = self.tracks().iter().map(|track| PropertySample {
            target: track.target_child,
            component: &track.component,
            path: &track.path,
            value: track.sample(Duration::ZERO),
        });
        let Some(writes) = stage_properties(
            world,
            samples,
            |world, target| property_target(world, owner, target),
            |_| false,
        )?
        else {
            return Ok(false);
        };
        // A timeline publishes its controls and pose together, even for a single write.
        commit_properties(world, writes, true, |world| is_current(world))
    }
}

pub(super) fn apply_properties<'a, T: Copy>(
    world: &mut World,
    samples: impl Iterator<Item = PropertySample<'a, T>>,
    resolve_target: impl Fn(&World, T) -> Result<Option<Entity>, PropertyAnimationError>,
    is_current: impl Fn(&mut World) -> bool,
) -> Result<bool, PropertyAnimationError> {
    let Some(writes) = stage_properties(world, samples, resolve_target, |_| false)? else {
        return Ok(false);
    };
    commit_properties(world, writes, false, is_current)
}

pub(crate) fn stage_properties<'a, T: Copy>(
    world: &World,
    samples: impl Iterator<Item = PropertySample<'a, T>>,
    resolve_target: impl Fn(&World, T) -> Result<Option<Entity>, PropertyAnimationError>,
    mut skip_waiting: impl FnMut(T) -> bool,
) -> Result<Option<Vec<CommitProperty>>, PropertyAnimationError> {
    let mut staged = PropertyBatch::default();
    let appliers = world.get_resource::<PropertyAppliers>();
    for sample in samples {
        let Some(target) = resolve_target(world, sample.target)? else {
            return Ok(None);
        };
        if skipped_component(world, target, sample.component) {
            continue;
        }
        let applier = appliers.and_then(|appliers| appliers.get(sample.component));
        if !staged.stage(world, target, &sample, applier)? && !skip_waiting(sample.target) {
            return Ok(None);
        }
    }
    Ok(Some(staged.finish()?))
}

fn validate_typed_property<T: Schema>(
    handled: bool,
    present: impl FnOnce() -> bool,
) -> Result<bool, PropertyAnimationError> {
    if handled && !present() {
        return Err(PropertyAnimationError::MissingComponent(T::COMPONENT_ID));
    }
    Ok(handled)
}

enum TransformField {
    Translation(Vec2),
    TranslationX(f32),
    TranslationY(f32),
    Rotation(f32),
    Scale(Vec2),
    ScaleX(f32),
    ScaleY(f32),
    Z(f32),
}

pub(crate) fn is_native_transform_track(
    world: &World,
    component: &ComponentTypeId,
    path: &ComponentFieldPath,
    from: &KeyframeValue,
    to: &KeyframeValue,
) -> bool {
    let applier = world
        .get_resource::<PropertyAppliers>()
        .and_then(|appliers| appliers.get(component));
    match component.as_str() {
        Transform2d::COMPONENT_ID => {
            applier.is_some_and(|applier| applier.native_transform)
                && [from, to]
                    .into_iter()
                    .all(|value| transform_field(path, value).is_ok_and(|field| field.is_some()))
        }
        Transform3d::COMPONENT_ID => applier.is_none() && TransformField3d::parse(path).is_some(),
        _ => false,
    }
}

fn transform_field(
    path: &ComponentFieldPath,
    value: &KeyframeValue,
) -> Result<Option<TransformField>, PropertyAnimationError> {
    use ComponentFieldPathSegment::Field;
    let [Field(field), rest @ ..] = path.segments() else {
        return Ok(None);
    };
    let property = match (field.as_str(), rest, value) {
        ("translation", [], KeyframeValue::Vec2(value)) => TransformField::Translation(*value),
        ("rotation", [], KeyframeValue::F32(value)) => TransformField::Rotation(*value),
        ("scale", [], KeyframeValue::Vec2(value)) => TransformField::Scale(*value),
        ("z", [], KeyframeValue::F32(value)) => TransformField::Z(*value),
        (field @ ("translation" | "scale"), [Field(axis)], KeyframeValue::F32(value)) => {
            match (field, axis.as_str()) {
                ("translation", "x") => TransformField::TranslationX(*value),
                ("translation", "y") => TransformField::TranslationY(*value),
                ("scale", "x") => TransformField::ScaleX(*value),
                ("scale", "y") => TransformField::ScaleY(*value),
                _ => return Err(PropertyAnimationError::WrongValue(path.clone())),
            }
        }
        ("translation" | "rotation" | "scale" | "z", _, _) => {
            return Err(PropertyAnimationError::WrongValue(path.clone()));
        }
        _ => return Ok(None),
    };
    Ok(Some(property))
}

impl TransformField {
    fn write(self, mut transform: nara_ecs::Mut<Transform2d>) {
        let mut next = *transform;
        match self {
            TransformField::Translation(value) => next.translation = value,
            TransformField::TranslationX(value) => next.translation.x = value,
            TransformField::TranslationY(value) => next.translation.y = value,
            TransformField::Rotation(value) => next.rotation = value,
            TransformField::Scale(value) => next.scale = value,
            TransformField::ScaleX(value) => next.scale.x = value,
            TransformField::ScaleY(value) => next.scale.y = value,
            TransformField::Z(value) => next.z = value,
        }
        transform.set_if_neq(next);
    }
}

fn transform_property(
    world: &World,
    entity: Entity,
    path: &ComponentFieldPath,
    value: &KeyframeValue,
) -> Result<PreparedPropertyWrite, PropertyAnimationError> {
    let Some(field) = transform_field(path, value)? else {
        return Ok(PreparedPropertyWrite::Unhandled);
    };
    let before =
        *world
            .get::<Transform2d>(entity)
            .ok_or(PropertyAnimationError::MissingComponent(
                Transform2d::COMPONENT_ID,
            ))?;
    Ok(PreparedPropertyWrite::reversible(
        move |world| {
            let Some(transform) = world.get_mut::<Transform2d>(entity) else {
                return false;
            };
            field.write(transform);
            true
        },
        move |world| restore_component(world, entity, before),
    ))
}

fn visibility_field(
    path: &ComponentFieldPath,
    value: &KeyframeValue,
) -> Result<Option<Visibility>, PropertyAnimationError> {
    let [ComponentFieldPathSegment::Field(field), rest @ ..] = path.segments() else {
        return Ok(None);
    };
    if field != "mode" {
        return Ok(None);
    }
    if !rest.is_empty() {
        return Err(PropertyAnimationError::WrongValue(path.clone()));
    }
    let KeyframeValue::String(mode) = value else {
        return Err(PropertyAnimationError::WrongValue(path.clone()));
    };
    let next = match mode.as_str() {
        "inherited" => Visibility::Inherited,
        "visible" => Visibility::Visible,
        "hidden" => Visibility::Hidden,
        _ => return Err(PropertyAnimationError::WrongValue(path.clone())),
    };
    Ok(Some(next))
}

fn visibility_property(
    world: &World,
    entity: Entity,
    path: &ComponentFieldPath,
    value: &KeyframeValue,
) -> Result<PreparedPropertyWrite, PropertyAnimationError> {
    let Some(next) = visibility_field(path, value)? else {
        return Ok(PreparedPropertyWrite::Unhandled);
    };
    let before =
        *world
            .get::<Visibility>(entity)
            .ok_or(PropertyAnimationError::MissingComponent(
                Visibility::COMPONENT_ID,
            ))?;
    Ok(PreparedPropertyWrite::reversible(
        move |world| {
            let Some(mut visibility) = world.get_mut::<Visibility>(entity) else {
                return false;
            };
            visibility.set_if_neq(next);
            true
        },
        move |world| restore_component(world, entity, before),
    ))
}

use super::{
    MaterialAnimationTarget as Target, MaterialParameterOverrides as Overrides,
    MaterialParameterValue as Value,
};
use nara_animation::{
    KeyframeValue as Key, MATERIAL_ANIMATION_COMPONENT_ID as ID, MaterialAnimationScope,
    MaterialAnimationSource as Source, PreparedPropertyWrite as Write,
    PropertyAnimationError as Error, PropertyAppliers,
};
use nara_app::{App, FixedBytes, FixedCheckpoint, PluginError, SimClock};
use nara_core::Color;
use nara_ecs::{Entity, Resource, World};
use nara_reflect::ComponentFieldPath as Path;
use std::collections::BTreeMap;

#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct ActiveFields {
    pub(super) fields: BTreeMap<String, AnimatedField>,
    temporary: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct AnimatedField {
    source: Source,
    clock: SimClock,
    previous: Option<Value>,
}

/// Result of looking up a renderer's current, unanimated binding.
pub enum MaterialBinding {
    Unhandled,
    Waiting,
    Invalid,
    Bound(Value),
}

impl MaterialBinding {
    pub fn surface(target: &Target, descriptor: &nara_asset::model::Material3dDescriptor) -> Self {
        Self::Bound(match target {
            Target::BaseColor => Value::Color(descriptor.base_color),
            Target::Emissive => Value::Vec3(descriptor.emissive.to_vec3()),
            Target::Metallic => Value::F32(descriptor.metallic),
            Target::Roughness => Value::F32(descriptor.roughness),
            Target::ShaderParameter(_) => return Self::Unhandled,
        })
    }
}

/// Registers stock 3D factors independently of the custom shader implementation.
pub fn register_standard_material_animation(app: &mut App) -> Result<(), PluginError> {
    register_material_animation(app, "3d.standard", |world, entity, target| {
        let Some(base) = world.get::<crate::StandardMaterial>(entity) else {
            return MaterialBinding::Unhandled;
        };
        if matches!(target, Target::ShaderParameter(_)) {
            return MaterialBinding::Unhandled;
        }
        crate::render_assets3d::material_descriptor(world, &base.0)
            .map_or(MaterialBinding::Waiting, |desc| {
                MaterialBinding::surface(target, desc)
            })
    })
}

type Reader = fn(&World, Entity, &Target) -> MaterialBinding;

#[derive(Default, Resource)]
struct Readers(BTreeMap<&'static str, Reader>);

/// Both renderers share one writer so installing either plugin last preserves the other.
pub fn register_material_animation(
    app: &mut App,
    domain: &'static str,
    reader: Reader,
) -> Result<(), PluginError> {
    app.register_fixed_checkpoint::<Overrides>()?;
    app.init_resource::<Readers>()?;
    app.init_resource::<PropertyAppliers>()?;
    app.insert_resource(MaterialAnimationScope::new(release))?;
    let world = app.world_mut()?;
    world.resource_mut::<Readers>().0.insert(domain, reader);
    world
        .resource_mut::<PropertyAppliers>()
        .register_prepared_with_rest(
            ID,
            prepare,
            |row, path, key| {
                let target =
                    Target::from_path(path).ok_or_else(|| Error::WrongValue(path.clone()))?;
                convert(&target, key, None).ok_or_else(|| Error::WrongValue(path.clone()))?;
                if row.get::<Overrides>().is_none()
                    && row.get::<crate::StandardMaterial>().is_none()
                    && row.get::<nara_scene::components::SpriteSource>().is_none()
                    && row.get::<crate::Mesh2dSource>().is_none()
                {
                    return Err(Error::MissingComponent(ID));
                }
                Ok(true)
            },
            |world, entity, path, key| {
                let Some((_, _, rest)) = resolve(world, entity, path, key)? else {
                    return Err(Error::MissingComponent(ID));
                };
                Ok(Some(rest.as_key(key)))
            },
        );
    Ok(())
}

fn convert(target: &Target, key: &Key, bound: Option<Value>) -> Option<Value> {
    let value = match key {
        Key::F32(v) => Value::F32(*v),
        Key::Vec2(v) => Value::Vec2(*v),
        Key::Vec3(v) => Value::Vec3(*v),
        Key::Vec4(v) => Value::Vec4(*v),
        Key::Color(c) => Value::Color(*c),
        Key::I64(v) if matches!(bound, Some(Value::U32(_))) => Value::U32((*v).try_into().ok()?),
        Key::I64(v) if bound.is_none() && *v > i64::from(i32::MAX) => {
            Value::U32((*v).try_into().ok()?)
        }
        Key::I64(v) => Value::I32((*v).try_into().ok()?),
        _ => return None,
    };
    let value = target.checked(value)?;
    if let Some(current) = bound
        && std::mem::discriminant(&current) != std::mem::discriminant(&value)
    {
        return None;
    }
    Some(value)
}

fn resolve(
    world: &World,
    entity: Entity,
    path: &Path,
    key: &Key,
) -> Result<Option<(Target, Value, Value)>, Error> {
    let wrong = || Error::WrongValue(path.clone());
    let target = Target::from_path(path).ok_or_else(wrong)?;
    let existing = world.get::<Overrides>(entity).and_then(|o| o.get(&target));
    let binding = world
        .resource::<Readers>()
        .0
        .values()
        .map(|read| read(world, entity, &target))
        // Prefer compatible bindings. Domain order breaks ties on mixed entities.
        .min_by_key(|binding| match binding {
            MaterialBinding::Bound(base) if convert(&target, key, Some(*base)).is_some() => 0,
            MaterialBinding::Bound(_) | MaterialBinding::Invalid => 1,
            MaterialBinding::Waiting => 2,
            MaterialBinding::Unhandled => 3,
        });
    // An in-flight typed field may outlive a rejected replacement. Keep sampling
    // its established type while the renderer validates the replacement layout.
    let active = existing.filter(|_| {
        matches!(target, Target::ShaderParameter(_))
            && world
                .get::<Overrides>(entity)
                .is_some_and(|o| o.animation.fields.contains_key(target.key().as_ref()))
    });
    let base = match binding {
        Some(MaterialBinding::Bound(value)) if convert(&target, key, Some(value)).is_some() => {
            value
        }
        Some(MaterialBinding::Bound(_) | MaterialBinding::Invalid) => active.ok_or_else(wrong)?,
        Some(MaterialBinding::Waiting) if existing.is_none() => return Ok(None),
        _ => existing.ok_or(Error::MissingComponent(ID))?,
    };
    let next = convert(&target, key, Some(base)).ok_or_else(wrong)?;
    let rest = existing
        .filter(|v| std::mem::discriminant(v) == std::mem::discriminant(&base))
        .unwrap_or(base);
    if !rest.is_finite() {
        return Err(wrong());
    }
    Ok(Some((target, next, rest)))
}

fn prepare(world: &World, entity: Entity, path: &Path, key: &Key) -> Result<Write, Error> {
    let Some((target, value, _)) = resolve(world, entity, path, key)? else {
        return Ok(Write::Waiting);
    };
    let key = target.key().into_owned();
    let before = world.get::<Overrides>(entity).cloned();
    Ok(Write::reversible(
        move |world| {
            let source = MaterialAnimationScope::current(world);
            let Ok(mut row) = world.get_entity_mut(entity) else {
                return false;
            };
            let mut overrides = row
                .entry::<Overrides>()
                .or_insert_with(|| {
                    let mut overrides = Overrides::default();
                    overrides.animation.temporary = true;
                    overrides
                })
                .into_mut();
            if let Some((source, clock)) = source {
                let previous = overrides.values.get(&key).copied();
                overrides
                    .animation
                    .fields
                    .entry(key.clone())
                    .and_modify(|field| {
                        field.source = source;
                        field.clock = clock;
                    })
                    .or_insert(AnimatedField {
                        source,
                        clock,
                        previous,
                    });
            }
            overrides.values.insert(key, value);
            true
        },
        move |world| {
            if let Ok(mut row) = world.get_entity_mut(entity) {
                match before {
                    Some(value) => {
                        row.insert(value);
                    }
                    None => {
                        row.remove::<Overrides>();
                    }
                }
            }
        },
    ))
}

fn release(world: &mut World, source: Source, should_release: &dyn Fn(Entity, &str) -> bool) {
    let mut remove = Vec::new();
    let mut query = nara_ecs::query_including_disabled::<(Entity, &mut Overrides), ()>(world);
    for (entity, mut overrides) in query.iter_mut(world) {
        let matches = |key: &String, field: &AnimatedField| {
            field.source == source && should_release(entity, key)
        };
        if !overrides
            .animation
            .fields
            .iter()
            .any(|(key, field)| matches(key, field))
        {
            continue;
        }
        let Overrides { values, animation } = &mut *overrides;
        for (key, field) in animation
            .fields
            .extract_if(.., |key, field| matches(key, field))
        {
            if let Some(previous) = field.previous {
                values.insert(key, previous);
            } else {
                values.remove(&key);
            }
        }
        if animation.temporary && values.is_empty() {
            remove.push(entity);
        }
    }
    for entity in remove {
        if let Ok(mut row) = world.get_entity_mut(entity) {
            row.remove::<Overrides>();
        }
    }
}

impl Value {
    fn as_key(self, authored: &Key) -> Key {
        match self {
            Self::F32(v) => Key::F32(v),
            Self::I32(v) => Key::I64(v.into()),
            Self::U32(v) => Key::I64(v.into()),
            Self::Vec2(v) => Key::Vec2(v),
            Self::Vec3(v) if matches!(authored, Key::Color(_)) => {
                Key::Color(Color::rgba(v.x, v.y, v.z, 1.0))
            }
            Self::Vec3(v) if matches!(authored, Key::Vec4(_)) => Key::Vec4(v.extend(1.0)),
            Self::Vec3(v) => Key::Vec3(v),
            Self::Vec4(v) if matches!(authored, Key::Color(_)) => {
                Key::Color(Color::rgba(v.x, v.y, v.z, v.w))
            }
            Self::Vec4(v) => Key::Vec4(v),
            Self::Color(c) => Key::Color(c),
        }
    }

    fn encode(self, out: &mut FixedBytes<'_>) {
        match self {
            Self::F32(v) => {
                out.tag(0);
                out.f32(v);
            }
            Self::I32(v) => {
                out.tag(1);
                out.u64(v as u64);
            }
            Self::U32(v) => {
                out.tag(2);
                out.u64(v.into());
            }
            Self::Vec2(v) => {
                out.tag(3);
                out.floats(v.to_array());
            }
            Self::Vec3(v) => {
                out.tag(4);
                out.floats(v.to_array());
            }
            Self::Vec4(v) => {
                out.tag(5);
                out.floats(v.to_array());
            }
            Self::Color(c) => {
                out.tag(6);
                out.floats([c.r, c.g, c.b, c.a]);
            }
        }
    }
}

impl Overrides {
    // Presentation fields hide authored values. Only those underlying values are
    // part of the simulation, even while the renderer displays a different sample.
    fn fixed_projection(&self) -> Self {
        let mut fixed = self.clone();
        for (key, field) in fixed
            .animation
            .fields
            .extract_if(.., |_, field| field.clock != SimClock::Fixed)
        {
            if let Some(previous) = field.previous {
                fixed.values.insert(key, previous);
            } else {
                fixed.values.remove(&key);
            }
        }
        fixed
    }
}

impl FixedCheckpoint for Overrides {
    const KEY: &'static str = "nara.material-parameters.v1";

    fn fixed(&self) -> bool {
        !self.animation.temporary
            || self.values.keys().any(|key| {
                self.animation
                    .fields
                    .get(key)
                    .is_none_or(|field| field.clock == SimClock::Fixed || field.previous.is_some())
            })
    }

    fn same_fixed_state(&self, saved: &Self) -> bool {
        self.fixed_projection() == saved.fixed_projection()
    }

    fn prune(&mut self) -> bool {
        self.animation.fields.retain(|_, field| {
            field.previous = None;
            field.clock != SimClock::Fixed
        });
        self.values
            .retain(|key, _| self.animation.fields.contains_key(key));
        self.animation.temporary = true;
        !self.values.is_empty()
    }

    fn restore_missing(&self) -> Option<Self> {
        self.fixed().then(|| self.fixed_projection())
    }

    fn restore(&mut self, saved: &Self) {
        let mut restored = saved.fixed_projection();
        for (key, field) in &self.animation.fields {
            if field.clock != SimClock::Fixed {
                let previous = match restored.animation.fields.get(key) {
                    Some(saved) => saved.previous,
                    None => restored.values.get(key).copied(),
                };
                restored
                    .animation
                    .fields
                    .insert(key.clone(), AnimatedField { previous, ..*field });
                restored.values.insert(key.clone(), self.values[key]);
            }
        }
        *self = restored;
    }

    fn related(&self, _: &World, _: Entity, entities: &mut Vec<Entity>) {
        for field in self
            .animation
            .fields
            .values()
            .filter(|field| field.clock == SimClock::Fixed)
        {
            let (Source::Clip(e) | Source::Graph(e) | Source::Timeline(e) | Source::Tween(e, _)) =
                field.source;
            entities.push(e);
        }
    }

    fn encode(&self, _: &World, _: Entity, out: &mut FixedBytes<'_>) {
        let fixed = self.fixed_projection();
        out.len_prefix(fixed.values.len());
        for (key, value) in &fixed.values {
            out.text(key);
            value.encode(out);
        }
        out.flag(fixed.animation.temporary);
        out.len_prefix(fixed.animation.fields.len());
        for (key, field) in &fixed.animation.fields {
            out.text(key);
            field.source.encode(out);
            out.option(field.previous, |out, value| value.encode(out));
        }
    }
}

use nara_core::{Vec3, Vec4};
use nara_ecs::{Entity, World};
use nara_reflect::ComponentTypeId;

use super::*;
use crate::{
    Easing, KeyframeValue as Value, PreparedPropertyWrite, PropertyAppliers, PropertyKeyframe,
    player::{PropertySample, commit_properties, stage_properties},
};

struct Fixture {
    world: World,
    entity: Entity,
    bound: Bindings,
    pending: Bindings,
}

impl Fixture {
    fn new(transform: Transform) -> Self {
        let mut world = World::new();
        let entity = world.spawn(transform).id();
        Self {
            world,
            entity,
            bound: Bindings::default(),
            pending: Bindings::default(),
        }
    }

    fn pose<const N: usize>(&mut self, tracks: [(&str, Value, Value); N]) -> (Pose, [usize; N]) {
        let mut pose = PoseScratch::default().take();
        let keys = tracks.map(|(path, value, reference)| {
            let track = PropertyTrack::new(
                None,
                ComponentTypeId::new(Transform::COMPONENT_ID),
                path.parse().unwrap(),
                vec![PropertyKeyframe::new(
                    Duration::ZERO,
                    reference.clone(),
                    Easing::Linear,
                )],
            )
            .unwrap();
            let key = self
                .bound
                .bind(&mut self.pending, &self.world, self.entity, &track);
            pose.fields.insert(key, Sample::new(value, reference, None));
            key
        });
        (pose, keys)
    }

    fn fields(&self) -> BindingFields<'_> {
        self.bound
            .with_pending(&self.pending)
            .with_world(&self.world, None)
    }

    fn layer(&self, lower: &mut Pose, mut upper: Pose, mode: LayerMode) {
        lower
            .layer(&mut upper, mode, 0.5, None, self.fields())
            .unwrap();
        PoseScratch::default()
            .fold_axes(lower, self.fields())
            .unwrap();
    }

    fn commit(&mut self, pose: &Pose) -> Transform {
        let fields = self.fields();
        let mut order: Vec<_> = pose.fields.keys().copied().collect();
        order.sort_unstable_by_key(|&key| fields.field(key).key());
        let samples = order.into_iter().map(|key| {
            let field = fields.field(key);
            PropertySample {
                target: field.target,
                component: &field.component,
                path: &field.path,
                value: Cow::Borrowed(&pose.fields[&key].value),
            }
        });
        let writes = stage_properties(
            &self.world,
            samples,
            |_, target| Ok(Some(target)),
            |_| false,
        )
        .unwrap()
        .unwrap();
        assert!(commit_properties(&mut self.world, writes, false, |_| true).unwrap());
        *self.world.get::<Transform>(self.entity).unwrap()
    }
}

fn vector(x: f32, y: f32, z: f32) -> Value {
    Value::Vec3(Vec3::new(x, y, z))
}

#[test]
fn axis_layer_uses_the_lower_vector_value_and_reference() {
    for (whole, axis) in [("translation", "translation.x"), ("scale", "scale.x")] {
        let mut fixture = Fixture::new(Transform::IDENTITY);
        let (mut lower, [whole]) =
            fixture.pose([(whole, vector(10., 20., 30.), vector(6., 12., 18.))]);
        fixture.bound.commit(&mut fixture.pending);
        let (upper, [axis]) = fixture.pose([(axis, Value::F32(18.), Value::F32(10.))]);

        fixture.layer(&mut lower, upper, LayerMode::Override);

        assert!(!lower.fields.contains_key(&axis));
        let sample = &lower.fields[&whole];
        assert_eq!(sample.value, vector(14., 20., 30.));
        assert_eq!(sample.reference, vector(8., 12., 18.));
        assert!(!sample.uses_rest);
    }
}

#[test]
fn whole_layer_blends_lower_axes_and_covers_their_old_writes() {
    let mut fixture = Fixture::new(Transform {
        translation: Vec3::new(1., 2., 3.),
        ..Transform::IDENTITY
    });
    let (mut lower, [x]) = fixture.pose([("translation.x", Value::F32(10.), Value::F32(6.))]);
    fixture.bound.commit(&mut fixture.pending);
    let (upper, [whole]) =
        fixture.pose([("translation", vector(30., 40., 50.), vector(26., 32., 39.))]);
    assert!(!lower.covers(whole, fixture.fields()));

    fixture.layer(&mut lower, upper, LayerMode::Override);

    let sample = &lower.fields[&whole];
    assert_eq!(sample.value, vector(20., 21., 26.5));
    assert_eq!(sample.reference, vector(16., 17., 21.));
    assert!(sample.uses_rest);
    assert!(!lower.fields.contains_key(&x));
    assert!(lower.covers(x, fixture.fields()));
    assert_eq!(
        fixture.commit(&lower).translation,
        Vec3::new(20., 21., 26.5)
    );
}

#[test]
fn same_layer_axes_override_the_vector_using_pre_layer_channels() {
    for reverse in [false, true] {
        let mut fixture = Fixture::new(Transform::IDENTITY);
        let (mut lower, _) = fixture.pose([
            ("scale", vector(4., 6., 8.), vector(2., 3., 4.)),
            ("scale.x", Value::F32(10.), Value::F32(9.)),
        ]);
        let mut tracks = [
            ("scale", vector(2., 6., 8.), vector(1., 3., 4.)),
            ("scale.x", Value::F32(3.), Value::F32(1.)),
            ("scale.y", Value::F32(4.), Value::F32(1.)),
        ];
        if reverse {
            tracks.reverse();
        }
        let (upper, _) = fixture.pose(tracks);

        fixture.layer(&mut lower, upper, LayerMode::Additive);

        assert_eq!(fixture.commit(&lower).scale, Vec3::new(20., 15., 12.));
    }
}

#[test]
fn blends_combine_whole_vectors_and_axes_with_per_channel_coverage() {
    for crossfade in [false, true] {
        let mut fixture = Fixture::new(Transform::IDENTITY);
        let (left, [whole, x]) = fixture.pose([
            ("translation", vector(0., 9., 21.), vector(0., 9., 21.)),
            ("translation.x", Value::F32(12.), Value::F32(4.)),
        ]);
        let (middle, _) = fixture.pose([("translation.x", Value::F32(28.), Value::F32(8.))]);
        let (right, _) =
            fixture.pose([("translation", vector(50., 60., 72.), vector(20., 30., 42.))]);
        let mut inputs = vec![(0.25, left), (0.25, middle), (0.5, right)];
        let mut scratch = PoseScratch::default();
        let pose = scratch
            .blend(&mut inputs, fixture.fields(), crossfade)
            .unwrap();

        assert!(!pose.fields.contains_key(&x));
        assert_eq!(pose.fields[&whole].value, vector(35., 43., 55.));
        assert_eq!(pose.fields[&whole].reference, vector(13., 23., 35.));
    }
}

#[test]
fn layered_rotation_axes_preserve_raw_channels_when_blended_with_a_whole_quaternion() {
    let mut fixture = Fixture::new(Transform::IDENTITY);
    let identity = Value::Quat(Quat::IDENTITY);
    let (mut left, [whole]) = fixture.pose([("rotation", identity.clone(), identity.clone())]);
    let (upper, [x, w]) = fixture.pose([
        ("rotation.x", Value::F32(0.6), Value::F32(0.4)),
        ("rotation.w", Value::F32(0.5), Value::F32(0.75)),
    ]);
    fixture.layer(&mut left, upper, LayerMode::Override);
    assert!(!left.fields.contains_key(&x));
    assert!(!left.fields.contains_key(&w));
    let (right, _) = fixture.pose([("rotation", identity.clone(), identity)]);
    let mut scratch = PoseScratch::default();
    let pose = scratch
        .blend(&mut vec![(0.5, left), (0.5, right)], fixture.fields(), true)
        .unwrap();

    assert_eq!(
        pose.fields[&whole].value,
        Value::Vec4(Vec4::new(0.15, 0.0, 0.0, 0.875))
    );
    assert_eq!(
        pose.fields[&whole].reference,
        Value::Vec4(Vec4::new(0.1, 0.0, 0.0, 0.9375))
    );
}

#[test]
fn an_overlapping_rotation_axis_uses_raw_rest_channels() {
    let mut fixture = Fixture::new(Transform {
        rotation: Quat::from_xyzw(0.0, 0.0, 0.0, 2.0),
        ..Transform::IDENTITY
    });
    let identity = Value::Quat(Quat::IDENTITY);
    let (upper, [whole, _]) = fixture.pose([
        ("rotation", identity.clone(), identity),
        ("rotation.w", Value::F32(4.0), Value::F32(4.0)),
    ]);
    let mut lower = PoseScratch::default().take();

    fixture.layer(&mut lower, upper, LayerMode::Override);

    assert_eq!(lower.fields[&whole].value, Value::Vec4(Vec4::W * 3.0));
    assert_eq!(fixture.commit(&lower).rotation.w, 3.0);
}

#[test]
fn a_whole_rotation_layer_blends_from_unmodified_rest_channels_beside_a_base_axis() {
    let mut fixture = Fixture::new(Transform {
        rotation: Quat::from_xyzw(0.0, 0.0, 0.0, 2.0),
        ..Transform::IDENTITY
    });
    let (mut lower, _) = fixture.pose([("rotation.x", Value::F32(0.25), Value::F32(0.125))]);
    let before = fixture.commit(&lower).rotation;
    fixture.bound.commit(&mut fixture.pending);

    let identity = Value::Quat(Quat::IDENTITY);
    let (mut upper, [whole]) = fixture.pose([("rotation", identity.clone(), identity)]);
    let weight = 1.0 / 1024.0;
    lower
        .layer(
            &mut upper,
            LayerMode::Override,
            weight,
            None,
            fixture.fields(),
        )
        .unwrap();

    assert_eq!(before.to_array(), [0.25, 0.0, 0.0, 2.0]);
    let expected = Vec4::from(before).lerp(Vec4::W, weight as f32);
    assert_eq!(
        fixture.commit(&lower).rotation.to_array(),
        expected.to_array()
    );
    assert_eq!(
        lower.fields[&whole].reference,
        Value::Vec4(Vec4::new(0.125, 0.0, 0.0, 2.0).lerp(Vec4::W, weight as f32))
    );
}

#[test]
fn an_inactive_rotation_axis_does_not_require_rest_for_a_full_override() {
    let mut fixture = Fixture::new(Transform {
        rotation: Quat::from_xyzw(0.0, 0.0, 0.0, f32::NAN),
        ..Transform::IDENTITY
    });
    let _ = fixture.pose([("rotation.x", Value::F32(0.0), Value::F32(0.0))]);
    fixture.bound.commit(&mut fixture.pending);

    let identity = Value::Quat(Quat::IDENTITY);
    let (mut upper, [whole]) = fixture.pose([("rotation", identity.clone(), identity)]);
    assert!(fixture.fields().field(whole).rest().is_err());
    fixture
        .world
        .get_mut::<Transform>(fixture.entity)
        .unwrap()
        .rotation = Quat::from_rotation_y(0.25);
    let mut lower = PoseScratch::default().take();
    lower
        .layer(&mut upper, LayerMode::Override, 1.0, None, fixture.fields())
        .unwrap();

    assert!(!lower.fields[&whole].uses_rest);
    assert_eq!(fixture.commit(&lower).rotation, Quat::IDENTITY);
}

#[test]
fn an_axis_mixes_with_each_whole_rotation_channel() {
    let mut fixture = Fixture::new(Transform::IDENTITY);
    let a = Value::Quat(Quat::IDENTITY);
    let b = Value::Quat(Quat::from_xyzw(1.0, 0.0, 0.0, 0.0));
    let (first, [whole]) = fixture.pose([("rotation", a.clone(), a)]);
    let (second, _) = fixture.pose([("rotation", b.clone(), b)]);
    let (third, _) = fixture.pose([("rotation.x", Value::F32(0.0), Value::F32(0.0))]);
    let mut inputs = vec![(0.25, first), (0.25, second), (0.5, third)];
    let mut scratch = PoseScratch::default();
    let pose = scratch.blend(&mut inputs, fixture.fields(), false).unwrap();
    assert_eq!(
        pose.fields[&whole].value,
        Value::Vec4(Vec4::new(0.25, 0.0, 0.0, 0.5))
    );
}

#[test]
fn write_only_prepared_property_accepts_full_override_without_restoration() {
    const COMPONENT: &str = "test.WriteOnly";
    let mut fixture = Fixture::new(Transform::IDENTITY);
    let mut appliers = PropertyAppliers::default();
    appliers.register_prepared(
        COMPONENT,
        |_, target, path, value| {
            let Value::F32(x) = *value else {
                return Err(PropertyAnimationError::WrongValue(path.clone()));
            };
            Ok(PreparedPropertyWrite::Ready(Box::new(move |world| {
                world.get_mut::<Transform>(target).unwrap().translation.x = x;
            })))
        },
        |_, _, _| Ok(true),
    );
    fixture.world.insert_resource(appliers);
    let track = PropertyTrack::new(
        None,
        ComponentTypeId::new(COMPONENT),
        "x".parse().unwrap(),
        vec![PropertyKeyframe::new(
            Duration::ZERO,
            Value::F32(2.),
            Easing::Linear,
        )],
    )
    .unwrap();
    let key = fixture
        .bound
        .bind(&mut fixture.pending, &fixture.world, fixture.entity, &track);
    let layer = |mode, weight| {
        let mut scratch = PoseScratch::default();
        let mut lower = scratch.take();
        let mut upper = scratch.take();
        upper
            .fields
            .insert(key, Sample::new(Value::F32(8.), Value::F32(2.), None));
        lower.layer(&mut upper, mode, weight, None, fixture.fields())?;
        Ok::<_, AnimationGraphError>(lower)
    };

    for (mode, weight) in [(LayerMode::Override, 0.5), (LayerMode::Additive, 1.0)] {
        assert!(matches!(
            layer(mode, weight),
            Err(AnimationGraphError::MissingRestPose { .. })
        ));
    }
    let pose = layer(LayerMode::Override, 1.0).unwrap();
    assert!(!pose.fields[&key].uses_rest);
    assert_eq!(pose.fields[&key].reference, Value::F32(2.));
    assert_eq!(fixture.commit(&pose).translation.x, 8.);
}

#[test]
fn a_registered_3d_reader_supplies_the_rest_for_a_whole_rotation_layer() {
    let mut fixture = Fixture::new(Transform::IDENTITY);
    let mut appliers = PropertyAppliers::default();
    appliers.register_prepared_with_rest(
        Transform::COMPONENT_ID,
        |_, _, _, _| Ok(PreparedPropertyWrite::Unhandled),
        |_, _, _| Ok(true),
        |_, _, _, _| Ok(Some(Value::Quat(Quat::from_rotation_y(0.8)))),
    );
    fixture.world.insert_resource(appliers);
    let identity = Value::Quat(Quat::IDENTITY);
    let (upper, _) = fixture.pose([("rotation", identity.clone(), identity)]);
    let mut lower = PoseScratch::default().take();
    fixture.layer(&mut lower, upper, LayerMode::Override);

    assert!(
        fixture
            .commit(&lower)
            .rotation
            .abs_diff_eq(Quat::from_rotation_y(0.4), 1e-6)
    );
}

#[test]
fn rotation_rest_projects_the_original_transform_for_either_authored_kind() {
    let orientation = Quat::from_rotation_y(0.4);
    let raw = Vec4::from(orientation) * 2.0;
    let raw_values = [(raw, orientation), (Vec4::ZERO, Quat::IDENTITY)];
    let end = Quat::from_rotation_x(1.0);
    for (raw, orientation) in raw_values {
        for quat_first in [false, true] {
            let mut fixture = Fixture::new(Transform {
                rotation: Quat::from_array(raw.to_array()),
                ..Transform::IDENTITY
            });
            let mut authored = [Value::Vec4(Vec4::from(end)), Value::Quat(end)];
            if quat_first {
                authored.reverse();
            }
            let [first, second] = authored;
            let (first, [key]) = fixture.pose([("rotation", first.clone(), first)]);
            let mut empty = PoseScratch::default().take();
            fixture.layer(&mut empty, first, LayerMode::Override);
            fixture.bound.commit(&mut fixture.pending);
            fixture
                .world
                .get_mut::<Transform>(fixture.entity)
                .unwrap()
                .rotation = end;

            let (upper, [same_key]) = fixture.pose([("rotation", second.clone(), second.clone())]);
            assert_eq!(key, same_key);
            assert_eq!(
                fixture.fields().field(key).rest().unwrap(),
                &Value::Vec4(raw)
            );
            let mut lower = PoseScratch::default().take();
            fixture.layer(&mut lower, upper, LayerMode::Override);
            let sample = &lower.fields[&key];

            let expected = match second {
                Value::Vec4(end) => Value::Vec4(raw.lerp(end, 0.5)),
                Value::Quat(end) => Value::Quat(orientation.slerp(end, 0.5).normalize()),
                _ => unreachable!(),
            };
            let near = |actual: &Value| match (actual, &expected) {
                (Value::Vec4(actual), Value::Vec4(expected)) => actual.abs_diff_eq(*expected, 1e-6),
                (Value::Quat(actual), Value::Quat(expected)) => {
                    actual.dot(*expected).abs() > 1.0 - 1e-6
                }
                _ => false,
            };
            assert!(near(&sample.value));
            assert!(near(&sample.reference));
            assert!(sample.uses_rest);
        }
    }
}

#[test]
fn crossfade_orders_rotation_values_and_references_while_blend_stays_weighted() {
    let mut fixture = Fixture::new(Transform::IDENTITY);
    let rotations = [
        Quat::IDENTITY,
        Quat::from_rotation_x(2.0),
        Quat::from_rotation_y(2.4),
    ];
    let references = [rotations[2], rotations[0], rotations[1]];
    let weights = [0.2, 0.3, 0.5];
    let mut scratch = PoseScratch::default();
    for crossfade in [false, true] {
        let mut inputs: Vec<_> = (0..3)
            .map(|i| {
                let (pose, _) = fixture.pose([(
                    "rotation",
                    Value::Quat(rotations[i]),
                    Value::Quat(references[i]),
                )]);
                (weights[i], pose)
            })
            .collect();
        let pose = scratch
            .blend(&mut inputs, fixture.fields(), crossfade)
            .unwrap();
        let sample = &pose.fields[&0];
        for ([a, b, c], actual) in [(rotations, &sample.value), (references, &sample.reference)] {
            let expected = if crossfade {
                a.slerp(b, 0.6).normalize().slerp(c, 0.5).normalize()
            } else {
                (a * 0.2 + b * 0.3 + c * 0.5).normalize()
            };
            let Value::Quat(actual) = actual else {
                panic!("expected a quaternion")
            };
            assert!(actual.dot(expected).abs() > 1.0 - 1e-6);
        }
    }
}

impl Pose {
    fn layer(
        &mut self,
        overlay: &mut Self,
        mode: LayerMode,
        weight: f64,
        mask: Option<&BoneMask>,
        fields: BindingFields<'_>,
    ) -> Result<(), AnimationGraphError> {
        self.layer_with_skeletal_mask(
            overlay,
            mode,
            weight,
            mask,
            #[cfg(feature = "skeletal-3d")]
            SkeletalLayer::default(),
            fields,
        )
    }
}

#[cfg(feature = "skeletal-3d")]
#[test]
fn skeletal_blending_clears_recycled_references_outside_additive_layers() {
    use afterpose::Transform as Local;
    let mut scratch = PoseScratch::default();
    let rest = std::sync::Arc::<[Local]>::from([Local::IDENTITY]);
    for additive in [true, false, true] {
        let mut inputs = [1., 3.].map(|x| {
            let mut pose = scratch.take();
            let mut output = scratch.take_skeletal(rest.clone());
            let mut local = Local::IDENTITY;
            local.translation.x = x;
            output.locals = vec![local];
            output.scalars = vec![x];
            output.ref_locals.clear();
            output.ref_scalars.clear();
            if additive {
                output.ref_locals.push(local);
                output.ref_scalars.push(x + 2.);
            }
            pose.skeletal = Some(output);
            (0.5, pose)
        });
        let output = scratch.blend_skeletal(&mut inputs).unwrap().unwrap();
        assert_eq!(output.locals[0].translation.x, 2.);
        assert_eq!(output.scalars, [2.]);
        if additive {
            assert_eq!(output.ref_locals[0].translation.x, 2.);
            assert_eq!(output.ref_scalars, [4.]);
        } else {
            assert!(output.ref_locals.is_empty());
            assert!(output.ref_scalars.is_empty());
        }
        scratch.recycle_skeletal(output);
        for (_, pose) in inputs {
            scratch.recycle(pose);
        }
    }
}

#[test]
fn full_override_accepts_active_axes_without_rest_in_either_binding_order() {
    for reverse in [false, true] {
        let mut fixture = Fixture::new(Transform {
            rotation: Quat::from_array([f32::NAN; 4]),
            ..Transform::IDENTITY
        });
        let mut tracks = [
            (
                "rotation",
                Value::Quat(Quat::IDENTITY),
                Value::Quat(Quat::IDENTITY),
            ),
            ("rotation.x", Value::F32(0.25), Value::F32(0.)),
        ];
        if reverse {
            tracks.reverse();
        }
        let (mut upper, keys) = fixture.pose(tracks);
        let mut lower = PoseScratch::default().take();
        lower
            .layer(&mut upper, LayerMode::Override, 1., None, fixture.fields())
            .unwrap();
        assert_eq!(
            lower.fields[&keys[usize::from(!reverse)]].value,
            Value::F32(0.25)
        );
    }
}

#[test]
fn missing_rest_errors_follow_binding_order() {
    let mut fixture = Fixture::new(Transform::IDENTITY);
    fixture
        .world
        .entity_mut(fixture.entity)
        .remove::<Transform>();
    let (mut upper, keys) = fixture.pose([
        ("translation.y", Value::F32(1.), Value::F32(0.)),
        ("scale.x", Value::F32(1.), Value::F32(0.)),
    ]);
    let mut lower = PoseScratch::default().take();
    let err = lower
        .layer(&mut upper, LayerMode::Additive, 1., None, fixture.fields())
        .unwrap_err();
    assert!(
        matches!(err,AnimationGraphError::MissingRestPose {path,..} if path == fixture.fields().field(keys[0]).path)
    );
}

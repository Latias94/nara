use super::*;
use crate::{EditorDocument, EditorRegistry};
use nara_reflect::{ComponentFloat, ComponentSchemaCatalog};
use nara_scene::authoring::SceneEntity;

fn fixture() -> (EditorSession, EntityUuid) {
    let document = "ad618efb-de6a-456f-8ff1-9230883c3bc4".parse().unwrap();
    let entity = "ec365935-9145-490d-b8e6-c2f82c0fa2dd".parse().unwrap();
    let mut scene = SceneDocument::new(document);
    scene.entities.push(SceneEntity::new(entity, "Origin"));
    let registry = EditorRegistry::new(
        [Transform3d::type_schema().unwrap()],
        ComponentSchemaCatalog::default(),
    )
    .unwrap();
    (
        EditorSession::new(EditorDocument::new(scene).unwrap(), registry),
        entity,
    )
}

#[test]
fn mixed_proposals_preview_and_commit_as_one_human_edit() {
    let (mut session, entity) = fixture();
    let before = session.document().scene().clone();
    let revision = session.revision();
    let component = ComponentTypeId::new(Transform3d::COMPONENT_ID);
    let pose = Transform3d::from_translation(Vec3::new(2.0, 3.0, 4.0));
    let batch = SpatialProposalBatch::new(
        &session,
        vec![
            TypedFieldProposal::Transform3d {
                entity,
                value: pose,
            },
            TypedFieldProposal::Field {
                entity,
                component,
                path: ComponentFieldPath::from_fields(["translation", "x"]),
                value: ComponentValue::F64(ComponentFloat::new(5.0).unwrap()),
            },
        ],
    );
    let staged = batch.preview(&session).unwrap().unwrap();
    assert_eq!(session.document().scene(), &before);
    assert_eq!(session.revision(), revision);
    assert!(!session.can_undo());
    assert_eq!(
        staged.entities[0]
            .typed::<Transform3d>()
            .unwrap()
            .unwrap()
            .translation,
        Vec3::new(5.0, 3.0, 4.0)
    );
    let mut human = session.snapshot_for_background().unwrap();
    human.apply(batch.command(&human).unwrap()).unwrap();
    assert!(batch.commit(&mut session).unwrap());
    assert_eq!(session.preview_scene(), human.preview_scene());
    assert_eq!(session.preview_scene(), &staged);
    assert!(session.undo().unwrap());
    assert_eq!(session.document().scene(), &before);
    assert!(!session.can_undo());
    assert!(matches!(
        batch.commit(&mut session),
        Err(EditorError::StaleDocumentRevision)
    ));
    assert!(session.redo().unwrap());
    assert_eq!(session.preview_scene(), &staged);
}

#[test]
fn failed_schema_admission_does_not_publish_even_the_valid_prefix() {
    let (mut session, entity) = fixture();
    let before = session.document().scene().clone();
    let batch = SpatialProposalBatch::new(
        &session,
        vec![
            TypedFieldProposal::Transform3d {
                entity,
                value: Transform3d::IDENTITY,
            },
            TypedFieldProposal::Field {
                entity,
                component: ComponentTypeId::new(Transform3d::COMPONENT_ID),
                path: ComponentFieldPath::from_fields(["scale"]),
                value: ComponentValue::String("not a vector".into()),
            },
        ],
    );
    assert!(batch.preview(&session).is_err());
    assert!(batch.commit(&mut session).is_err());
    assert_eq!(session.document().scene(), &before);
    assert_eq!(session.revision(), batch.revision);
    assert!(!session.can_undo());
}

#[test]
fn path_asset_reference_rejects_the_entire_preview_and_commit() {
    use nara_reflect::{
        AssetReferenceDemand, ComponentCapability, ComponentFieldId, ComponentFieldSchema,
        ComponentSchema, ComponentSchemaVersion, ComponentValueShape,
    };

    let (session, entity) = fixture();
    let mut scene = session.document().scene().clone();
    let component = ComponentTypeId::new("test.Image");
    let path = ComponentFieldPath::from_fields(["texture"]);
    let schema = ComponentSchema::new(component.clone(), "Image", ComponentSchemaVersion::ONE)
        .with_capabilities(ComponentCapability::SCENE_AUTHORING)
        .with_fields([ComponentFieldSchema::required(
            ComponentFieldId::new("texture"),
            "Texture",
            path.clone(),
            ComponentValueShape::AssetRef {
                demand: AssetReferenceDemand::Immediate,
            },
        )
        .with_capabilities([
            ComponentCapability::Scene,
            ComponentCapability::Inspect,
            ComponentCapability::Edit,
            ComponentCapability::AssetRef,
        ])]);
    let asset = "f7824517-42b5-4c33-bec1-31b32c2d9a0e".parse().unwrap();
    scene.entities[0].components.insert(
        component.clone(),
        SceneComponent::known(
            ComponentSchemaVersion::ONE,
            ComponentValue::map([("texture", ComponentValue::AssetReference(asset))]),
        ),
    );
    let registry = EditorRegistry::new(
        [Transform3d::type_schema().unwrap(), schema],
        ComponentSchemaCatalog::default(),
    )
    .unwrap();
    let mut session = EditorSession::new(EditorDocument::new(scene.clone()).unwrap(), registry);
    let locator = ComponentValue::map([
        ("kind", ComponentValue::String("path".into())),
        ("value", ComponentValue::String("textures/image.png".into())),
    ]);
    let batch = SpatialProposalBatch::new(
        &session,
        vec![
            TypedFieldProposal::Transform3d {
                entity,
                value: Transform3d::from_translation(Vec3::X),
            },
            TypedFieldProposal::Field {
                entity,
                component,
                path,
                value: locator,
            },
        ],
    );
    assert!(matches!(
        batch.preview(&session),
        Err(EditorError::NonCompactAssetReference(_))
    ));
    assert!(matches!(
        batch.commit(&mut session),
        Err(EditorError::NonCompactAssetReference(_))
    ));
    let mut raw = batch.clone();
    let TypedFieldProposal::Field { value, .. } = &mut raw.proposals[1] else {
        unreachable!()
    };
    *value = ComponentValue::String("textures/image.png".into());
    assert!(raw.preview(&session).is_err());
    assert!(raw.commit(&mut session).is_err());
    assert_eq!(session.document().scene(), &scene);
    assert_eq!(session.revision(), batch.revision);
    assert!(!session.can_undo() && !session.can_redo());
}

#[test]
fn wire_boxes_emit_only_unique_nonzero_edges() {
    for (extents, expected) in [
        (Vec3::ONE, 12),
        (Vec3::new(1.0, 1.0, 0.0), 4),
        (Vec3::X, 1),
        (Vec3::ZERO, 0),
    ] {
        let mut lines = Vec::new();
        SpatialDiffPrimitive::Bounds {
            before: None,
            after: Some(SpatialDiffBounds::AxisAligned(
                Aabb3d::new(Vec3::ZERO, extents).unwrap(),
            )),
            status: SpatialDiffStatus::Added,
        }
        .append_lines(&mut lines);
        assert_eq!(lines.len(), expected);
        for (index, &(from, to, _)) in lines.iter().enumerate() {
            assert_ne!(from, to);
            assert!(!lines[..index].iter().any(
                |&(start, end, _)| (start == from && end == to) || (start == to && end == from)
            ));
        }
    }
}

#[test]
fn geometry_preserves_view_key_bounds_displacement_and_anchor() {
    let before = SpatialDiffBounds::AxisAligned(Aabb3d::new(-Vec3::ONE, Vec3::ONE).unwrap());
    let offset = Vec3::new(3.0, 4.0, 5.0);
    let after = SpatialDiffBounds::Oriented {
        center: offset,
        half_extents: Vec3::new(2.0, 1.0, 0.5),
        rotation: Quat::from_rotation_z(std::f32::consts::FRAC_PI_2),
    };
    let packet = SpatialDiffOverlayPacket {
        view: RenderViewId(97),
        primitives: vec![
            SpatialDiffPrimitive::Bounds {
                before: Some(before),
                after: Some(after),
                status: SpatialDiffStatus::Moved,
            },
            SpatialDiffPrimitive::Displacement {
                from: Vec3::ZERO,
                to: offset,
                status: SpatialDiffStatus::Moved,
            },
            SpatialDiffPrimitive::Anchor {
                point: offset,
                radius: 0.25,
                status: SpatialDiffStatus::Conflict,
            },
            SpatialDiffPrimitive::Anchor {
                point: offset,
                radius: f32::NAN,
                status: SpatialDiffStatus::Conflict,
            },
        ],
    };
    let (view, lines) = packet.into_lines();
    assert_eq!(view, RenderViewId(97));
    assert_eq!(lines.len(), 24 + 5 + 3);
    assert_eq!(
        lines[0],
        (
            -Vec3::ONE,
            Vec3::new(1.0, -1.0, -1.0),
            SpatialDiffStatus::Moved.color(0.5)
        )
    );
    assert!((lines[12].0 - (offset + Vec3::new(1.0, -2.0, -0.5))).length() < 1e-5);
    assert_eq!((lines[24].0, lines[24].1), (Vec3::ZERO, offset));
    assert_eq!(
        (lines[29].0, lines[29].1),
        (offset - Vec3::X * 0.25, offset + Vec3::X * 0.25)
    );
}

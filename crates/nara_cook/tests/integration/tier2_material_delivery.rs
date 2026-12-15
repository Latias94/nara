use std::{fs, path::Path};

use nara_asset::{
    AssetProductRef, ImportedBundle, ImportedProduct, NpakEntryKind,
    cooked::NpakArchive,
    image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat, SamplerDescriptor},
    model::{
        Material3dAsset, Material3dDescriptor, MeshAsset, MeshAttributes, ModelAsset, ModelNode,
        ModelPrimitive, TextureBinding3d, TextureUvSet,
    },
};
use nara_cook::{
    delivery::{DeliveryError, DeliveryReport, cook_project_with_importers, default_importers},
    process::ProjectTrust,
};
use nara_core::{Affine3A, Vec2, Vec3};

const MODEL: &str = "0193a100-1111-7000-8000-000000000271";
const IMAGE: &str = "0193a100-1111-7000-8000-000000000272";

#[test]
fn delivery_validates_image_kind_presence_and_uvs_for_each_tier2_slot() {
    let project = tempfile::tempdir().unwrap();
    let path = project.path();
    let (mesh, material, image) = fixture(path);
    for (index, slot) in [
        "transmission",
        "thickness",
        "subsurface",
        "anisotropy",
        "height",
    ]
    .into_iter()
    .enumerate()
    {
        let texture = Some(TextureBinding3d {
            texture: image.into(),
            sampler: SamplerDescriptor::LINEAR_CLAMP,
            uv_set: TextureUvSet::Uv1,
            uv_transform: Default::default(),
        });
        let mut descriptor = Material3dDescriptor::default();
        *match index {
            0 => &mut descriptor.transmission_texture,
            1 => &mut descriptor.thickness_texture,
            2 => &mut descriptor.subsurface_texture,
            3 => &mut descriptor.anisotropy_texture,
            _ => &mut descriptor.height_texture,
        } = texture;
        let cook = |has_uv, image_kind| {
            // The source bytes participate in cache identity, so each scenario exercises
            // the Cook path with exactly one populated Tier-2 slot.
            fs::write(
                path.join("assets/model.fixture"),
                format!("{slot}:{has_uv}"),
            )
            .unwrap();
            fs::write(path.join("assets/image.fixture"), format!("{image_kind:?}")).unwrap();
            cook_fixture(path, mesh, material, descriptor.clone(), has_uv, image_kind)
        };
        let error = cook(false, NpakEntryKind::Image).unwrap_err();
        assert!(
            error.to_string().contains(&format!(
                "mesh {mesh} lacks UV set 1 required by material {material}"
            )),
            "{slot}: {error}"
        );
        let error = cook(true, NpakEntryKind::Raw).unwrap_err();
        assert!(
            matches!(error.root_error(), DeliveryError::WrongProductKind { owner, reference, expected: NpakEntryKind::Image, actual: NpakEntryKind::Raw } if *owner == material && *reference == image),
            "{slot}: {error}"
        );
        let report = cook(true, NpakEntryKind::Image).unwrap();
        let archive = NpakArchive::open(path.join(report.archive)).unwrap();
        let bytes = archive
            .read_product_kind(material, NpakEntryKind::Material3d)
            .unwrap();
        let baked = Material3dAsset::from_cooked(&bytes).unwrap();
        assert_eq!(baked.descriptor(), &descriptor);
        assert!(baked.dependencies().eq([(image, NpakEntryKind::Image)]));
        assert!(
            !archive
                .read_product_kind(image, NpakEntryKind::Image)
                .unwrap()
                .is_empty()
        );
        fs::remove_file(path.join("assets/image.fixture")).unwrap();
        fs::remove_file(path.join("assets/image.fixture.meta")).unwrap();
        let error = cook_fixture(
            path,
            mesh,
            material,
            descriptor.clone(),
            true,
            NpakEntryKind::Image,
        )
        .unwrap_err();
        assert!(
            matches!(error.root_error(), DeliveryError::MissingProduct { owner: Some(owner), reference, .. }
            if *owner == material && *reference == image),
            "{slot}: {error}"
        );
        fs::write(
            path.join("assets/image.fixture.meta"),
            sidecar("image", IMAGE),
        )
        .unwrap();
    }
}

fn fixture(path: &Path) -> (AssetProductRef, AssetProductRef, AssetProductRef) {
    fs::create_dir(path.join("assets")).unwrap();
    fs::write(
        path.join("nara.toml"),
        format!(
            "[project]\nname='Tier-2 fixture'\nversion='0.1.0'\n[delivery]\nassets=['{MODEL}']\n"
        ),
    )
    .unwrap();
    for (stem, id) in [("model", MODEL), ("image", IMAGE)] {
        fs::write(
            path.join(format!("assets/{stem}.fixture.meta")),
            sidecar(stem, id),
        )
        .unwrap();
    }
    let id = MODEL.parse().unwrap();
    (
        AssetProductRef::named(id, "mesh").unwrap(),
        AssetProductRef::named(id, "material").unwrap(),
        AssetProductRef::primary(IMAGE.parse().unwrap()),
    )
}

fn sidecar(stem: &str, id: &str) -> String {
    format!(r#"AssetMeta(id: "{id}", importer: "fixture.{stem}", settings: ())"#)
}

fn cook_fixture(
    path: &Path,
    mesh: AssetProductRef,
    material: AssetProductRef,
    descriptor: Material3dDescriptor,
    has_uv: bool,
    image_kind: NpakEntryKind,
) -> Result<DeliveryReport, DeliveryError> {
    let mut importers = default_importers().unwrap();
    importers
        .register_adapter("fixture.image", "1", move |_, ctx| {
            let bytes = if image_kind == NpakEntryKind::Image {
                ImageAsset::new(
                    ImageExtent::new(1, 1),
                    ImageFormat::Rgba8,
                    ImageColorSpace::Linear,
                    vec![255; 4],
                )
                .unwrap()
                .encode_cooked()
                .unwrap()
            } else {
                vec![0]
            };
            Ok(ImportedBundle::primary_only(
                ctx.source_id(),
                image_kind,
                bytes,
                Vec::new(),
            ))
        })
        .unwrap();
    importers
        .register_adapter("fixture.model", "1", move |_, ctx| {
            let mesh_asset = MeshAsset::new(
                vec![Vec3::ZERO, Vec3::X, Vec3::Y],
                vec![0u32, 1, 2],
                MeshAttributes {
                    tex_coords_1: has_uv.then(|| vec![Vec2::ZERO, Vec2::X, Vec2::Y]),
                    ..Default::default()
                },
            )
            .unwrap();
            let material_asset = Material3dAsset::new(descriptor.clone()).unwrap();
            let model = ModelAsset::new(vec![ModelNode {
                id: MODEL.parse().unwrap(),
                name: "Triangle".into(),
                parent: None,
                local_transform: Affine3A::IDENTITY,
                primitives: vec![ModelPrimitive {
                    mesh,
                    material: Some(material),
                }],
                skin: None,
                morph_weights: None,
                camera: None,
                light: None,
            }])
            .unwrap();
            ImportedBundle::new(
                ImportedProduct::new(
                    AssetProductRef::primary(ctx.source_id()),
                    NpakEntryKind::Model,
                    model.encode_cooked().unwrap(),
                    Vec::new(),
                ),
                vec![
                    ImportedProduct::new(
                        mesh,
                        NpakEntryKind::Mesh,
                        mesh_asset.encode_cooked().unwrap(),
                        Vec::new(),
                    ),
                    ImportedProduct::new(
                        material,
                        NpakEntryKind::Material3d,
                        material_asset.encode_cooked().unwrap(),
                        Vec::new(),
                    ),
                ],
            )
        })
        .unwrap();
    cook_project_with_importers(path, ProjectTrust::Untrusted, importers, || false, |_| {})
}

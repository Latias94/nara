//! Cook or export the PBR demo with a project-side importer adapter.

use std::{error::Error, ffi::OsStr, fs, io, path::PathBuf, time::Duration};

#[path = "support/pbr_fixture_manifest.rs"]
mod pbr_fixture_manifest;

use nara_animation::{
    Easing, KeyframeValue, PropertyAnimationClip, PropertyKeyframe, PropertyPlaybackMode,
    PropertyTrack,
};
use nara_asset::{
    AssetProductRef, ImportContext, ImportError, ImportedBundle, ImportedProduct, NpakEntryKind,
    image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat, SamplerDescriptor},
    model::{
        Material3dAsset, Material3dDescriptor, MeshAsset, MeshAttributes, ModelAsset, ModelNode,
        ModelPrimitive, ModelSkin, SkeletonAsset, SkeletonJoint, TextureBinding3d, TextureUvSet,
        VertexSkin,
    },
};
use nara_cook::cargo::BuildEvent;
use nara_cook::{
    delivery::{
        ExportOptions, cook_project_with_importers, default_importers,
        export_project_for_target_with_importers,
    },
    process::ProjectTrust,
};
use nara_core::{Affine3A, Vec2, Vec3};
use nara_reflect::{ComponentFieldPath, ComponentTypeId};

const FIXTURE_ID: &str = "c5d71085-21ca-49da-9f43-b059e2a9550d";
const IMPORTER: &str = "example.skinned-quad";

fn main() -> Result<(), Box<dyn Error>> {
    const USAGE: &str = "usage: cook_pbr_fixture <output.npak> | --export <output-directory>";
    let mut args = std::env::args_os().skip(1);
    let first = args.next().ok_or(USAGE)?;
    let export = first == OsStr::new("--export");
    let destination = PathBuf::from(if export {
        args.next().ok_or(USAGE)?
    } else {
        first
    });
    if args.next().is_some() {
        return Err(USAGE.into());
    }
    let project = tempfile::tempdir()?;
    fs::write(
        project.path().join("nara.toml"),
        format!(
            "[project]\nname = 'PBR fixture'\nversion = '0.1.0'\n[delivery]\nassets = ['{FIXTURE_ID}']\n"
        ),
    )?;
    let assets = project.path().join("assets");
    fs::create_dir(&assets)?;
    fs::write(
        assets.join("quad.json"),
        br#"{"half_size":[0.66,0.65],"color":[255,80,24,255],"travel":[1.55,0,0]}"#,
    )?;
    fs::write(
        assets.join("quad.json.meta"),
        format!(r#"AssetMeta(id: "{FIXTURE_ID}", importer: "{IMPORTER}", settings: ())"#),
    )?;

    let mut importers = default_importers()?;
    importers.register_limited_path_independent_adapter(IMPORTER, "1", 4096, import_quad)?;
    if export {
        pbr_fixture_manifest::write(project.path(), &["render-2d", "scene-cooked"])?;
        let report = export_project_for_target_with_importers(
            project.path(),
            &destination,
            ExportOptions::default(),
            ProjectTrust::Trusted,
            importers,
            || false,
            |event| match event {
                BuildEvent::Output(line) => eprintln!("{}", line.text),
                BuildEvent::Diagnostic { diagnostic, .. } => {
                    if let Some(rendered) = diagnostic.rendered {
                        eprint!("{rendered}");
                    } else {
                        eprintln!("{}: {}", diagnostic.level, diagnostic.message);
                    }
                }
            },
        )?;
        println!(
            "Exported {} products ({} bytes) to {}",
            report.assets,
            report.bytes,
            destination.display()
        );
        return Ok(());
    }

    let report = cook_project_with_importers(
        project.path(),
        ProjectTrust::Untrusted,
        importers,
        || false,
        |_| {},
    )?;
    let parent = destination
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    io::copy(
        &mut fs::File::open(&report.archive)?,
        temporary.as_file_mut(),
    )?;
    temporary.persist_noclobber(&destination)?;
    println!(
        "Cooked {} products ({} bytes) to {}",
        report.assets,
        report.bytes,
        destination.display()
    );
    Ok(())
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Quad {
    half_size: [f32; 2],
    color: [u8; 4],
    travel: [f32; 3],
}

fn import_quad(bytes: &[u8], context: &ImportContext<'_>) -> Result<ImportedBundle, ImportError> {
    let quad: Quad = serde_json::from_slice(bytes).map_err(ImportError::adapter)?;
    let [x, y] = quad.half_size;
    if x <= 0.0 || y <= 0.0 {
        return Err(ImportError::adapter("quad half sizes must be positive"));
    }
    let mesh_ref = context.named_subproduct("quad.mesh")?;
    let material_ref = context.named_subproduct("quad.material")?;
    let image_ref = context.named_subproduct("quad.albedo")?;
    let skeleton_ref = context.named_subproduct("quad.skeleton")?;
    let rest_ref = context.named_subproduct("quad.rest")?;
    let animation_ref = context.named_subproduct("quad.translation")?;
    let model = ModelAsset::with_animations(
        vec![
            ModelNode {
                id: "c5d71085-21ca-49da-9f43-b059e2a9550e"
                    .parse()
                    .map_err(ImportError::adapter)?,
                name: "Skinned quad".into(),
                parent: None,
                local_transform: Affine3A::IDENTITY,
                primitives: vec![ModelPrimitive {
                    mesh: mesh_ref,
                    material: Some(material_ref),
                }],
                skin: Some(ModelSkin {
                    skeleton: skeleton_ref,
                    joints: vec![1],
                }),
                morph_weights: None,
                camera: None,
                light: None,
            },
            ModelNode {
                id: "c5d71085-21ca-49da-9f43-b059e2a9550f"
                    .parse()
                    .map_err(ImportError::adapter)?,
                name: "Quad joint".into(),
                parent: Some(0),
                local_transform: Affine3A::IDENTITY,
                primitives: Vec::new(),
                skin: None,
                morph_weights: None,
                camera: None,
                light: None,
            },
        ],
        vec![rest_ref, animation_ref],
    )
    .map_err(ImportError::adapter)?;
    let mesh = MeshAsset::new(
        vec![
            Vec3::new(-x, -y, 0.0),
            Vec3::new(x, -y, 0.0),
            Vec3::new(x, y, 0.0),
            Vec3::new(-x, y, 0.0),
        ],
        vec![0, 1, 2, 0, 2, 3],
        MeshAttributes {
            normals: Some(vec![Vec3::Z; 4]),
            tex_coords_0: Some(vec![Vec2::Y, Vec2::ONE, Vec2::X, Vec2::ZERO]),
            skin: Some(vec![
                VertexSkin {
                    joints: [0; 4],
                    weights: [1.0, 0.0, 0.0, 0.0]
                };
                4
            ]),
            ..Default::default()
        },
    )
    .map_err(ImportError::adapter)?;
    let skeleton = SkeletonAsset::new(vec![SkeletonJoint {
        name: "Quad joint".into(),
        parent: None,
        local_transform: Affine3A::IDENTITY,
        inverse_bind: Affine3A::IDENTITY,
    }])
    .map_err(ImportError::adapter)?;
    mesh.validate_skin(&skeleton)
        .map_err(ImportError::adapter)?;
    let image = ImageAsset::new(
        ImageExtent::new(1, 1),
        ImageFormat::Rgba8,
        ImageColorSpace::Srgb,
        quad.color.to_vec(),
    )
    .map_err(ImportError::adapter)?;
    let texture = TextureBinding3d {
        texture: (image_ref).into(),
        sampler: SamplerDescriptor::NEAREST_CLAMP,
        uv_set: TextureUvSet::Uv0,
        uv_transform: Default::default(),
    };
    let material = Material3dAsset::new(Material3dDescriptor {
        emissive: nara_core::LinearRgb::splat(1.6),
        base_color_texture: Some(texture.clone()),
        emissive_texture: Some(texture),
        double_sided: true,
        ..Default::default()
    })
    .map_err(ImportError::adapter)?;
    let duration = Duration::from_millis(60);
    let translation = |keys| {
        PropertyTrack::new(
            None,
            ComponentTypeId::new("nara.Transform3d"),
            ComponentFieldPath::from_fields(["translation"]),
            keys,
        )
    };
    let origin = PropertyKeyframe::new(
        Duration::ZERO,
        KeyframeValue::Vec3(Vec3::ZERO),
        Easing::Linear,
    );
    let rest_track = translation(vec![origin.clone()]).map_err(ImportError::adapter)?;
    let rest = PropertyAnimationClip::new(
        duration,
        PropertyPlaybackMode::Loop,
        vec![rest_track],
        Vec::new(),
    )
    .map_err(ImportError::adapter)?;
    let track = translation(vec![
        origin,
        PropertyKeyframe::new(
            duration,
            KeyframeValue::Vec3(Vec3::from_array(quad.travel)),
            Easing::Linear,
        ),
    ])
    .map_err(ImportError::adapter)?;
    let animation = PropertyAnimationClip::new(
        duration,
        PropertyPlaybackMode::Once,
        vec![track],
        Vec::new(),
    )
    .map_err(ImportError::adapter)?;

    ImportedBundle::new(
        ImportedProduct::new(
            AssetProductRef::primary(context.source_id()),
            NpakEntryKind::Model,
            model.encode_cooked().map_err(ImportError::adapter)?,
            model
                .dependencies()
                .map(|(reference, _)| reference)
                .collect(),
        ),
        vec![
            ImportedProduct::new(
                mesh_ref,
                NpakEntryKind::Mesh,
                mesh.encode_cooked().map_err(ImportError::adapter)?,
                Vec::new(),
            ),
            ImportedProduct::new(
                material_ref,
                NpakEntryKind::Material3d,
                material.encode_cooked().map_err(ImportError::adapter)?,
                vec![image_ref],
            ),
            ImportedProduct::new(
                image_ref,
                NpakEntryKind::Image,
                image.encode_cooked().map_err(ImportError::adapter)?,
                Vec::new(),
            ),
            ImportedProduct::new(
                skeleton_ref,
                NpakEntryKind::Skeleton,
                skeleton.encode_cooked().map_err(ImportError::adapter)?,
                Vec::new(),
            ),
            ImportedProduct::new(
                rest_ref,
                NpakEntryKind::PropertyAnimation,
                rest.encode_cooked().map_err(ImportError::adapter)?,
                Vec::new(),
            ),
            ImportedProduct::new(
                animation_ref,
                NpakEntryKind::PropertyAnimation,
                animation.encode_cooked().map_err(ImportError::adapter)?,
                Vec::new(),
            ),
        ],
    )
}

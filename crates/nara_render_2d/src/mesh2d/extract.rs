use nara_app::{App, CoreStage, PluginError};
use nara_asset::{AssetSlotRevision, Assets};
use nara_core::Affine2;
use nara_ecs::{Entity, Has, IntoScheduleConfigs, Query, Res, ResMut, Resource};
use nara_render_core::{image::PreparedImageSnapshot, runtime_integration::RenderExtractSet};
use nara_render_data::{MeshSkin2d, Pickable2d, RenderLayers, Unlit2d};
use nara_scene::spatial::{GlobalTransform2d, InheritedVisibility};

use crate::sprite_render::{NormalMapState, subtrees::SubtreeAssets};

use super::{
    Mesh2d, Mesh2dAsset,
    skin::{SkinPalette, SkinScene},
};

#[derive(Clone, Default, Resource)]
pub(crate) struct ExtractedMeshes2d(pub(crate) Vec<ExtractedMesh2d>);

#[derive(Clone)]
pub(crate) struct ExtractedMesh2d {
    pub(crate) entity: Entity,
    pub(crate) instance: Mesh2d,
    pub(crate) geometry: Mesh2dAsset,
    pub(crate) revision: AssetSlotRevision,
    pub(crate) image: Option<PreparedImageSnapshot>,
    pub(crate) affine: Affine2,
    pub(crate) z: f32,
    pub(crate) layers: RenderLayers,
    pub(crate) unlit: bool,
    pub(crate) pickable: bool,
    pub(crate) palette: Option<SkinPalette>,
    pub(crate) normal: NormalMapState,
    pub(crate) normal_scale: f32,
}

pub(super) fn install(app: &mut App) -> Result<(), PluginError> {
    app.init_resource::<ExtractedMeshes2d>()?
        .add_systems(CoreStage::Extract, extract.after(RenderExtractSet::Views))?;
    Ok(())
}

type MeshInstances<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static Mesh2d,
        &'static GlobalTransform2d,
        Option<&'static InheritedVisibility>,
        Option<&'static RenderLayers>,
        Has<Unlit2d>,
        Has<Pickable2d>,
        Option<&'static MeshSkin2d>,
    ),
>;

fn extract(
    mut extracted: ResMut<ExtractedMeshes2d>,
    entities: MeshInstances,
    meshes: Res<Assets<Mesh2dAsset>>,
    images: SubtreeAssets,
    skin_scene: SkinScene,
) {
    extracted.0.clear();
    extracted.0.extend(entities.iter().filter_map(
        |(entity, mesh, global, visible, layers, unlit, pickable, skin)| {
            if visible.is_some_and(|value| !value.get()) || !mesh.tint_is_finite() {
                return None;
            }
            let z = mesh.painter_order(global)?.z;
            let affine = global.affine();
            if !affine.is_finite() {
                return None;
            }
            let geometry = meshes.get(mesh.mesh)?.clone();
            let image = images.image(mesh.texture, None)?;
            let palette = match geometry.skin_weights() {
                Some(_) => Some(skin_scene.palette(entity, affine, &geometry)?),
                None => None,
            };
            let (normal, normal_scale) = skin.filter(|_| palette.is_some() && !unlit).map_or(
                (NormalMapState::Absent, 1.0),
                |skin| {
                    (
                        images.normal(skin.normal_map, skin.normal_map_source),
                        skin.normal_scale,
                    )
                },
            );
            Some(ExtractedMesh2d {
                entity,
                instance: *mesh,
                geometry,
                revision: meshes.slot_revision(mesh.mesh),
                image,
                affine,
                z,
                layers: layers.copied().unwrap_or_default(),
                unlit,
                pickable,
                palette,
                normal,
                normal_scale,
            })
        },
    ));
}

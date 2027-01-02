use nara_app::{App, CoreStage, PluginError, diagnostics::emit_diagnostic_to_tracing};
use nara_asset::{AssetSlotRevision, Assets};
use nara_core::{Affine2, Diagnostic, DiagnosticSeverity};
use nara_ecs::{
    Entity, Has, IntoScheduleConfigs, Local, Query, Res, ResMut, Resource,
    bevy_ecs::entity::EntityHashMap,
};
use nara_render_core::runtime_integration::RenderExtractSet;
use nara_render_data::{MeshSkin2d, Pickable2d, RenderLayers, Unlit2d};
use nara_scene::spatial::{GlobalTransform, InheritedVisibility};
use std::sync::Arc;

use crate::sprite::{PainterOrder, RenderOrderScene, projected_sort_offset};
use crate::sprite_render::{
    NormalMapState, PreparedMaterial2d, PreparedTexture2d, capture_material,
    subtrees::SubtreeAssets,
};

use super::{
    Mesh2d, Mesh2dAsset, ShaderMaterial2d,
    skin::{SkinError, SkinPalette, SkinScene},
};

#[derive(Clone, Default, Resource)]
pub(crate) struct ExtractedMeshes2d(pub(crate) Vec<ExtractedMesh2d>);

#[derive(Clone)]
pub(crate) struct ExtractedMesh2d {
    pub(crate) entity: Entity,
    pub(crate) instance: Mesh2d,
    pub(crate) material: Option<ShaderMaterial2d>,
    pub(crate) capture: Option<Arc<PreparedMaterial2d>>,
    pub(crate) geometry: Mesh2dAsset,
    pub(crate) revision: AssetSlotRevision,
    pub(crate) image: Option<PreparedTexture2d>,
    pub(crate) affine: Affine2,
    pub(crate) order: PainterOrder,
    pub(crate) sort_offset: Option<f32>,
    pub(crate) layers: RenderLayers,
    pub(crate) unlit: bool,
    pub(crate) pickable: bool,
    pub(crate) palette: Option<SkinPalette>,
    pub(crate) normal: NormalMapState,
    pub(crate) normal_scale: f32,
    pub(crate) surface: crate::sprite_render::surface::CapturedSurface2d,
}

impl ExtractedMesh2d {
    pub(crate) fn textures(&self) -> impl Iterator<Item = &PreparedTexture2d> {
        self.image.iter().chain(
            self.capture
                .iter()
                .flat_map(|capture| capture.textures.iter().map(|(_, image)| image)),
        )
    }
}

// Dynamic geometry needs no asset loader. SpriteRenderPlugin installs it even
// when an application has no static mesh assets or Mesh2dPlugin.
pub(crate) fn install_dynamic(app: &mut App) -> Result<(), PluginError> {
    app.init_resource::<super::dynamic::DynamicScene>()?
        .add_systems(
            CoreStage::Extract,
            super::dynamic::extract
                .after(RenderExtractSet::Views)
                .after(crate::sprite_render::request_textures)
                .before(nara_scene::spatial::SpatialExtractSet::PublishViews),
        )?;
    Ok(())
}

pub(super) fn install(app: &mut App) -> Result<(), PluginError> {
    app.init_resource::<ExtractedMeshes2d>()?.add_systems(
        CoreStage::Extract,
        extract
            .after(RenderExtractSet::Views)
            .after(crate::sprite_render::request_textures)
            .before(nara_scene::spatial::SpatialExtractSet::PublishViews),
    )?;
    Ok(())
}

type MeshInstances<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static Mesh2d,
        &'static GlobalTransform,
        Option<&'static InheritedVisibility>,
        Option<&'static RenderLayers>,
        Has<Unlit2d>,
        Has<Pickable2d>,
        Has<crate::BackBufferSprite2d>,
        Option<&'static MeshSkin2d>,
        Option<&'static ShaderMaterial2d>,
        Option<&'static nara_render_data::MaterialParameterOverrides>,
        Option<&'static nara_render_data::LightReceiver2d>,
        Option<&'static nara_render_data::LightSurface2d>,
        Option<&'static nara_render_data::Emissive2d>,
    ),
>;

fn extract(
    mut extracted: ResMut<ExtractedMeshes2d>,
    entities: MeshInstances,
    meshes: Res<Assets<Mesh2dAsset>>,
    images: SubtreeAssets,
    skin_scene: SkinScene,
    orders: RenderOrderScene,
    mut skin_state: Local<SkinExtractState>,
) {
    extracted.0.clear();
    skin_state
        .warnings
        .0
        .retain(|entity, _| entities.contains(*entity));
    extracted.0.extend(entities.iter().filter_map(
        |(
            entity,
            mesh,
            global,
            visible,
            layers,
            unlit,
            pickable,
            back_buffer,
            skin,
            material,
            overrides,
            receiver,
            surface,
            emissive,
        )| {
            if visible.is_some_and(|value| !value.get()) || !mesh.tint_is_finite() {
                return None;
            }
            let affine = crate::projected_affine(global)?;
            let scene_order = orders.get(entity);
            let order = mesh.resolve_order(affine, scene_order)?;
            let geometry = images.published(&meshes, mesh.mesh)?.clone();
            let palette = geometry
                .skin_weights()
                .map(|_| {
                    skin_scene.palette_into(entity, affine, &geometry, &mut skin_state.palette)
                })
                .transpose();
            let palette = skin_state.warnings.palette_for_draw(
                entity,
                palette,
                emit_diagnostic_to_tracing,
            )?;
            // A pending primary image only matters in views without a preceding copy.
            let image = images
                .texture(mesh.texture.as_ref())
                .or_else(|| back_buffer.then_some(None))?;
            let (normal, normal_scale) = skin
                .filter(|_| palette.is_some() && !unlit)
                .map_or((NormalMapState::Absent, 1.0), |skin| {
                    (images.normal(skin.normal_map.as_ref()), skin.normal_scale)
                });
            let surface = crate::sprite_render::surface::CapturedSurface2d::capture(
                receiver,
                surface,
                emissive,
                |slot| images.normal(Some(slot)),
            );
            let normal = surface.normal_state(normal);
            let normal_scale = if surface.normal.is_some() {
                1.0
            } else {
                normal_scale
            };
            let mut instance = mesh.clone();
            let mut material = material.cloned();
            if let Some(overrides) = overrides {
                if let Some(color) = overrides.base_color() {
                    instance.tint = color;
                }
                if let Some(material) = &mut material {
                    *material = material.with_overrides(overrides);
                }
            }
            if let Some(material) = &material {
                instance.alpha_mode = material.generation().declaration().alpha_mode();
            }
            Some(ExtractedMesh2d {
                entity,
                instance,
                capture: material.as_ref().and_then(|material| {
                    capture_material(material.clone(), |texture| {
                        images.texture(Some(texture)).flatten()
                    })
                    .ok()
                }),
                material,
                geometry,
                revision: meshes.slot_revision(mesh.mesh),
                image,
                affine,
                order,
                sort_offset: projected_sort_offset(scene_order, affine),
                layers: layers.copied().unwrap_or_default(),
                unlit,
                pickable,
                palette,
                normal,
                normal_scale,
                surface,
            })
        },
    ));
}

#[derive(Default)]
struct SkinExtractState {
    warnings: SkinWarnings,
    palette: Vec<Affine2>,
}

#[derive(Default)]
struct SkinWarnings(EntityHashMap<SkinError>);

impl SkinWarnings {
    fn palette_for_draw(
        &mut self,
        entity: Entity,
        palette: Result<Option<SkinPalette>, SkinError>,
        emit: impl FnOnce(&Diagnostic),
    ) -> Option<Option<SkinPalette>> {
        match palette {
            Ok(palette) => {
                self.0.remove(&entity);
                Some(palette)
            }
            Err(error) => {
                if self.0.insert(entity, error) != Some(error) {
                    emit(&Diagnostic {
                        severity: DiagnosticSeverity::Warning,
                        code: Some("render2d.mesh-skin".into()),
                        message: format!("Skipping skinned mesh draw for {entity}: {error}"),
                        location: None,
                    });
                }
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use nara_core::Vec2;
    use nara_ecs::{World, bevy_ecs::system::SystemState};

    use crate::mesh2d::{Bone2d, Mesh2dVertex, Skeleton2d, SkinWeight2d};

    use super::*;

    #[test]
    fn invalid_skin_warns_on_drop_and_again_after_repair() {
        let vertices = [Vec2::ZERO, Vec2::X, Vec2::Y].map(|position| Mesh2dVertex {
            position,
            uv: Vec2::ZERO,
            color: [1.0; 4],
        });
        let mesh = Mesh2dAsset::new_skinned(
            vertices.to_vec(),
            vec![0, 1, 2],
            vec![SkinWeight2d::rigid(0); 3],
        )
        .unwrap();
        let mut world = World::new();
        let entity = world.spawn(MeshSkin2d::default()).id();
        let bone = world.spawn_empty().id();
        let mut params = SystemState::<SkinScene>::new(&mut world);
        let mut emitted = Vec::new();
        let mut warnings = SkinWarnings::default();
        let mut draw = |world: &mut World, affine| {
            let skin = params.get(world).unwrap();
            let palette = skin.palette(entity, affine, &mesh).map(Some);
            warnings.palette_for_draw(entity, palette, |diagnostic| {
                emitted.push(diagnostic.clone())
            })
        };

        let invalid = Affine2::from_translation(Vec2::new(f32::INFINITY, 0.0));
        assert!(draw(&mut world, invalid).is_none());
        assert!(draw(&mut world, invalid).is_none());
        assert!(draw(&mut world, Affine2::IDENTITY).is_none());
        assert!(draw(&mut world, Affine2::IDENTITY).is_none());
        world.entity_mut(entity).insert(Skeleton2d {
            joints: vec![bone.into()],
        });
        assert!(draw(&mut world, Affine2::IDENTITY).is_none());
        assert!(draw(&mut world, Affine2::IDENTITY).is_none());
        world.entity_mut(bone).insert(Bone2d::default());
        assert_eq!(
            draw(&mut world, Affine2::IDENTITY)
                .unwrap()
                .unwrap()
                .as_ref(),
            [Affine2::IDENTITY]
        );
        world.entity_mut(bone).remove::<Bone2d>();
        assert!(draw(&mut world, Affine2::IDENTITY).is_none());

        assert_eq!(emitted.len(), 4);
        assert!(
            emitted
                .iter()
                .all(|diagnostic| diagnostic.severity == DiagnosticSeverity::Warning)
        );
        assert!(
            emitted[0]
                .message
                .contains(&SkinError::InvalidMeshTransform.to_string())
        );
        assert!(emitted[1].message.contains("Skeleton2d"));
        assert!(emitted[2].message.contains("Bone2d"));
        assert_eq!(emitted[2], emitted[3]);
    }
}

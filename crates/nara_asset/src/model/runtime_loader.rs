use nara_app::{App, PluginError};

use crate::{
    ASSET_PLUGIN_ID, AssetAppExt, AssetError, AssetLoadContext, AssetLoader, AssetProductRef,
    AssetServer, Assets, NpakEntryKind, RuntimeAssetMode,
};

use super::{
    CharacterRigAsset, CharacterRigCodecError, CookedModelAssetError, Material3dAsset, MeshAsset,
    ModelAsset, SkeletonAsset,
};

/// Registers the five cooked 3D product loaders with an app that has `AssetPlugin`.
/// A complete loader set can be shared by renderer and physics plugins. A partial
/// set is left intact and returned as a configuration error.
pub fn register_model_asset_loaders(app: &mut App) -> Result<&mut App, PluginError> {
    if let Some(server) = app.world_mut()?.get_resource::<AssetServer>() {
        let registry = server.loader_registry();
        let loaders = [
            registry.contains::<MeshAsset>(),
            registry.contains::<SkeletonAsset>(),
            registry.contains::<Material3dAsset>(),
            registry.contains::<ModelAsset>(),
            registry.contains::<CharacterRigAsset>(),
        ];
        if loaders.iter().all(|&registered| registered) {
            app.init_resource::<Assets<CharacterRigAsset>>()?;
            return Ok(app);
        }
        if loaders.contains(&true) {
            return Err(PluginError::SetupFailed {
                plugin: ASSET_PLUGIN_ID,
                message: "a 3D asset loader is already registered".into(),
            });
        }
    }
    app.register_asset_loader(MeshAssetLoader)?
        .register_asset_loader(SkeletonAssetLoader)?
        .register_asset_loader(Material3dAssetLoader)?
        .register_asset_loader(ModelAssetLoader)?
        .register_asset_loader(CharacterRigAssetLoader)
}

/// Loads one NMSH mesh from a cooked runtime product.
#[derive(Debug, Default, Clone, Copy)]
pub struct MeshAssetLoader;

impl AssetLoader for MeshAssetLoader {
    type Asset = MeshAsset;
    type Error = ModelAssetLoaderError;

    fn cooked_kind(&self) -> Option<NpakEntryKind> {
        Some(NpakEntryKind::Mesh)
    }

    fn load(
        &self,
        bytes: &[u8],
        context: &mut AssetLoadContext<'_>,
    ) -> Result<Self::Asset, Self::Error> {
        require_cooked(context)?;
        Ok(MeshAsset::from_cooked(bytes)?)
    }

    fn equivalent_on_reload(&self, previous: &Self::Asset, candidate: &Self::Asset) -> bool {
        previous == candidate
    }
}

/// Loads one NSKL skeleton from a cooked runtime product.
#[derive(Debug, Default, Clone, Copy)]
pub struct SkeletonAssetLoader;

impl AssetLoader for SkeletonAssetLoader {
    type Asset = SkeletonAsset;
    type Error = ModelAssetLoaderError;

    fn cooked_kind(&self) -> Option<NpakEntryKind> {
        Some(NpakEntryKind::Skeleton)
    }

    fn load(
        &self,
        bytes: &[u8],
        context: &mut AssetLoadContext<'_>,
    ) -> Result<Self::Asset, Self::Error> {
        require_cooked(context)?;
        Ok(SkeletonAsset::from_cooked(bytes)?)
    }

    fn equivalent_on_reload(&self, previous: &Self::Asset, candidate: &Self::Asset) -> bool {
        previous == candidate
    }
}

/// Loads NMAT parameters and records the linked texture products as dependencies.
#[derive(Debug, Default, Clone, Copy)]
pub struct Material3dAssetLoader;

impl AssetLoader for Material3dAssetLoader {
    type Asset = Material3dAsset;
    type Error = ModelAssetLoaderError;

    fn cooked_kind(&self) -> Option<NpakEntryKind> {
        Some(NpakEntryKind::Material3d)
    }

    fn load(
        &self,
        bytes: &[u8],
        context: &mut AssetLoadContext<'_>,
    ) -> Result<Self::Asset, Self::Error> {
        require_cooked(context)?;
        let material = Material3dAsset::from_cooked(bytes)?;
        validate_links(context, material.dependencies())?;
        Ok(material)
    }

    fn equivalent_on_reload(&self, previous: &Self::Asset, candidate: &Self::Asset) -> bool {
        previous == candidate
    }
}

/// Loads an NMDL hierarchy and records its outgoing product links as dependencies.
/// Consumers request linked products through their own typed loaders.
#[derive(Debug, Default, Clone, Copy)]
pub struct ModelAssetLoader;

impl AssetLoader for ModelAssetLoader {
    type Asset = ModelAsset;
    type Error = ModelAssetLoaderError;

    fn cooked_kind(&self) -> Option<NpakEntryKind> {
        Some(NpakEntryKind::Model)
    }

    fn load(
        &self,
        bytes: &[u8],
        context: &mut AssetLoadContext<'_>,
    ) -> Result<Self::Asset, Self::Error> {
        require_cooked(context)?;
        let model = ModelAsset::from_cooked(bytes)?;
        validate_links(context, model.dependencies())?;
        Ok(model)
    }

    fn equivalent_on_reload(&self, previous: &Self::Asset, candidate: &Self::Asset) -> bool {
        previous == candidate
    }
}

/// Loads one NCHR character rig from a cooked runtime product.
#[derive(Debug, Default, Clone, Copy)]
pub struct CharacterRigAssetLoader;

impl AssetLoader for CharacterRigAssetLoader {
    type Asset = CharacterRigAsset;
    type Error = ModelAssetLoaderError;

    fn cooked_kind(&self) -> Option<NpakEntryKind> {
        Some(NpakEntryKind::CharacterRig)
    }

    fn load(
        &self,
        bytes: &[u8],
        context: &mut AssetLoadContext<'_>,
    ) -> Result<Self::Asset, Self::Error> {
        require_cooked(context)?;
        Ok(CharacterRigAsset::from_cooked(bytes)?)
    }

    fn equivalent_on_reload(&self, previous: &Self::Asset, candidate: &Self::Asset) -> bool {
        previous == candidate
    }
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ModelAssetLoaderError {
    #[error("3D asset loaders require cooked products")]
    SourceUnsupported,
    #[error("3D asset product '{0}' links to itself")]
    SelfDependency(AssetProductRef),
    #[error(transparent)]
    Cooked(#[from] CookedModelAssetError),
    #[error(transparent)]
    CharacterRig(#[from] CharacterRigCodecError),
    #[error(transparent)]
    Link(#[from] AssetError),
}

fn require_cooked(context: &AssetLoadContext<'_>) -> Result<(), ModelAssetLoaderError> {
    match context.mode() {
        RuntimeAssetMode::Cooked => Ok(()),
        RuntimeAssetMode::Source => Err(ModelAssetLoaderError::SourceUnsupported),
    }
}

fn validate_links(
    context: &mut AssetLoadContext<'_>,
    links: impl Iterator<Item = (AssetProductRef, NpakEntryKind)>,
) -> Result<(), ModelAssetLoaderError> {
    for (reference, expected) in links {
        if reference == context.reference() {
            return Err(ModelAssetLoaderError::SelfDependency(reference));
        }
        context.depend_on_product(reference, expected)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, sync::Arc};

    use nara_core::{AssetId, EntityUuid};

    use super::*;
    use crate::{
        AssetLoadError, AssetPlugin, RuntimeAssetSource,
        cooked::{NpakArchive, NpakCompression, NpakInput, encode_npak},
        load_asset_product_sync,
        model::{
            CharacterRigSpecVersion, CharacterSkeletonBone, register_default_model_asset_loaders,
        },
        prepare_asset_product,
        source::{MemoryAssetSource, asset_product_path},
    };

    fn sample_rig() -> CharacterRigAsset {
        let bone_id: EntityUuid = "0193f601-2100-7000-8000-000000000099".parse().unwrap();
        CharacterRigAsset {
            spec_version: CharacterRigSpecVersion::Vrm1,
            skeleton: vec![CharacterSkeletonBone {
                bone_index: 0,
                node_index: 0,
                entity_id: bone_id,
                name: "hips".into(),
                parent_bone: None,
            }],
            humanoid_bones: BTreeMap::from([("hips".into(), 0)]),
            spring_bone: None,
            node_constraints: Vec::new(),
            look_at: None,
            expressions: None,
        }
    }

    #[test]
    fn character_rig_loader_loads_cooked_npak_and_rejects_source_mode() {
        let rig = sample_rig();
        let bytes = rig.encode_cooked().unwrap();
        let source_id: AssetId = "0193f601-2100-7000-8000-000000000090".parse().unwrap();
        let reference = AssetProductRef::named(source_id, "character_rig:default").unwrap();
        let archive = encode_npak(&[NpakInput::for_product(
            reference,
            NpakEntryKind::CharacterRig,
            &bytes,
            NpakCompression::None,
        )])
        .unwrap();
        let source = RuntimeAssetSource::from_npak_archive(Arc::new(
            NpakArchive::from_bytes(archive).unwrap(),
        ));

        let mut app = App::new();
        app.add_plugin(AssetPlugin).unwrap();
        register_model_asset_loaders(&mut app).unwrap();
        // Repeat registration is a clean no-op and keeps Assets<CharacterRigAsset> initialized.
        register_model_asset_loaders(&mut app).unwrap();
        app.set_asset_source(source).unwrap();
        let world = app.world_mut().unwrap();
        let handle = load_asset_product_sync::<CharacterRigAsset>(world, reference).unwrap();
        assert_eq!(
            world.resource::<Assets<CharacterRigAsset>>().get(handle),
            Some(&rig)
        );
        assert!(CharacterRigAssetLoader.equivalent_on_reload(&rig, &rig));

        let mut files = MemoryAssetSource::new();
        files.insert(&asset_product_path(reference), bytes).unwrap();
        let source_mode = RuntimeAssetSource::from_memory_products(
            RuntimeAssetMode::Source,
            files,
            [(reference, NpakEntryKind::CharacterRig)],
        );
        let Err(AssetLoadError::Decode { source, .. }) =
            prepare_asset_product(&source_mode, reference, &CharacterRigAssetLoader)
        else {
            panic!("character rig loader accepted source-mode payload");
        };
        assert!(matches!(
            source.downcast_ref::<ModelAssetLoaderError>(),
            Some(ModelAssetLoaderError::SourceUnsupported)
        ));
    }

    #[test]
    fn partial_character_rig_registration_rejects_full_install_and_skips_defaults() {
        let mut app = App::new();
        app.add_plugin(AssetPlugin).unwrap();
        app.register_asset_loader(CharacterRigAssetLoader).unwrap();
        assert!(register_model_asset_loaders(&mut app).is_err());
        register_default_model_asset_loaders(&mut app).unwrap();
        let registry = app.world().resource::<AssetServer>().loader_registry();
        assert!(registry.contains::<CharacterRigAsset>());
        assert!(!registry.contains::<ModelAsset>());
    }
}

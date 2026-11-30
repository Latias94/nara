use nara_asset::{AssetProductRef, NpakEntryKind};

use super::{
    Collider3dSource, EnvironmentMapSource, Mesh3dSource, ModelScene3dSource,
    ReflectionProbe3dSource, SkyboxSource, StandardMaterialSource,
};

#[derive(Default)]
pub(crate) struct Links3d<'a> {
    pub skybox: Option<&'a SkyboxSource>,
    pub environment: Option<&'a EnvironmentMapSource>,
    pub probe: Option<&'a ReflectionProbe3dSource>,
    pub mesh: Option<&'a Mesh3dSource>,
    pub material: Option<&'a StandardMaterialSource>,
    pub model: Option<&'a ModelScene3dSource>,
    pub collider: Option<&'a Collider3dSource>,
}

impl Links3d<'_> {
    pub(crate) fn iter(
        self,
    ) -> impl Iterator<Item = (&'static str, AssetProductRef, NpakEntryKind)> + use<> {
        use NpakEntryKind::{Image, Material3d, Mesh, Model};
        [
            (
                "SkyboxSource.image",
                self.skybox.and_then(|skybox| skybox.image),
                Image,
            ),
            (
                "EnvironmentMapSource.image",
                self.environment.map(|environment| environment.image),
                Image,
            ),
            (
                "ReflectionProbe3dSource.image",
                self.probe.map(|probe| probe.image),
                Image,
            ),
            ("Mesh3dSource.mesh", self.mesh.map(|mesh| mesh.mesh), Mesh),
            (
                "StandardMaterialSource.material",
                self.material.map(|material| material.material),
                Material3d,
            ),
            (
                "ModelScene3dSource.model",
                self.model.map(|model| model.model),
                Model,
            ),
            (
                "ModelScene3dSource.material",
                self.model.and_then(|model| model.material),
                Material3d,
            ),
            (
                "Collider3dSource.mesh",
                self.collider.and_then(|collider| collider.mesh),
                Mesh,
            ),
        ]
        .into_iter()
        .filter_map(|(field, product, kind)| Some((field, product?, kind)))
    }
}

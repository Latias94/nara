use nara_asset::{AssetProductRef, NpakEntryKind, convex_hull::convex_collision_kind};

use crate::components::{
    Billboard3dSource, Collider3dSource, EnvironmentMapSource, Mesh3dSource, ModelScene3dSource,
    ParticleEmitter3dSource, ReflectionProbe3dSource, SkyboxSource, StandardMaterialSource,
    Trail3dSource,
};

#[derive(Default)]
pub struct Links3d<'a> {
    pub skybox: Option<&'a SkyboxSource>,
    pub environment: Option<&'a EnvironmentMapSource>,
    pub probe: Option<&'a ReflectionProbe3dSource>,
    pub mesh: Option<&'a Mesh3dSource>,
    pub material: Option<&'a StandardMaterialSource>,
    pub model: Option<&'a ModelScene3dSource>,
    pub collider: Option<&'a Collider3dSource>,
    pub billboard: Option<&'a Billboard3dSource>,
    pub particles: Option<&'a ParticleEmitter3dSource>,
    pub trail: Option<&'a Trail3dSource>,
}

impl Links3d<'_> {
    pub fn iter(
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
                if self
                    .collider
                    .and_then(Collider3dSource::convex_hull_product)
                    .is_some()
                {
                    convex_collision_kind()
                } else {
                    Mesh
                },
            ),
            (
                "Billboard3dSource.texture",
                self.billboard.and_then(|source| source.texture),
                Image,
            ),
            (
                "ParticleEmitter3dSource.texture",
                self.particles.and_then(|source| source.texture),
                Image,
            ),
            (
                "ParticleEmitter3dSource.mesh",
                self.particles.and_then(|source| source.mesh),
                Mesh,
            ),
            (
                "Trail3dSource.texture",
                self.trail.and_then(|source| source.texture),
                Image,
            ),
        ]
        .into_iter()
        .filter_map(|(field, product, kind)| Some((field, product?, kind)))
    }
}

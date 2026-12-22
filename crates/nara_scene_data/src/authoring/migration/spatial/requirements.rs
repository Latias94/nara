use super::Components;

/// Persisted built-ins whose ECS requirements supplied an identity pose before Wave 98.
/// The same requirements supply an identity unified pose after migration.
pub(super) fn implicit_poses(components: &Components) -> (bool, bool) {
    let mut planar = false;
    let mut volume = false;
    use crate::components::CameraKind;
    use nara_reflect::SchemaValue;
    for (id, record) in components {
        let key = match id.as_str() {
            "nara.Camera" => Some("pipeline"),
            "nara.VirtualCamera" => Some("kind"),
            _ => None,
        };
        if let Some(field) = key {
            let pbr = record
                .value()
                .and_then(|v| v.get_path(&field.parse().unwrap()).ok())
                .is_some_and(|v| {
                    CameraKind::decode(v.into(), field).ok() == Some(CameraKind::Pbr3d)
                });
            planar |= !pbr;
            volume |= pbr;
        }
        planar |= PLANAR.binary_search(&id.as_str()).is_ok();
        volume |= VOLUME.binary_search(&id.as_str()).is_ok();
    }
    (planar, volume)
}

const PLANAR: &[&str] = &[
    "nara.Bone2d",
    "nara.Camera2dSource",
    "nara.CameraBrain2d",
    "nara.CanvasGroup2d",
    "nara.ClipMask2d",
    "nara.ColliderGeometrySource",
    "nara.DirectionalLight2d",
    "nara.GpuParticleEmitter2d",
    "nara.LightOccluder2d",
    "nara.LightOccluderShape2d",
    "nara.Mesh2dSource",
    "nara.MeshSkin2d",
    "nara.MultiMesh2d",
    "nara.ParallaxLayer2d",
    "nara.ParticleEmitter2d",
    "nara.PointLight2d",
    "nara.RigidBody2d",
    "nara.Skeleton2d",
    "nara.Spline2d",
    "nara.SpotLight2d",
    "nara.TilemapSource",
    "nara.Trail2d",
    "nara.VirtualCamera2d",
];

const VOLUME: &[&str] = &[
    "nara.AreaLight3d",
    "nara.AudioListener3d",
    "nara.AudioReverbZone3d",
    "nara.Billboard3dSource",
    "nara.BoneSocket",
    "nara.Camera3dSource",
    "nara.CameraBrain3d",
    "nara.Collider3dSource",
    "nara.Decal3dSource",
    "nara.DirectionalLight",
    "nara.FloatingOrigin3d",
    "nara.FlyCamera3d",
    "nara.FogVolume3d",
    "nara.FoliageField3dSource",
    "nara.GiDirtyRegion3d",
    "nara.GiEmissiveProxy3d",
    "nara.GpuParticleEmitter3d",
    "nara.HeroCloudVolume3d",
    "nara.IrradianceProbe3d",
    "nara.LodGroup3d",
    "nara.LookAtIk3d",
    "nara.Mesh3d",
    "nara.ModelScene3dSource",
    "nara.MultiMesh3d",
    "nara.OrbitCamera3d",
    "nara.ParticleEmitter3dSource",
    "nara.PointLight",
    "nara.RaycastVehicle3d",
    "nara.ReflectionProbe3dSource",
    "nara.RigidBody3d",
    "nara.SpatialAudio3d",
    "nara.Spline3d",
    "nara.SpotLight",
    "nara.SpringArm3d",
    "nara.SpringCollider3d",
    "nara.StreamingSource3d",
    "nara.StreamingVolume3d",
    "nara.SurfaceAccumulationShelter3d",
    "nara.SurfaceAccumulationWarmSource3d",
    "nara.Terrain3dSource",
    "nara.Trail3dSource",
    "nara.VehicleWheel3d",
    "nara.VirtualCamera3d",
    "nara.Water3d",
    "nara.WaterExclusion3d",
    "nara.WaterFloater3d",
    "nara.WorldInteractor3d",
    "nara.WorldUi3d",
];

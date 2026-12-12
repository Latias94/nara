use std::{error::Error, path::Path};

use game_components::game_component_schemas;
use nara::{
    ecs::World,
    render_wgpu::desktop::{DesktopPresentation, DesktopPresentationDriver},
    winit::supervised::{SupervisedPlayHooks, run_supervised_play},
};
use nara_project::workflow::preview::{mount_scene_snapshot, snapshot_project_root};

use super::{ENTRY_SCENE, build_app};

pub(super) fn run(snapshot: &Path) -> Result<(), Box<dyn Error>> {
    let project = snapshot_project_root(snapshot)?;
    let source = mount_scene_snapshot(&project, snapshot, ENTRY_SCENE, &game_component_schemas()?)?;
    run_supervised_play(
        build_app(source, None)?,
        Box::new(DesktopPresentationDriver::default()),
        Presented,
    )
}

struct Presented;

impl SupervisedPlayHooks for Presented {
    fn is_ready(&mut self, world: &World) -> bool {
        world
            .resource::<DesktopPresentation>()
            .latest()
            .is_some_and(|frame| frame.direct_surface)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use nara::{
        asset::{AssetPath, AssetProductRef, AssetServer, Assets, HEIGHTFIELD_IMPORTER, Heightfield3dAsset, NpakEntryKind, RuntimeAssetMode},
        core::AssetId,
        physics3d::PhysicsMaterial3d,
        render_data::AudioOcclusionProbe3d,
    };

    use game_components::Turntable;

    use super::*;

    #[test]
    fn mounts_a_cooked_snapshot_with_the_project_prefab_and_schema() -> Result<(), Box<dyn Error>> {
        let project = Path::new(env!("CARGO_MANIFEST_DIR"));
        let snapshot = project.join("assets/main.scene.ron");
        let source = mount_scene_snapshot(project, &snapshot, ENTRY_SCENE, &game_component_schemas()?)?;
        let entry = AssetProductRef::primary(source.resolve_path(&AssetPath::new(ENTRY_SCENE)?).ok_or("missing entry scene")?);
        let payload = source
            .backend()
            .read_product(entry, Some(NpakEntryKind::Scene))?;
        assert_eq!(payload.mode, RuntimeAssetMode::Cooked);
        assert!(payload.bytes.starts_with(b"NSCN"));
        let mut app = build_app(source, None)?;
        let world = app.world_mut()?;
        let turntable = world.query::<&Turntable>().single(world)?;
        assert_eq!(turntable.radians_per_second, 0.75);
        Ok(())
    }

    #[test]
    fn mounts_an_authored_heightfield_for_snapshot_play() -> Result<(), Box<dyn Error>> {
        let starter = Path::new(env!("CARGO_MANIFEST_DIR"));
        let fixture = tempfile::tempdir()?;
        let project = fixture.path();
        let assets = project.join("assets");
        fs::create_dir(&assets)?;
        for file in [
            "nara.toml",
            "assets/main.scene.ron",
            "assets/main.scene.ron.meta",
            "assets/beacon.prefab.ron",
            "assets/beacon.prefab.ron.meta",
            "assets/beacon.gltf",
            "assets/beacon.gltf.meta",
            "assets/floor.gltf",
            "assets/floor.gltf.meta",
        ] {
            fs::copy(starter.join(file), project.join(file))?;
        }
        let id: AssetId = "0193f990-1111-7000-8000-000000000001".parse()?;
        fs::write(
            assets.join("hill.heightfield.ron"),
            r#"(
                version: 1,
                size: (4.0, 2.0),
                height_scale: 2.0,
                data: Grid(rows: 2, columns: 2, heights: [0.0, 2.0, 1.0, 9.0]),
            )"#,
        )?;
        fs::write(
            assets.join("hill.heightfield.ron.meta"),
            format!(r#"AssetMeta(id: "{id}", importer: "{HEIGHTFIELD_IMPORTER}", settings: ())"#),
        )?;

        let snapshot = project.join("snapshot.scene.ron");
        let scene = fs::read_to_string(assets.join("main.scene.ron"))?;
        fs::write(
            &snapshot,
            scene.replacen(
                "entities: [",
                &format!(
                    r#"entities: [(
                        id: "0193f990-1111-7000-8000-000000000002", name: "Hill",
                        components: {{
                            "nara.Terrain3dSource": (heightfield: "{id}"),
                            "nara.PhysicsMaterial3d": (friction: 0.875),
                            "nara.AudioOcclusionProbe3d": (spread_radius: 0.25),
                        }},
                    ),"#
                ),
                1,
            ),
        )?;
        let source = mount_scene_snapshot(project, &snapshot, ENTRY_SCENE, &game_component_schemas()?)?;
        let app = build_app(source, None)?;
        let world = app.world();
        let handle = world
            .resource::<AssetServer>()
            .get_product_handle(AssetProductRef::primary(id))
            .ok_or("heightfield dependency did not get a handle")?;
        let heightfield = world
            .resource::<Assets<Heightfield3dAsset>>()
            .get(handle)
            .ok_or("heightfield dependency was not published")?;
        assert_eq!((heightfield.rows(), heightfield.columns()), (2, 2));
        assert_eq!(heightfield.sample_height(0.0, 0.0), Some(3.0));
        let (material, probe) = world
            .try_query::<(&PhysicsMaterial3d, &AudioOcclusionProbe3d)>()
            .ok_or("snapshot components were not registered")?
            .single(world)?;
        assert_eq!(material.friction, 0.875);
        assert_eq!(probe.spread_radius, 0.25);
        Ok(())
    }
}

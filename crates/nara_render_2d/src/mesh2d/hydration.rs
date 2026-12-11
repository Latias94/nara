use nara_app::{App, CoreStage, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId};
use nara_asset::{Asset, AssetLoadSet, AssetProductRef, AssetServer, AssetStates, Assets, Handle};
use nara_ecs::{
    Commands, Component, DetectChangesMut, Entity, EntityCommands, EntityWorldMut, Or, Query, Res,
    ResMut, With, World,
    bevy_ecs::error::{BevyError, warn},
    schedule::{IntoScheduleConfigs, SystemSet},
};
use nara_render_core::image::{IMAGE_PLUGIN_ID, ImageAsset};
use nara_scene::SceneUpdateSet;

use super::{MESH_2D_PLUGIN_ID, Mesh2d, Mesh2dAsset, Mesh2dSource};

pub const MESH_2D_SOURCE_HYDRATION_PLUGIN_ID: PluginId =
    PluginId::new("nara.mesh-2d-source-hydration");

/// Hydrates authored meshes after scene updates and asset publication, retaining the previous
/// instance until both products are ready. Runtime field overrides survive source edits.
#[derive(Debug, Clone, Copy, Default)]
pub struct Mesh2dSourceHydrationPlugin;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, SystemSet)]
pub struct Mesh2dSourceHydrationSet;

impl Plugin for Mesh2dSourceHydrationPlugin {
    fn declaration() -> &'static PluginDeclaration {
        const DECLARATION: PluginDeclaration =
            PluginDeclaration::new(MESH_2D_SOURCE_HYDRATION_PLUGIN_ID, PluginCategory::Runtime)
                .requires_plugins(&[MESH_2D_PLUGIN_ID, IMAGE_PLUGIN_ID]);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        app.add_systems(
            CoreStage::TaskUpdate,
            hydrate
                .in_set(Mesh2dSourceHydrationSet)
                .after(AssetLoadSet::Publish)
                .after(SceneUpdateSet),
        )?;
        Ok(())
    }
}

#[derive(Default, Component)]
struct HydratedMesh {
    applied: Option<Mesh2d>,
    created: bool,
    mesh: Option<AssetRequest<Mesh2dAsset>>,
    texture: Option<AssetRequest<ImageAsset>>,
}

pub(crate) struct AssetRequest<T> {
    reference: AssetProductRef,
    handle: Option<Handle<T>>,
    generation: u64,
}

type Sources<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        Option<&'static Mesh2dSource>,
        Option<&'static mut Mesh2d>,
        Option<&'static mut HydratedMesh>,
    ),
    Or<(With<Mesh2dSource>, With<HydratedMesh>)>,
>;

fn hydrate(
    mut commands: Commands,
    mut sources: Sources,
    mut server: ResMut<AssetServer>,
    states: Res<AssetStates>,
    meshes: Res<Assets<Mesh2dAsset>>,
    images: Res<Assets<ImageAsset>>,
) {
    for (entity, source, runtime, mut tracked) in &mut sources {
        let mut commands = commands.entity(entity);
        let Some(source) = source else {
            if let Some(tracked) = tracked {
                if tracked.created
                    && let Some(applied) = tracked.applied
                {
                    commands.queue_silenced(move |mut entity: EntityWorldMut| {
                        if entity.get::<Mesh2d>() == Some(&applied) {
                            entity.remove::<Mesh2d>();
                        }
                    });
                }
                commands.try_remove::<HydratedMesh>();
            }
            continue;
        };
        let mut fresh = HydratedMesh::default();
        let state = tracked.as_deref_mut().unwrap_or(&mut fresh);
        let mesh = ready_product(
            source.mesh,
            &mut state.mesh,
            &mut server,
            &states,
            &meshes,
            &mut commands,
        );
        let texture = if let Some(reference) = source.texture {
            ready_product(
                reference,
                &mut state.texture,
                &mut server,
                &states,
                &images,
                &mut commands,
            )
            .map(Some)
        } else {
            state.texture = None;
            Some(None)
        };
        if let (Some(mesh), Some(texture)) = (mesh, texture) {
            let next = Mesh2d {
                mesh,
                texture,
                tint: source.tint,
                alpha_mode: source.alpha_mode,
                z_order: source.z_order,
                ..Mesh2d::new(mesh)
            };
            if let Some(mut runtime) = runtime {
                if let Some(previous) = state.applied {
                    let mut merged = *runtime;
                    if merged.mesh == previous.mesh {
                        merged.mesh = next.mesh;
                    }
                    if merged.texture == previous.texture {
                        merged.texture = next.texture;
                    }
                    if merged.tint == previous.tint {
                        merged.tint = next.tint;
                    }
                    if merged.alpha_mode == previous.alpha_mode {
                        merged.alpha_mode = next.alpha_mode;
                    }
                    if merged.z_order == previous.z_order {
                        merged.z_order = next.z_order;
                    }
                    runtime.set_if_neq(merged);
                }
            } else {
                state.created = true;
                commands.try_insert_if_new(next);
            }
            state.applied = Some(next);
        }
        if tracked.is_none() {
            commands.try_insert_if_new(fresh);
        }
    }
}

pub(crate) fn ready_product<T: Asset>(
    reference: AssetProductRef,
    request: &mut Option<AssetRequest<T>>,
    server: &mut AssetServer,
    states: &AssetStates,
    assets: &Assets<T>,
    commands: &mut EntityCommands<'_>,
) -> Option<Handle<T>> {
    let generation = server.runtime_source_generation();
    if let Some(previous) = request
        .as_mut()
        .filter(|previous| previous.reference == reference)
    {
        if let Some(handle) = previous
            .handle
            .filter(|&handle| assets.get(handle).is_some())
        {
            return Some(handle);
        }
        if previous.generation == generation
            && previous
                .handle
                .is_none_or(|handle| states.missing_asset_load_version(handle.id()).is_none())
        {
            return None;
        }
    }
    // A published slot can be evicted without changing its load state, and a deferred
    // remote product can become resident after prefetch. Explicitly requeue either case.
    let reload = server.get_product_handle(reference).is_some_and(|handle| {
        assets.get(handle).is_none() && states.missing_asset_load_version(handle.id()).is_some()
    });
    let requested = if reload {
        server.load_product(reference)
    } else {
        server.get_or_load_product(reference, Some(assets), Some(states))
    };
    let handle = match requested {
        Ok(handle) => Some(handle),
        Err(nara_asset::AssetError::MissingRuntimeSource) => None,
        Err(error) => {
            let entity = commands.id();
            commands.commands().queue_handled(
                move |_: &mut World| -> Result<(), BevyError> {
                    Err(BevyError::warning(format!(
                        "mesh source on {entity} could not request '{reference}': {error}"
                    )))
                },
                warn,
            );
            None
        }
    };
    *request = Some(AssetRequest {
        reference,
        handle,
        generation,
    });
    handle.filter(|&handle| assets.get(handle).is_some())
}

//! Static spline terrain. Mesh children, local blockers and collision data are
//! replaced together when the spline or its authoring profile changes.
use crate::mesh2d::{CacheStats, MESH_2D_PLUGIN_ID, Mesh2d, Mesh2dAsset, Mesh2dError};
use nara_app::{
    App, CoreStage, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId,
    RollbackCompatibility,
};
use nara_asset::{Assets, Handle, allocate_anonymous_handle};
use nara_core::{Vec2, geom2d};
use nara_ecs::{
    Commands, Component, DetectChanges, DetectChangesMut, Entity, IntoScheduleConfigs, Or, Query,
    Ref, ResMut, Without,
    bevy_ecs::{lifecycle::HookContext, world::DeferredWorld},
};
use nara_geometry_gen::{
    SplineTerrainBuildConfig, TerrainCornerStyle2d, TerrainEdgeSpec2d, build_spline_terrain,
};
use nara_render_data::{LightOccluder2d, LightOccluderShape2d, RenderLayers, TextureRef};
pub use nara_render_data::{
    SplineTerrain2d, TerrainCornerMode2d, TerrainEdgeRange2d, TerrainProfile2d,
};
use nara_scene::{
    Spline2d,
    spatial::{ChildOf, SpatialSet, Transform},
};
use std::sync::Arc;

#[derive(Debug, Component, thiserror::Error)]
pub enum SplineTerrainError {
    #[error(transparent)]
    Build(#[from] nara_geometry_gen::GeometryGenError),
    #[error(transparent)]
    Geometry(#[from] geom2d::Geom2dError),
    #[error(transparent)]
    Mesh(#[from] Mesh2dError),
    #[error(transparent)]
    Occluder(#[from] nara_render_data::InvalidOccluderPolygon),
    #[error(transparent)]
    Asset(#[from] nara_asset::AssetError),
}

/// Exact flattened contour, before frieze offsets, visual feathering or shadow
/// simplification. The polygon closing edge is implicit.
#[derive(Debug, Clone, Component, PartialEq)]
pub struct SplineTerrainCollisionOutline2d {
    pub points: Arc<[Vec2]>,
    pub closed: bool,
}
impl SplineTerrainCollisionOutline2d {
    /// Pass directly to Collider2d::polyline, including a closed ring's last edge.
    pub fn polyline(&self) -> Arc<[Vec2]> {
        if !self.closed {
            return self.points.clone();
        }
        let mut points = self.points.to_vec();
        points.extend(self.points.first().copied());
        points.into()
    }
}

#[derive(Debug, Clone)]
pub struct SplineTerrainMeshes2d {
    pub fill: Option<Mesh2dAsset>,
    /// Contiguous runs with their classified profile edge index.
    pub strips: Vec<(usize, Mesh2dAsset)>,
    pub collider_outline: SplineTerrainCollisionOutline2d,
    /// Implicit polygon for islands, open segment chain for ridges.
    pub occluder_outline: Option<Vec<Vec2>>,
}

/// Pure CPU builder. A sprite region is a normalized (x, y, width, height)
/// rectangle. Without a region the original tiling coordinates are preserved.
pub fn compile_spline_terrain(
    spline: &nara_core::spline::Spline2d,
    terrain: &SplineTerrain2d,
) -> Result<SplineTerrainMeshes2d, SplineTerrainError> {
    let profile = &terrain.profile;
    let closed = spline.is_closed();
    let limit = usize::from(terrain.occluder_max_vertices)
        .clamp(2 + usize::from(closed), LightOccluderShape2d::MAX_VERTICES);
    let built = build_spline_terrain(
        spline,
        &SplineTerrainBuildConfig {
            curve_tolerance: terrain.curve_tolerance,
            fill_uv_scale: profile.fill_uv_scale,
            feather_width: terrain.feather_width,
            corner_style: match profile.corner_mode {
                TerrainCornerMode2d::Sharp => TerrainCornerStyle2d::Sharp,
                TerrainCornerMode2d::Bevel => TerrainCornerStyle2d::Bevel,
                TerrainCornerMode2d::Smooth => TerrainCornerStyle2d::Smooth,
            },
            edges: profile
                .edges
                .iter()
                .map(|e| TerrainEdgeSpec2d {
                    min_angle_deg: e.min_angle_deg,
                    max_angle_deg: e.max_angle_deg,
                    thickness: e.thickness,
                    offset: e.offset,
                    uv_scale: e.uv_scale,
                    priority: e.priority,
                })
                .collect(),
            occluder_max_vertices: if terrain.generate_occluder { limit } else { 0 },
            // Only remove redundant collinear samples from the collision surface.
            collider_tolerance: f32::MIN_POSITIVE,
        },
    )?;
    let occluder_outline = if terrain.generate_occluder && !closed {
        Some(geom2d::simplify_to_max_vertices(
            &built.collider_outline,
            false,
            limit,
        )?)
    } else {
        built.occluder_outline
    };
    let fill = built
        .fill
        .as_ref()
        .map(|mesh| Mesh2dAsset::from_geom_mesh2d(mesh, profile.fill_tint.to_array()))
        .transpose()?;
    let mut strips = Vec::with_capacity(built.edge_strips.len());
    for (index, mut mesh) in built.edge_strips {
        if let Some(region) = profile.edges[index].sprite_region {
            let origin = Vec2::new(region.x, region.y);
            let size = Vec2::new(region.z, region.w);
            for vertex in &mut mesh.vertices {
                vertex.uv = origin + size * vertex.uv;
            }
        }
        strips.push((index, Mesh2dAsset::from_geom_mesh2d(&mesh, [1.; 4])?));
    }
    Ok(SplineTerrainMeshes2d {
        fill,
        strips,
        collider_outline: SplineTerrainCollisionOutline2d {
            points: built.collider_outline.into(),
            closed,
        },
        occluder_outline,
    })
}

/// Generated draw handles in fill-then-frieze order. Removed with the owning
/// spline, including its anonymous assets and generated child entities.
#[derive(Debug, Component, Default)]
#[component(on_discard = discard)]
pub struct SplineTerrainCache2d {
    stats: CacheStats,
    handles: Vec<Handle<Mesh2dAsset>>,
    children: Vec<Entity>,
    polygon: bool,
    layers: RenderLayers,
}
impl SplineTerrainCache2d {
    pub fn stats(&self) -> CacheStats {
        self.stats
    }
    pub fn handles(&self) -> &[Handle<Mesh2dAsset>] {
        &self.handles
    }
    pub fn children(&self) -> &[Entity] {
        &self.children
    }
}
fn discard(mut world: DeferredWorld, ctx: HookContext) {
    let Some(mut cache) = world.get_mut::<SplineTerrainCache2d>(ctx.entity) else {
        return;
    };
    let old = std::mem::take(&mut *cache);
    if let Some(mut assets) = world.get_resource_mut::<Assets<Mesh2dAsset>>() {
        for handle in old.handles {
            assets.remove(handle);
        }
    }
    for child in old.children {
        world.commands().entity(child).try_despawn();
    }
}

pub const SPLINE_TERRAIN_2D_PLUGIN_ID: PluginId = PluginId::new("nara.spline-terrain-2d");
#[derive(Debug, Default, Clone, Copy)]
pub struct SplineTerrain2dPlugin;
impl Plugin for SplineTerrain2dPlugin {
    fn declaration() -> &'static PluginDeclaration {
        const DECL: PluginDeclaration =
            PluginDeclaration::new(SPLINE_TERRAIN_2D_PLUGIN_ID, PluginCategory::Render)
                .with_rollback_compatibility(RollbackCompatibility::PresentationOnly)
                .requires_plugins(&[MESH_2D_PLUGIN_ID]);
        &DECL
    }
    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        app.add_systems(
            CoreStage::PostUpdate,
            hydrate
                .after(SpatialSet::Restore)
                .after(crate::mesh2d::VectorShapeHydrationSet)
                .before(SpatialSet::SpatialPropagateInitial),
        )?;
        Ok(())
    }
}

type Sources<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        Ref<'static, Spline2d>,
        Ref<'static, SplineTerrain2d>,
        Option<&'static RenderLayers>,
        Option<&'static mut SplineTerrainCache2d>,
    ),
>;
type Orphans<'w, 's> = Query<
    'w,
    's,
    (Entity, &'static SplineTerrainCache2d),
    Or<(Without<Spline2d>, Without<SplineTerrain2d>)>,
>;

fn hydrate(
    mut commands: Commands,
    mut assets: ResMut<Assets<Mesh2dAsset>>,
    mut sources: Sources,
    orphans: Orphans,
) {
    for (entity, cache) in &orphans {
        let mut node = commands.entity(entity);
        node.try_remove::<(
            SplineTerrainCache2d,
            SplineTerrainError,
            SplineTerrainCollisionOutline2d,
        )>();
        if cache.polygon {
            node.try_remove::<(LightOccluderShape2d, LightOccluder2d)>();
        }
    }
    for (entity, spline, terrain, layers, mut old) in &mut sources {
        let layers = layers.copied().unwrap_or_default();
        if let Some(cache) = &mut old
            && !spline.is_changed()
            && !terrain.is_changed()
        {
            if cache.layers != layers {
                for &child in &cache.children {
                    commands.entity(child).try_insert(layers);
                }
                cache.layers = layers;
            }
            cache.bypass_change_detection().stats.hits += 1;
            continue;
        }
        let mut next = SplineTerrainCache2d {
            layers,
            ..Default::default()
        };
        if let Some(old) = old {
            next.stats = old.stats;
            if old.polygon {
                commands
                    .entity(entity)
                    .try_remove::<(LightOccluderShape2d, LightOccluder2d)>();
            }
        }
        commands
            .entity(entity)
            .try_remove::<(SplineTerrainError, SplineTerrainCollisionOutline2d)>();
        let result = compile_spline_terrain(&spline, &terrain).and_then(|meshes| {
            install(
                &mut commands,
                &mut assets,
                entity,
                &terrain,
                layers,
                meshes,
                &mut next,
            )
        });
        match result {
            Ok(()) => next.stats.builds += 1,
            Err(error) => {
                commands.entity(entity).try_insert(error);
            }
        }
        commands.entity(entity).try_insert(next);
    }
}

fn install(
    commands: &mut Commands,
    assets: &mut Assets<Mesh2dAsset>,
    entity: Entity,
    terrain: &SplineTerrain2d,
    layers: RenderLayers,
    meshes: SplineTerrainMeshes2d,
    cache: &mut SplineTerrainCache2d,
) -> Result<(), SplineTerrainError> {
    let closed = meshes.collider_outline.closed;
    let polygon = meshes
        .occluder_outline
        .as_ref()
        .filter(|_| closed)
        .map(|points| LightOccluderShape2d::polygon(points.clone()))
        .transpose()?;
    let count = usize::from(meshes.fill.is_some()) + meshes.strips.len();
    cache.handles = (0..count)
        .map(|_| allocate_anonymous_handle())
        .collect::<Result<_, _>>()?;
    let draws = meshes
        .fill
        .into_iter()
        .map(|mesh| (mesh, false))
        .chain(meshes.strips.into_iter().map(|(_, mesh)| (mesh, true)));
    for (&handle, (geometry, edge)) in cache.handles.iter().zip(draws) {
        assets.insert(handle, geometry);
        let image = if edge {
            terrain.profile.edge_image
        } else {
            terrain.profile.fill_image
        };
        let mut mesh = Mesh2d::new(handle)
            .with_layer(terrain.layer)
            .with_z_order(if edge {
                terrain.z_order.next_up()
            } else {
                terrain.z_order
            });
        mesh.texture = image.map(TextureRef::product);
        cache
            .children
            .push(commands.spawn((ChildOf(entity), layers, mesh)).id());
    }
    if terrain.generate_collider {
        commands.entity(entity).try_insert(meshes.collider_outline);
    }
    if let Some(shape) = polygon {
        cache.polygon = true;
        commands.entity(entity).try_insert(shape);
    } else if let Some(points) = meshes.occluder_outline {
        // The lighting contract has rectangles and closed polygons. A thin
        // oriented rectangle per segment leaves an open ridge unsealed.
        for pair in points.windows(2) {
            let delta = pair[1] - pair[0];
            let center = pair[0].midpoint(pair[1]);
            let transform =
                Transform::from_xy(center.x, center.y).with_rotation_z(delta.to_angle());
            let blocker = LightOccluder2d::rect(Vec2::new(delta.length(), terrain.curve_tolerance));
            cache.children.push(
                commands
                    .spawn((ChildOf(entity), layers, transform, blocker))
                    .id(),
            );
        }
    }
    Ok(())
}

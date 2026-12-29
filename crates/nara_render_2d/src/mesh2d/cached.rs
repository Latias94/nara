//! Revisioned local geometry. Entity transforms never enter the cache key.

use nara_asset::{Assets, Handle};
use nara_core::{
    Affine2, Vec2,
    geom2d::{self, FillStyle2d, Path2d, StrokeStyle2d},
};
use nara_ecs::{
    Commands, Component, DetectChanges, DetectChangesMut, Entity, Has, Query, ResMut,
    bevy_ecs::{lifecycle::HookContext, world::DeferredWorld},
};
use nara_render_data::Aabb2d;
use nara_scene::spatial::Transform;

use super::{Mesh2d, Mesh2dAsset, Mesh2dError, mesh_contains_point};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CacheStats {
    pub builds: u64,
    pub hits: u64,
}

/// Paints are composited in fill, then stroke order. All dimensions are local
/// units. At 1:1 scale a feather of one covers one pixel. The shared feather
/// overrides the stroke's own feather so both paints use the same AA policy.
#[derive(Debug, Clone, PartialEq)]
pub struct PathStyle2d {
    pub fill: Option<[f32; 4]>,
    pub stroke: Option<(StrokeStyle2d, [f32; 4])>,
    pub tolerance: f32,
    pub aa_feather_px: f32,
}

impl Default for PathStyle2d {
    fn default() -> Self {
        Self {
            fill: Some([1.; 4]),
            stroke: None,
            tolerance: 0.25,
            aa_feather_px: 1.,
        }
    }
}

#[derive(Clone, Debug)]
pub struct CachedPath2d {
    path: Path2d,
    style: PathStyle2d,
    revision: u64,
    cached: Option<Mesh2dAsset>,
    stats: CacheStats,
}

impl CachedPath2d {
    pub fn new(path: Path2d, style: PathStyle2d) -> Self {
        Self {
            path,
            style,
            revision: 0,
            cached: None,
            stats: CacheStats::default(),
        }
    }
    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn stats(&self) -> CacheStats {
        self.stats
    }

    pub fn path(&self) -> &Path2d {
        &self.path
    }
    pub fn style(&self) -> &PathStyle2d {
        &self.style
    }
    pub fn set_path(&mut self, path: Path2d) {
        if self.path != path {
            self.path = path;
            self.invalidate();
        }
    }
    pub fn set_style(&mut self, style: PathStyle2d) {
        if self.style != style {
            self.style = style;
            self.invalidate();
        }
    }
    fn invalidate(&mut self) {
        self.cached = None;
        self.revision = self.revision.wrapping_add(1);
    }
    fn build(&self) -> Result<Mesh2dAsset, Mesh2dError> {
        let mut layers = Vec::with_capacity(2);
        let fill;
        let stroke;
        if let Some(color) = self.style.fill {
            fill = geom2d::triangulate_fill(
                &self.path,
                &FillStyle2d {
                    tolerance: self.style.tolerance,
                    feather_width: self.style.aa_feather_px,
                },
            )?;
            layers.push((&fill, color));
        }
        if let Some((style, color)) = &self.style.stroke {
            let mut style = style.clone();
            style.feather_width = self.style.aa_feather_px;
            stroke = geom2d::tessellate_stroke(&self.path, &style, self.style.tolerance)?;
            layers.push((&stroke, *color));
        }
        if layers.is_empty() {
            return Err(Mesh2dError::InvalidGeometry("path needs fill or stroke"));
        }
        Mesh2dAsset::from_geom_layers(&layers)
    }

    /// Multiple edits coalesce into one build. Failed revisions never serve stale geometry.
    pub fn mesh(&mut self) -> Result<&Mesh2dAsset, Mesh2dError> {
        if self.cached.is_none() {
            self.cached = Some(self.build()?);
            self.stats.builds += 1;
        } else {
            self.stats.hits += 1;
        }
        Ok(self.cached.as_ref().expect("initialized above"))
    }

    pub fn bounds(&mut self) -> Result<Aabb2d, Mesh2dError> {
        let mesh = self.mesh()?;
        Ok(Aabb2d {
            min: mesh.bounds_min(),
            max: mesh.bounds_max(),
        })
    }

    pub fn contains_point(&mut self, point: Vec2) -> Result<bool, Mesh2dError> {
        Ok(mesh_contains_point(
            self.mesh()?,
            Affine2::IDENTITY,
            point,
            None,
        ))
    }

    /// Local Euclidean distance to the filled triangles, zero inside the shape.
    pub fn hit_test_distance(&mut self, point: Vec2) -> Result<f32, Mesh2dError> {
        if !point.is_finite() {
            return Err(Mesh2dError::InvalidGeometry(
                "expected a finite query point",
            ));
        }
        let mesh = self.mesh()?;
        if mesh_contains_point(mesh, Affine2::IDENTITY, point, None) {
            return Ok(0.0);
        }
        let p = point.as_dvec2();
        let mut best = f64::INFINITY;
        for &triangle in mesh.solid_triangles() {
            let [a, b, c] = triangle.map(|i| mesh.vertices()[i as usize].position.as_dvec2());
            for (start, end) in [(a, b), (b, c), (c, a)] {
                let edge = end - start;
                let t = (p - start).dot(edge) / edge.length_squared();
                best = best.min(p.distance_squared(start + edge * t.clamp(0.0, 1.0)));
            }
        }
        Ok(best.sqrt() as f32)
    }
}

/// Mesh2dPlugin owns the generated mesh slot. Other instance fields (tint,
/// texture, painter order) may be edited independently on the resulting Mesh2d.
#[derive(Debug, Clone, Component)]
#[require(Transform)]
#[component(on_remove = remove_shape)]
pub struct VectorShape2d(pub CachedPath2d);

impl VectorShape2d {
    pub fn new(path: Path2d, style: PathStyle2d) -> Self {
        Self(CachedPath2d::new(path, style))
    }
}

#[derive(Debug, Component, thiserror::Error)]
pub enum VectorShapeError {
    #[error(transparent)]
    Geometry(#[from] Mesh2dError),
    #[error(transparent)]
    Asset(#[from] nara_asset::AssetError),
}

#[derive(Component)]
pub(super) struct VectorMesh(Handle<Mesh2dAsset>);

fn remove_shape(mut world: DeferredWorld, ctx: HookContext) {
    let owned = world.get::<VectorMesh>(ctx.entity).map(|slot| slot.0);
    let remove_mesh =
        owned.is_some_and(|h| world.get::<Mesh2d>(ctx.entity).is_some_and(|m| m.mesh == h));
    if let Some(handle) = owned
        && let Some(mut assets) = world.get_resource_mut::<Assets<Mesh2dAsset>>()
    {
        assets.remove(handle);
    }
    let mut commands = world.commands();
    let mut node = commands.entity(ctx.entity);
    if remove_mesh {
        node.try_remove::<Mesh2d>();
    }
    node.try_remove::<(VectorMesh, VectorShapeError)>();
}

type Shapes<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static mut VectorShape2d,
        Option<&'static Mesh2d>,
        Option<&'static VectorMesh>,
        Has<VectorShapeError>,
    ),
>;

pub(super) fn hydrate(
    mut commands: Commands,
    mut shapes: Shapes,
    mut assets: ResMut<Assets<Mesh2dAsset>>,
) {
    for (entity, mut shape, instance, slot, failed) in &mut shapes {
        if failed && !shape.is_changed() {
            continue;
        }
        let mut node = commands.entity(entity);
        let result = (|| -> Result<(), VectorShapeError> {
            let geometry = shape.bypass_change_detection().0.mesh()?;
            let handle = if let Some(slot) = slot {
                slot.0
            } else {
                let handle = nara_asset::allocate_anonymous_handle()?;
                node.try_insert(VectorMesh(handle));
                handle
            };
            if assets
                .get(handle)
                .is_none_or(|old| !std::ptr::eq(old.vertices(), geometry.vertices()))
            {
                assets.insert(handle, geometry.clone());
            }
            if failed {
                node.try_remove::<VectorShapeError>();
            }
            if instance.is_none_or(|m| m.mesh != handle) {
                let mut mesh = instance.cloned().unwrap_or_else(|| Mesh2d::new(handle));
                mesh.mesh = handle;
                node.try_insert(mesh);
            }
            Ok(())
        })();
        if let Err(err) = result {
            if let Some(slot) = slot {
                assets.remove(slot.0);
                if instance.is_some_and(|m| m.mesh == slot.0) {
                    node.try_remove::<Mesh2d>();
                }
            }
            node.try_insert(err);
        }
    }
}

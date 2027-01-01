use super::*;

#[derive(PartialEq, Eq)]
struct TileCamera {
    origin: [u32; 3],
    clip: [u32; 16],
}

// Each view has a fixed visibility mask and immutable indexed surfaces for this
// extraction. Cache an entire pass, including misses, with one lookup per camera.
#[derive(Default)]
pub(super) struct TileCache {
    passes: Vec<(TileCamera, Range<usize>)>,
    visible: Vec<(usize, VisibleTiles)>,
}

impl TileCache {
    pub(super) fn get(
        &mut self,
        surfaces: &[crate::gpu::Surface<Arc<Terrain3d>>],
        geometry: &HashMap<Entity, apron::TileGeometry>,
        mask: &nara_render_3d::ViewVisibility,
        origin: Vec3,
        clip: Mat4,
    ) -> &[(usize, VisibleTiles)] {
        let camera = TileCamera {
            origin: origin.to_array().map(f32::to_bits),
            clip: clip.to_cols_array().map(f32::to_bits),
        };
        if let Some((_, range)) = self.passes.iter().find(|(key, _)| *key == camera) {
            return &self.visible[range.clone()];
        }
        let start = self.visible.len();
        let frustum = SurfaceFrustum::relative(clip, origin);
        for (index, surface) in surfaces.iter().enumerate() {
            if !mask.sees(surface.entity, surface.component.settings.render_layers) {
                continue;
            }
            let eye = surface.local_eye(origin);
            if eye.into_iter().all(f64::is_finite)
                && let Some(tiles) = visible_tiles(
                    surface,
                    eye,
                    frustum.as_ref(),
                    geometry[&surface.entity].steps,
                )
            {
                self.visible.push((index, tiles));
            }
        }
        self.passes.push((camera, start..self.visible.len()));
        &self.visible[start..]
    }
}

pub(super) fn terrain_bounds(surface: &crate::gpu::Surface<Arc<Terrain3d>>) -> Option<Aabb3d> {
    let terrain = &surface.component;
    let field = &terrain.heightfield;
    let half = field.size() * 0.5;
    let (low, high) = field.height_range();
    let snow = 0.04 / surface.world_from_local.matrix3.y_axis.length().max(0.0001);
    let skirt = terrain.settings.skirt_depth;
    Aabb3d::new(
        Vec3::new(-half.x, low - skirt, -half.y),
        Vec3::new(half.x, high + snow, half.y),
    )
}

pub(super) fn visible_tiles(
    surface: &crate::gpu::Surface<Arc<Terrain3d>>,
    eye: [f64; 3],
    frustum: Option<&SurfaceFrustum>,
    edge_steps: [f32; 4],
) -> Option<VisibleTiles> {
    let terrain = &surface.component;
    let field = &terrain.heightfield;
    let resolution = ring_resolution(terrain.settings.ring_grid_resolution);
    let count = effective_ring_count(field, resolution, terrain.settings.lod_rings);
    let transform = surface.world_from_local;
    let visible = |bounds| frustum.is_none_or(|f| f.intersects(bounds, transform, 0.01));
    let bounds = terrain_bounds(surface);
    if bounds.is_some_and(|bounds| !visible(bounds)) {
        return None;
    }
    let transforms = ring_transforms(field, eye, count);
    let mut quadrants = [0; MAX_RINGS];
    let last = Vec2::new((field.columns() - 1) as f32, (field.rows() - 1) as f32);
    let local = |p: Vec2| ((p / last).clamp(Vec2::ZERO, Vec2::ONE) - 0.5) * field.size();
    // A shared border can move half a coarse interval tangentially. Keep the
    // full vertical range even for cutout tiles since coverage is per fragment.
    let [west, north, east, south] = edge_steps;
    let snap = 0.5 * Vec2::new(north.max(south), west.max(east));
    for level in 0..count {
        let [x, z, step, _] = transforms[level];
        let center = Vec2::new(x, z);
        let radius = resolution as f32 * 0.5 * step;
        // The inner edge moves toward the previous ring's anchor by at most half a step.
        let shift = if level == 0 { 0.0 } else { step * 0.5 };
        for q in 0..4 {
            let start = center
                - Vec2::new(
                    if q & 1 == 0 { radius } else { 0.0 },
                    if q & 2 == 0 { radius } else { 0.0 },
                );
            let lo = local(start - snap);
            let hi = local(start + (radius + shift) + snap);
            let tile = bounds.and_then(|b| {
                Aabb3d::new(
                    Vec3::new(lo.x, b.min().y, lo.y),
                    Vec3::new(hi.x, b.max().y, hi.y),
                )
            });
            if tile.is_none_or(visible) {
                quadrants[level] |= 1 << q;
            }
        }
    }
    quadrants.iter().any(|&q| q != 0).then_some(VisibleTiles {
        count,
        transforms,
        quadrants,
    })
}

impl TerrainDraw {
    // Keep the common fully visible case at two calls. Equal adjacent ring masks
    // can share an instanced draw, including when only part of the ring is visible.
    pub(super) fn ranges(&self, mut emit: impl FnMut(Range<u32>, Range<u32>)) -> usize {
        let mut calls = 0;
        let mut level = 0;
        while level < MAX_RINGS {
            let start = level;
            let mask = self.quadrants[start];
            level += 1;
            if start > 0 {
                while level < MAX_RINGS && self.quadrants[level] == mask {
                    level += 1;
                }
            }
            if mask == 0 {
                continue;
            }
            let mut draw = |indices| {
                calls += 1;
                emit(indices, start as u32..level as u32);
            };
            if mask == 15 {
                let first = if start == 0 { 0 } else { self.center_indices };
                draw(first..self.total_indices);
                continue;
            }
            let mut remaining = mask;
            while remaining != 0 {
                let first = remaining.trailing_zeros();
                let end = first + (remaining >> first).trailing_ones();
                remaining &= !((1 << end) - 1);
                if start == 0 {
                    let stride = self.center_indices / 4;
                    draw(first * stride..end * stride);
                }
                let stride = (self.total_indices - self.center_indices) / 4;
                draw(self.center_indices + first * stride..self.center_indices + end * stride);
            }
        }
        calls
    }
}

#[test]
fn tile_cache_reuses_exact_passes_and_retires_with_target() {
    use nara_core::ViewMapping3d;
    use nara_scene::spatial::{GlobalTransform, InheritedVisibility};

    let mut world = World::new();
    let camera = world.spawn_empty().id();
    let frame = crate::gpu::test_frame(
        &world,
        [(camera, ViewMapping3d::new(Mat4::IDENTITY).unwrap())],
    );
    let id = frame.views()[0].id;
    for height in [0.0, 0.5] {
        world.spawn((
            Terrain3d::new(
                crate::Heightfield3dAsset::flat(5, 5, Vec2::splat(4.0), height).unwrap(),
            ),
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
        ));
    }
    let mut feature = TerrainFeature3d::default();
    feature.extract(&world, &[&frame]);
    let pass = |origin, clip| feature.cascade_stability(id, origin, clip);
    let first = pass(Vec3::ZERO, Mat4::IDENTITY);
    assert!(matches!(first, ShadowStability::Stable { .. }));
    assert_eq!(first, pass(Vec3::ZERO, Mat4::IDENTITY));
    {
        let views = feature.views.lock().unwrap();
        assert_eq!(views[&id].tiles.passes.len(), 1);
        assert_eq!(views[&id].tiles.visible.len(), 2);
    }
    let shifted = Mat4::from_translation(Vec3::X * 100.0);
    assert_eq!(pass(Vec3::ZERO, shifted), ShadowStability::Inactive);
    assert_eq!(pass(Vec3::ZERO, shifted), ShadowStability::Inactive);
    assert_eq!(
        pass(Vec3::Z * 100.0, Mat4::IDENTITY),
        ShadowStability::Inactive
    );
    assert_eq!(feature.views.lock().unwrap()[&id].tiles.passes.len(), 3);
    feature.finish_target(&frame, false);
    assert!(feature.views.lock().unwrap().is_empty());
}

#[test]
fn terrain_tiles_use_the_pass_frustum_and_include_skirts() {
    use nara_core::{Affine3A, Vec2, camera::rh::proj::directx};
    let mut terrain =
        Terrain3d::new(crate::Heightfield3dAsset::flat(129, 129, Vec2::splat(128.0), 0.0).unwrap());
    terrain.settings.skirt_depth = 2.0;
    terrain.settings.ring_grid_resolution = 32;
    let origin = Vec3::new(50000.0, 0.0, 0.0);
    let surface = crate::gpu::Surface::new(
        Entity::PLACEHOLDER,
        Arc::new(terrain),
        Affine3A::from_translation(origin),
    )
    .unwrap();
    let tiles = |x, y, z| {
        let clip = directx::orthographic(x, x + 3.0, y, y + 0.2, z + 3.0, z);
        let frustum = SurfaceFrustum::relative(clip, origin).unwrap();
        visible_tiles(&surface, [0.0; 3], Some(&frustum), [0.; 4])
    };
    assert!(tiles(80.0, 0.0, 1.0).is_none());
    let visible = tiles(5.0, -1.0, 4.0).unwrap();
    assert_eq!(visible.quadrants[0], 0b0010);
    let far = tiles(40.0, 0.02, 30.0).unwrap();
    assert_eq!(far.quadrants[0], 0);
    assert!(far.quadrants.iter().any(|&q| q != 0));
}

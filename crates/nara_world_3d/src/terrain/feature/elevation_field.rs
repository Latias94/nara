//! World-space far-shadow elevation. One queue write updates both cascades for all
//! receivers. Neither camera motion nor the current clipmap rings affect the raster.
use super::{
    apron::{Tile, TileGeometry},
    *,
};
use crate::WorldRectXz3d as Rect;
use nara_render_3d::ViewVisibility;
use nara_render_core::gpu::MeteredAllocation;

const SIDE: usize = 256;
const AREA: usize = SIDE * SIDE;
const NO_BLOCKER: f32 = -1.0e30;

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable, Default)]
pub(super) struct Uniform {
    detail: [f32; 4],
    horizon: [f32; 4],
    params: [f32; 4],
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct Binding {
    pub(super) view: wgpu::TextureView,
    pub(super) id: GpuAllocationId,
}

struct Image {
    texture: MeteredAllocation<wgpu::Texture>,
    binding: Binding,
}

impl Image {
    fn new(gpu: &mut RenderFeature3dPrepare<'_, '_>, side: u32) -> Result<Self, WgpuRenderError> {
        let texture = gpu.uploads().create_texture(
            &wgpu::TextureDescriptor {
                label: Some("nara_terrain3d_elevation"),
                size: wgpu::Extent3d {
                    width: side,
                    height: side,
                    depth_or_array_layers: 2,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::R32Float,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            },
            None,
        )?;
        let view = texture
            .get(gpu.epoch)?
            .create_view(&wgpu::TextureViewDescriptor {
                dimension: Some(wgpu::TextureViewDimension::D2Array),
                ..Default::default()
            });
        Ok(Self {
            binding: Binding {
                view,
                id: texture.id(),
            },
            texture,
        })
    }

    fn write(
        &self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        data: &[f32],
    ) -> Result<(), WgpuRenderError> {
        let texture = self.texture.get(gpu.epoch)?;
        gpu.uploads().write_texture(
            texture.as_image_copy(),
            bytemuck::cast_slice(data),
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(4 * texture.width()),
                rows_per_image: Some(texture.height()),
            },
            texture.size(),
        );
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct Cache {
    fallback: Option<Image>,
    // Cameras with explicit entity exclusions cannot share a queue-written field
    // with an unrestricted view of the same layers in the same submission.
    fields: HashMap<(RenderLayers, Option<RenderViewId>), Field>,
    frame: u64,
}

#[derive(Default)]
struct Field {
    checked: bool,
    last_used: u64,
    indices: Vec<usize>,
    resident: Option<(Image, Domain, u64)>,
}

pub(super) struct Scene<'a> {
    pub(super) tiles: &'a [Tile],
    pub(super) geometry: &'a HashMap<Entity, TileGeometry>,
    pub(super) snapshots: &'a HashMap<Entity, TerrainSnapshot>,
    pub(super) visibility: &'a ViewVisibility,
    pub(super) view: RenderViewId,
}

impl Cache {
    pub(super) fn begin_extraction(&mut self, frame: u64) {
        self.frame = frame;
        self.fields.retain(|_, field| {
            field.checked = false;
            frame - field.last_used <= crate::GpuRetentionPolicy::TERRAIN.evict_idle_submissions
        });
    }

    pub(super) fn fallback(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
    ) -> Result<Binding, WgpuRenderError> {
        if let Some(image) = &self.fallback {
            return Ok(image.binding.clone());
        }
        let image = Image::new(gpu, 1)?;
        image.write(gpu, &[NO_BLOCKER; 2])?;
        Ok(self.fallback.insert(image).binding.clone())
    }

    pub(super) fn prepare(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        scene: &Scene<'_>,
        receiver: &Tile,
        raster_origin: Vec3,
    ) -> Result<(Binding, Uniform), WgpuRenderError> {
        let settings = &receiver.component.settings;
        if settings.far_shadow_steps == 0 || finite(settings.far_shadow_max_distance, 0.) <= 0. {
            return Ok((self.fallback(gpu)?, Uniform::default()));
        }
        let visible = scene.visibility.layers();
        let layers = RenderLayers::from_bits(visible.bits() & settings.render_layers.bits());
        let restricted = (*scene.visibility != ViewVisibility::from(visible)).then_some(scene.view);
        let field = self.fields.entry((layers, restricted)).or_default();
        if !field.checked {
            let signature = scene.collect(layers, &mut field.indices);
            if !field.indices.is_empty()
                && field
                    .resident
                    .as_ref()
                    .is_none_or(|(_, _, old)| *old != signature)
            {
                let (domain, data) = scene.raster(&field.indices);
                if let Some((image, old_domain, old_signature)) = &mut field.resident {
                    image.write(gpu, &data)?;
                    *old_domain = domain;
                    *old_signature = signature;
                } else {
                    let image = Image::new(gpu, SIDE as u32)?;
                    image.write(gpu, &data)?;
                    field.resident = Some((image, domain, signature));
                }
            }
            field.checked = true;
        }
        if !field.indices.is_empty()
            && let Some((image, domain, _)) = &field.resident
        {
            field.last_used = self.frame;
            let origin = crate::coordinates::WorldCoordResolver::new(
                gpu.frame_packet().world_origin_offset(),
                receiver.origin_exempt,
            )
            .absolute(raster_origin);
            let overlap = if settings.cast_shadows {
                domain.overlaps.contains(&receiver.entity)
            } else {
                let bounds = footprint(receiver, scene.geometry[&receiver.entity].anchor);
                domain
                    .footprints
                    .iter()
                    .any(|&other| intersects(bounds, other))
            };
            return Ok((image.binding.clone(), domain.uniform(origin, overlap)));
        }
        Ok((self.fallback(gpu)?, Uniform::default()))
    }
}

fn intersects(a: Rect, b: Rect) -> bool {
    a.min_x < b.max_x && a.max_x > b.min_x && a.min_z < b.max_z && a.max_z > b.min_z
}

fn footprint(tile: &Tile, anchor: [f64; 3]) -> Rect {
    let field = &tile.component.heightfield;
    let m = Mat3::from(tile.world_from_local.matrix3).as_dmat3();
    let half = field.size().as_dvec2() * 0.5;
    let (lo, hi) = field.height_range();
    let span = m.x_axis.abs() * half.x + m.z_axis.abs() * half.y;
    let a = m.y_axis * f64::from(lo);
    let b = m.y_axis * f64::from(hi);
    let min = a.min(b) - span;
    let max = a.max(b) + span;
    Rect {
        min_x: anchor[0] + min.x,
        max_x: anchor[0] + max.x,
        min_z: anchor[2] + min.z,
        max_z: anchor[2] + max.z,
    }
}

#[derive(Clone, Copy, Default, PartialEq)]
struct Grid {
    x: f64,
    z: f64,
    dx: f64,
    dz: f64,
}

impl Grid {
    fn enclosing(rects: &[Rect]) -> Self {
        let Some(r) = rects.iter().copied().reduce(|a, b| Rect {
            min_x: a.min_x.min(b.min_x),
            min_z: a.min_z.min(b.min_z),
            max_x: a.max_x.max(b.max_x),
            max_z: a.max_z.max(b.max_z),
        }) else {
            return Self::default();
        };
        let dx = (r.max_x - r.min_x) / (SIDE - 2) as f64;
        let dz = (r.max_z - r.min_z) / (SIDE - 2) as f64;
        if dx <= 0. || dz <= 0. {
            return Self::default();
        }
        Self {
            x: r.min_x - dx,
            z: r.min_z - dz,
            dx,
            dz,
        }
    }

    fn relative(self, origin: [f64; 3]) -> [f32; 4] {
        if self.dx == 0. {
            return [0.; 4];
        }
        [
            (self.x - origin[0]) as f32,
            (self.z - origin[2]) as f32,
            (1. / (self.dx * SIDE as f64)) as f32,
            (1. / (self.dz * SIDE as f64)) as f32,
        ]
    }

    fn visit(self, bounds: Rect, mut visit: impl FnMut(usize, f64, f64)) {
        if self.dx == 0. {
            return;
        }
        let range = |lo: f64, hi: f64, start: f64, step: f64| {
            ((lo - start) / step) as usize..(((hi - start) / step).ceil() as usize).min(SIDE)
        };
        let columns = range(bounds.min_x, bounds.max_x, self.x, self.dx);
        for row in range(bounds.min_z, bounds.max_z, self.z, self.dz) {
            let z = self.z + (row as f64 + 0.5) * self.dz;
            for col in columns.clone() {
                let x = self.x + (col as f64 + 0.5) * self.dx;
                visit(row * SIDE + col, x, z);
            }
        }
    }
}

struct Domain {
    detail: Grid,
    horizon: Grid,
    base_y: f64,
    overlaps: HashSet<Entity>,
    footprints: Vec<Rect>,
}

impl Domain {
    fn uniform(&self, origin: [f64; 3], overlap: bool) -> Uniform {
        let flags = u32::from(self.detail.dx > 0.)
            | (u32::from(self.horizon.dx > 0.) << 1)
            | (u32::from(overlap) << 2);
        Uniform {
            detail: self.detail.relative(origin),
            horizon: self.horizon.relative(origin),
            params: [
                (self.base_y - origin[1]) as f32,
                self.detail.dx.max(self.detail.dz) as f32,
                self.horizon.dx.max(self.horizon.dz) as f32,
                flags as f32,
            ],
        }
    }
}

impl Scene<'_> {
    // The immutable height ID survives splat-only edits. Absolute anchors survive
    // origin rebases. Hash neither the apron nor any receiver's shadow settings.
    fn collect(&self, layers: RenderLayers, indices: &mut Vec<usize>) -> u64 {
        indices.clear();
        indices.extend(self.tiles.iter().enumerate().filter_map(|(i, tile)| {
            let settings = &tile.component.settings;
            (settings.cast_shadows
                && layers.intersects(settings.render_layers)
                && self.visibility.sees(tile.entity, settings.render_layers))
            .then_some(i)
        }));
        indices.sort_unstable_by_key(|&i| {
            (
                self.tiles[i].component.settings.is_vista,
                self.tiles[i].entity,
            )
        });
        let mut hash = DefaultHasher::new();
        for &i in indices.iter() {
            let tile = &self.tiles[i];
            let anchor = self.geometry[&tile.entity].anchor;
            tile.entity.hash(&mut hash);
            tile.component.heightfield.id().hash(&mut hash);
            let settings = &tile.component.settings;
            settings.is_vista.hash(&mut hash);
            self.snapshots[&tile.entity].hole_signature.hash(&mut hash);
            for r in settings
                .cutouts()
                .take(crate::TerrainSettings3d::MAX_CUTOUTS)
            {
                [r.min_x, r.min_z, r.max_x, r.max_z]
                    .map(f64::to_bits)
                    .hash(&mut hash);
            }
            anchor.map(f64::to_bits).hash(&mut hash);
            tile.world_from_local
                .matrix3
                .to_cols_array()
                .map(f32::to_bits)
                .hash(&mut hash);
        }
        hash.finish()
    }

    fn raster(&self, indices: &[usize]) -> (Domain, Vec<f32>) {
        let mut base_y = f64::INFINITY;
        let footprints: Vec<_> = indices
            .iter()
            .map(|&i| {
                let tile = &self.tiles[i];
                let anchor = self.geometry[&tile.entity].anchor;
                base_y = base_y.min(anchor[1]);
                footprint(tile, anchor)
            })
            .collect();
        let split = indices.partition_point(|&i| !self.tiles[i].component.settings.is_vista);
        let detail = Grid::enclosing(&footprints[..split]);
        let horizon = Grid::enclosing(&footprints);
        let mut overlaps = HashSet::new();
        // Strict interior intersections exclude stitched borders. A parent vista
        // cannot contribute anywhere inside a solid detail receiver.
        let mut order: Vec<_> = (0..indices.len()).collect();
        order.sort_unstable_by(|&a, &b| footprints[a].min_x.total_cmp(&footprints[b].min_x));
        for (pos, &a) in order.iter().enumerate() {
            for &b in &order[pos + 1..] {
                if footprints[b].min_x >= footprints[a].max_x {
                    break;
                }
                if intersects(footprints[a], footprints[b]) {
                    if a >= split || b < split {
                        overlaps.insert(self.tiles[indices[a]].entity);
                    }
                    if b >= split || a < split {
                        overlaps.insert(self.tiles[indices[b]].entity);
                    }
                }
            }
        }
        let mut data = vec![NO_BLOCKER; 2 * AREA];
        let (near, far) = data.split_at_mut(AREA);
        let mut covered = vec![false; AREA];
        for (pos, &i) in indices.iter().enumerate() {
            let tile = &self.tiles[i];
            let anchor = self.geometry[&tile.entity].anchor;
            let caster = Caster::new(tile, anchor, base_y);
            if pos < split && detail != horizon {
                caster.visit(detail, footprints[pos], |idx, height| {
                    if let Some(h) = height {
                        near[idx] = near[idx].max(h);
                    }
                });
            }
            caster.visit(horizon, footprints[pos], |idx, height| {
                if pos < split {
                    // A hole owns its footprint even when it writes no height.
                    // Other detail surfaces at the same texel remain eligible.
                    covered[idx] = true;
                } else if covered[idx] {
                    return;
                }
                if let Some(h) = height {
                    far[idx] = far[idx].max(h);
                }
            });
            if pos + 1 == split && detail == horizon {
                near.copy_from_slice(far);
            }
        }
        (
            Domain {
                detail,
                horizon,
                base_y,
                overlaps,
                footprints,
            },
            data,
        )
    }
}

struct Caster<'a> {
    tile: &'a Tile,
    anchor: [f64; 3],
    y_offset: f64,
    holes: Option<std::borrow::Cow<'a, [u8]>>,
    cutouts: Vec<Rect>,
}

impl<'a> Caster<'a> {
    fn new(tile: &'a Tile, anchor: [f64; 3], base_y: f64) -> Self {
        let field = &tile.component.heightfield;
        let settings = &tile.component.settings;
        Self {
            tile,
            anchor,
            y_offset: anchor[1] - base_y,
            holes: settings.canonical_holes(field.rows(), field.columns()),
            cutouts: settings
                .cutouts()
                .take(crate::TerrainSettings3d::MAX_CUTOUTS)
                .collect(),
        }
    }

    fn carved(&self, cell: usize) -> bool {
        self.holes
            .as_ref()
            .is_some_and(|mask| mask[cell / 8] & (1 << (cell % 8)) != 0)
    }

    fn visit(&self, grid: Grid, bounds: Rect, mut emit: impl FnMut(usize, Option<f32>)) {
        let field = &self.tile.component.heightfield;
        let m = Mat3::from(self.tile.world_from_local.matrix3).as_dmat3();
        if m.y_axis.x != 0. || m.y_axis.z != 0. {
            self.visit_projected(grid, emit);
            return;
        }
        let inv = m.inverse();
        let size = field.size().as_dvec2();
        let nx = field.columns() - 1;
        let nz = field.rows() - 1;
        let samples = field.heights();
        let scale = f64::from(field.height_scale()) * m.y_axis.y;
        // Preserve sub-texel crests on minified upright grids. Never dilate a
        // carved or cut-out surface across an opening. Center sampling also keeps
        // the common magnified case independent of the source resolution.
        let rx = 0.5 * grid.dx * inv.x_axis.x.abs() * nx as f64 / size.x;
        let rz = 0.5 * grid.dz * inv.z_axis.z.abs() * nz as f64 / size.y;
        let preserve_crests = (rx > 1. || rz > 1.)
            && self.holes.is_none()
            && self.cutouts.is_empty()
            && m.x_axis.z == 0.
            && m.z_axis.x == 0.
            && m.x_axis.y == 0.
            && m.z_axis.y == 0.;
        grid.visit(bounds, |idx, x, z| {
            let dx = x - self.anchor[0];
            let dz = z - self.anchor[2];
            let u = inv.x_axis.x * dx + inv.z_axis.x * dz;
            let v = inv.x_axis.z * dx + inv.z_axis.z * dz;
            let px = (u / size.x + 0.5) * nx as f64;
            let pz = (v / size.y + 0.5) * nz as f64;
            if !(0.0..nx as f64).contains(&px)
                || !(0.0..nz as f64).contains(&pz)
                || self.cutouts.iter().any(|rect| rect.contains([x, z]))
            {
                return;
            }
            let col = px as usize;
            let row = pz as usize;
            if self.carved(row * nx + col) {
                emit(idx, None);
                return;
            }
            let a = row * field.columns() + col;
            let b = a + field.columns();
            let blend = |i: usize| {
                f64::from(samples[i]) * (1. - px.fract()) + f64::from(samples[i + 1]) * px.fract()
            };
            let h = blend(a) * (1. - pz.fract()) + blend(b) * pz.fract();
            let mut y = self.y_offset + m.x_axis.y * u + m.z_axis.y * v + h * scale;
            if preserve_crests {
                let vertices = |p: f64, r: f64, n: usize| {
                    let r = r.max(0.5);
                    (p - r).ceil() as usize..((p + r).ceil() as usize).min(n + 1)
                };
                for j in vertices(pz, rz, nz) {
                    for i in vertices(px, rx, nx) {
                        let k = j * field.columns() + i;
                        let peak = |step| {
                            let h = samples[k];
                            (h > samples[k - step] && h >= samples[k + step])
                                || (h >= samples[k - step] && h > samples[k + step])
                        };
                        if (rx > 1. && i > 0 && i < nx && peak(1))
                            || (rz > 1. && j > 0 && j < nz && peak(field.columns()))
                        {
                            y = y.max(self.y_offset + f64::from(samples[k]) * scale);
                        }
                    }
                }
            }
            emit(idx, Some(y as f32));
        });
    }

    // For tilted heightfields a vertical world ray can hit several cells. Rasterize
    // their projected triangles, preserving cell ownership even on folded surfaces.
    fn visit_projected(&self, grid: Grid, mut emit: impl FnMut(usize, Option<f32>)) {
        let field = &self.tile.component.heightfield;
        let m = Mat3::from(self.tile.world_from_local.matrix3).as_dmat3();
        let nx = field.columns() - 1;
        let nz = field.rows() - 1;
        let size = field.size().as_dvec2();
        let vertex = |col: usize, row: usize| {
            let h = field.heights()[row * field.columns() + col] * field.height_scale();
            let p = m.x_axis * ((col as f64 / nx as f64 - 0.5) * size.x)
                + m.y_axis * f64::from(h)
                + m.z_axis * ((row as f64 / nz as f64 - 0.5) * size.y);
            [
                self.anchor[0] + p.x,
                self.anchor[2] + p.z,
                self.y_offset + p.y,
            ]
        };
        for row in 0..nz {
            for col in 0..nx {
                let a = vertex(col, row);
                let b = vertex(col + 1, row);
                let c = vertex(col, row + 1);
                let d = vertex(col + 1, row + 1);
                let carved = self.carved(row * nx + col);
                for [a, b, c] in [[a, b, c], [d, c, b]] {
                    let (bx, bz) = (b[0] - a[0], b[1] - a[1]);
                    let (cx, cz) = (c[0] - a[0], c[1] - a[1]);
                    let det = bx * cz - bz * cx;
                    if det == 0. {
                        continue;
                    }
                    let rect = Rect {
                        min_x: a[0].min(b[0]).min(c[0]),
                        max_x: a[0].max(b[0]).max(c[0]),
                        min_z: a[1].min(b[1]).min(c[1]),
                        max_z: a[1].max(b[1]).max(c[1]),
                    };
                    grid.visit(rect, |idx, x, z| {
                        let u = ((x - a[0]) * cz - (z - a[1]) * cx) / det;
                        let v = ((z - a[1]) * bx - (x - a[0]) * bz) / det;
                        if u >= 0.
                            && v >= 0.
                            && u + v <= 1.
                            && !self.cutouts.iter().any(|rect| rect.contains([x, z]))
                        {
                            emit(
                                idx,
                                (!carved)
                                    .then(|| (a[2] + (b[2] - a[2]) * u + (c[2] - a[2]) * v) as f32),
                            );
                        }
                    });
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Heightfield3dAsset;
    use nara_core::Affine3A;

    fn tile(world: &mut World, x: f32, width: f32, h: f32) -> Tile {
        Tile::new(
            world.spawn_empty().id(),
            Arc::new(Terrain3d::new(
                Heightfield3dAsset::flat(5, 5, Vec2::splat(width), h).unwrap(),
            )),
            Affine3A::from_translation(Vec3::X * x),
        )
        .unwrap()
    }

    fn render(
        world: &World,
        tiles: &[Tile],
        layers: RenderLayers,
        offset: [f64; 3],
    ) -> (u64, Domain, Vec<f32>) {
        let mut geometry = HashMap::new();
        apron::refresh(world, &mut geometry, tiles, offset);
        let snapshots = tiles
            .iter()
            .map(|tile| {
                (
                    tile.entity,
                    TerrainSnapshot {
                        terrain: tile.component.clone(),
                        tick: None,
                        snow_material: OnceLock::new(),
                        hole_signature: resources::hole_signature(&tile.component),
                    },
                )
            })
            .collect();
        let scene = Scene {
            tiles,
            snapshots: &snapshots,
            geometry: &geometry,
            visibility: &ViewVisibility::from(RenderLayers::ALL),
            view: RenderViewId::try_acquire().unwrap(),
        };
        let mut indices = Vec::new();
        let signature = scene.collect(layers, &mut indices);
        let (domain, samples) = scene.raster(&indices);
        assert_eq!(size_of_val(samples.as_slice()), 512 * 1024);
        (signature, domain, samples)
    }

    fn at(grid: Grid, samples: &[f32], x: f64, z: f64) -> f32 {
        let col = ((x - grid.x) / grid.dx).floor() as usize;
        let row = ((z - grid.z) / grid.dz).floor() as usize;
        samples[row * SIDE + col]
    }

    #[test]
    fn detail_owns_carved_cells_but_allows_stacked_detail_and_explicit_cutouts() {
        let mut world = World::new();
        let mut tiles = [
            tile(&mut world, 0., 24., 30.),
            tile(&mut world, 0., 8., 3.),
            tile(&mut world, 2., 2., 8.),
        ];
        let vista = &mut Arc::make_mut(&mut tiles[0].component).settings;
        vista.is_vista = true;
        vista.vista_cutout_rect = Some(Rect {
            min_x: 6.,
            max_x: 8.,
            min_z: -2.,
            max_z: 2.,
        });
        let detail = &mut Arc::make_mut(&mut tiles[1].component).settings;
        detail.holes = vec![0x60, 0x06];
        detail.vista_cutout_rect = Some(Rect {
            min_x: -4.,
            max_x: -2.,
            min_z: -2.,
            max_z: 2.,
        });
        let (signature, d, data) = render(&world, &tiles, RenderLayers::DEFAULT, [0.; 3]);
        assert!(d.overlaps.contains(&tiles[0].entity));
        assert!(d.overlaps.contains(&tiles[1].entity));
        assert!(d.detail.dx < d.horizon.dx);
        for (grid, layer) in [(d.detail, &data[..AREA]), (d.horizon, &data[AREA..])] {
            assert_eq!(at(grid, layer, 0., 0.), NO_BLOCKER);
            assert_eq!(at(grid, layer, 1.5, 0.), 8.);
            assert_eq!(at(grid, layer, 2.5, 0.), 8.);
            assert_eq!(at(grid, layer, 0., 3.), 3.);
        }
        assert_eq!(at(d.detail, &data, -3., 0.), NO_BLOCKER);
        assert_eq!(at(d.horizon, &data[AREA..], -3., 0.), 30.);
        assert_eq!(at(d.horizon, &data[AREA..], 7., 0.), NO_BLOCKER);
        tiles.reverse();
        let (reordered, _, other) = render(&world, &tiles, RenderLayers::DEFAULT, [0.; 3]);
        assert_eq!(signature, reordered);
        assert_eq!(data, other);
        Arc::make_mut(&mut tiles[1].component)
            .settings
            .holes
            .clear();
        let (solid, d, data) = render(&world, &tiles, RenderLayers::DEFAULT, [0.; 3]);
        assert_ne!(signature, solid);
        assert_eq!(at(d.horizon, &data[AREA..], 0., 0.), 3.);
    }

    #[test]
    fn disjoint_layers_and_noncasters_cannot_pollute_the_horizon() {
        let mut world = World::new();
        let mut tiles = [
            tile(&mut world, 0., 8., 2.),
            tile(&mut world, 0., 16., 9.),
            tile(&mut world, 0., 80., 50.),
        ];
        let vista = &mut Arc::make_mut(&mut tiles[1].component).settings;
        vista.is_vista = true;
        vista.render_layers = RenderLayers::layer(1);
        Arc::make_mut(&mut tiles[2].component).settings.cast_shadows = false;
        for (layer, expected) in [(0, 2.), (1, 9.)] {
            let (_, d, data) = render(&world, &tiles, RenderLayers::layer(layer), [0.; 3]);
            assert_eq!(d.footprints.len(), 1);
            assert!(d.overlaps.is_empty());
            assert_eq!(at(d.horizon, &data[AREA..], 0., 0.), expected);
            assert_eq!(
                d.uniform([0.; 3], false).params[3],
                if layer == 0 { 3. } else { 2. }
            );
            if layer == 1 {
                assert!(data[..AREA].iter().all(|&v| v == NO_BLOCKER));
            }
        }
    }

    #[test]
    fn all_48_casters_survive_large_coordinate_rebasing_and_layer_resampling() {
        let mut world = World::new();
        let tiles: Vec<_> = (0..48)
            .map(|i| tile(&mut world, i as f32 * 64., 64., i as f32 + 0.125))
            .collect();
        let offset = [1.0e10, 1.0e11, -1.0e10];
        let (_, d, data) = render(&world, &tiles, RenderLayers::DEFAULT, offset);
        assert!(d.overlaps.is_empty());
        let u = d.uniform(offset, false);
        assert_eq!(u.params[0], 0.);
        assert!((u.detail[0] + 32. + u.params[1]).abs() < 1e-5);
        assert_eq!(&data[..AREA], &data[AREA..]);
        for i in 0..48 {
            let x = offset[0] + f64::from(i) * 64.;
            assert_eq!(at(d.detail, &data, x, offset[2]), i as f32 + 0.125);
        }
    }

    #[test]
    fn inverse_and_projected_rasterization_preserve_rotated_and_tilted_heights() {
        let mut world = World::new();
        let mut t = tile(&mut world, 0., 8., 0.);
        Arc::make_mut(&mut t.component).heightfield =
            Arc::new(Heightfield3dAsset::from_fn(5, 5, Vec2::splat(8.), 2., |x, _| x).unwrap());
        for rotation in [
            nara_core::Quat::from_rotation_y(0.7),
            nara_core::Quat::from_rotation_x(0.4),
        ] {
            let pose = Affine3A::from_scale_rotation_translation(
                Vec3::new(2., 3., 1.),
                rotation,
                Vec3::Y * 7.,
            );
            let t = Tile::new(t.entity, t.component.clone(), pose).unwrap();
            let (_, d, data) = render(&world, &[t], RenderLayers::DEFAULT, [0.; 3]);
            let p = pose.transform_point3(Vec3::new(1., 2., 0.));
            let height = at(d.detail, &data, f64::from(p.x), f64::from(p.z));
            // Reconstruct the actual texel center and test the plane in local space.
            let center = |x: f32, start: f64, step: f64| {
                (start + (((f64::from(x) - start) / step).floor() + 0.5) * step) as f32
            };
            let local = pose.inverse().transform_point3(Vec3::new(
                center(p.x, d.detail.x, d.detail.dx),
                height + d.base_y as f32,
                center(p.z, d.detail.z, d.detail.dz),
            ));
            assert!((local.y - 2. * local.x).abs() < 1e-5, "{local:?}");
        }
    }

    #[test]
    fn a_ridge_thinner_than_the_coarse_pitch_survives_minification() {
        let mut world = World::new();
        let mut ridge = tile(&mut world, 0., 64., 0.);
        Arc::make_mut(&mut ridge.component).heightfield = Arc::new(
            Heightfield3dAsset::from_fn(5, 1025, Vec2::splat(64.), 1., |x, _| {
                if x == 0. { 7. } else { 0. }
            })
            .unwrap(),
        );
        let (_, d, data) = render(&world, &[ridge], RenderLayers::DEFAULT, [0.; 3]);
        assert!(data[..AREA].contains(&7.));
        assert_eq!(at(d.detail, &data, 1., 0.), 0.);
    }

    #[test]
    fn bilinear_edges_renormalize_only_covered_taps() {
        // Scalar reference for the same four cases read back by the compute probe.
        let sample = |taps: [f32; 4], x: f32, z: f32| {
            let weights = [(1. - x) * (1. - z), x * (1. - z), (1. - x) * z, x * z];
            let (sum, total) = taps
                .into_iter()
                .zip(weights)
                .filter(|(h, _)| *h > -1.0e20)
                .fold((0., 0.), |(s, t), (h, w)| (s + h * w, t + w));
            if total > 0. { sum / total } else { NO_BLOCKER }
        };
        let taps = [NO_BLOCKER, 2., 6., NO_BLOCKER];
        assert_eq!(sample(taps, 0.5, 0.5), 4.);
        assert_eq!(sample([NO_BLOCKER; 4], 0.5, 0.5), NO_BLOCKER);
        assert_eq!(sample(taps, 0., 0.), NO_BLOCKER);
        assert_eq!(sample(taps, 0., 0.5), 6.);
    }
}

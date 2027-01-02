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
// max() resolves uncovered < carved detail < any solid detail, in any order.
const DETAIL_HOLE: f32 = -1.0e25;

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable, Default)]
pub(super) struct Uniform {
    detail: [f32; 4],
    horizon: [f32; 4],
    params: [f32; 4],
    stacked_bounds: [f32; 4],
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
                texture_binding_view_dimension: None,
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
            wgpu::Extent3d {
                depth_or_array_layers: (data.len() / (texture.width() * texture.height()) as usize)
                    as u32,
                ..texture.size()
            },
        );
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct Cache {
    fallback: Option<Image>,
    // Only exclusions that remove casters need a private field in this submission.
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
    pub(super) excluded_layers: OnceLock<RenderLayers>,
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
        let restricted = scene.restricted_view(layers);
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
                domain
                    .overlaps
                    .get(&receiver.entity)
                    .copied()
                    .unwrap_or_default()
            } else {
                let own = footprint(receiver, scene.geometry[&receiver.entity].anchor);
                let mut overlap = Overlap::default();
                for &other in &domain.footprints {
                    if let Some(rect) = own.intersection(other) {
                        overlap.include(own.vista, other.vista, rect);
                    }
                }
                overlap
            };
            return Ok((image.binding.clone(), domain.uniform(origin, overlap)));
        }
        Ok((self.fallback(gpu)?, Uniform::default()))
    }
}

#[derive(Clone, Copy)]
struct Footprint {
    bounds: Rect,
    min_cell: f64,
    vista: bool,
}

impl Footprint {
    fn intersection(self, other: Self) -> Option<Rect> {
        let a = self.bounds;
        let b = other.bounds;
        let rect = Rect {
            min_x: a.min_x.max(b.min_x),
            min_z: a.min_z.max(b.min_z),
            max_x: a.max_x.min(b.max_x),
            max_z: a.max_z.min(b.max_z),
        };
        // A stitched edge can round slightly into its neighbor on a non-dyadic scale.
        let eps = 1e-3 * self.min_cell.min(other.min_cell);
        (rect.max_x - rect.min_x > eps && rect.max_z - rect.min_z > eps).then_some(rect)
    }
}

#[derive(Clone, Copy, Default)]
struct Overlap {
    detail: bool,
    stacked: Option<Rect>,
}

impl Overlap {
    fn include(&mut self, vista: bool, other_vista: bool, rect: Rect) {
        if vista == other_vista {
            self.stacked = Some(self.stacked.map_or(rect, |old| union(old, rect)));
        } else if vista {
            self.detail = true;
        }
    }
}

fn union(a: Rect, b: Rect) -> Rect {
    Rect {
        min_x: a.min_x.min(b.min_x),
        min_z: a.min_z.min(b.min_z),
        max_x: a.max_x.max(b.max_x),
        max_z: a.max_z.max(b.max_z),
    }
}

fn footprint(tile: &Tile, anchor: [f64; 3]) -> Footprint {
    let field = &tile.component.heightfield;
    let m = Mat3::from(tile.world_from_local.matrix3).as_dmat3();
    let half = field.size().as_dvec2() * 0.5;
    let (lo, hi) = field.height_range();
    let span = m.x_axis.abs() * half.x + m.z_axis.abs() * half.y;
    let a = m.y_axis * f64::from(lo);
    let b = m.y_axis * f64::from(hi);
    let min = a.min(b) - span;
    let max = a.max(b) + span;
    let dx = m.x_axis.length() * half.x * 2. / (field.columns() - 1) as f64;
    let dz = m.z_axis.length() * half.y * 2. / (field.rows() - 1) as f64;
    Footprint {
        min_cell: dx.min(dz),
        vista: tile.component.settings.is_vista,
        bounds: Rect {
            min_x: anchor[0] + min.x,
            max_x: anchor[0] + max.x,
            min_z: anchor[2] + min.z,
            max_z: anchor[2] + max.z,
        },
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
    fn enclosing(footprints: &[Footprint]) -> Self {
        let Some(r) = footprints.iter().map(|f| f.bounds).reduce(union) else {
            return Self::default();
        };
        let dx = (r.max_x - r.min_x) / (SIDE - 2) as f64;
        let dz = (r.max_z - r.min_z) / (SIDE - 2) as f64;
        let valid_pitch = |step: f64| {
            step.is_finite()
                && step > 0.
                && (step as f32).is_finite()
                && (step.recip() as f32).is_finite()
                && ((step * SIDE as f64).recip() as f32) > 0.
        };
        if !valid_pitch(dx) || !valid_pitch(dz) {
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
    overlaps: HashMap<Entity, Overlap>,
    footprints: Vec<Footprint>,
}

impl Domain {
    fn uniform(&self, origin: [f64; 3], overlap: Overlap) -> Uniform {
        let flags = u32::from(self.detail.dx > 0.)
            | (u32::from(self.horizon.dx > 0.) << 1)
            | (u32::from(overlap.detail) << 2)
            | (u32::from(overlap.stacked.is_some()) << 3);
        Uniform {
            stacked_bounds: overlap.stacked.map_or([0.; 4], |rect| {
                [
                    (rect.min_x - origin[0]) as f32,
                    (rect.min_z - origin[2]) as f32,
                    (rect.max_x - origin[0]) as f32,
                    (rect.max_z - origin[2]) as f32,
                ]
            }),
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
    fn restricted_view(&self, layers: RenderLayers) -> Option<RenderViewId> {
        let excluded = self.excluded_layers.get_or_init(|| {
            let visible = self.visibility.layers();
            if *self.visibility == ViewVisibility::from(visible) {
                return RenderLayers::NONE;
            }
            self.tiles.iter().fold(RenderLayers::NONE, |mask, tile| {
                let settings = &tile.component.settings;
                if settings.cast_shadows
                    && !self.visibility.sees(tile.entity, settings.render_layers)
                {
                    mask.union(settings.render_layers)
                } else {
                    mask
                }
            })
        });
        excluded.intersects(layers).then_some(self.view)
    }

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
            // Canonicalize signed zero so equivalent transforms reuse the upload.
            let cutout_count = settings
                .cutouts()
                .take(crate::TerrainSettings3d::MAX_CUTOUTS)
                .count();
            cutout_count.hash(&mut hash);
            for r in settings.cutouts().take(cutout_count) {
                [r.min_x, r.min_z, r.max_x, r.max_z]
                    .map(|v| (v + 0.).to_bits())
                    .hash(&mut hash);
            }
            anchor.map(|v| (v + 0.).to_bits()).hash(&mut hash);
            tile.world_from_local
                .matrix3
                .to_cols_array()
                .map(|v| (v + 0.).to_bits())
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
        let horizon = if split < indices.len() {
            Grid::enclosing(&footprints)
        } else {
            Grid::default()
        };
        let mut overlaps = HashMap::<Entity, Overlap>::new();
        let mut order: Vec<_> = (0..indices.len()).collect();
        order.sort_unstable_by(|&a, &b| {
            footprints[a]
                .bounds
                .min_x
                .total_cmp(&footprints[b].bounds.min_x)
        });
        for (pos, &a) in order.iter().enumerate() {
            for &b in &order[pos + 1..] {
                if footprints[b].bounds.min_x >= footprints[a].bounds.max_x {
                    break;
                }
                if let Some(rect) = footprints[a].intersection(footprints[b]) {
                    for (i, j) in [(a, b), (b, a)] {
                        if footprints[i].vista || !footprints[j].vista {
                            overlaps
                                .entry(self.tiles[indices[i]].entity)
                                .or_default()
                                .include(footprints[i].vista, footprints[j].vista, rect);
                        }
                    }
                }
            }
        }
        // Keep the two-layer texture resident when vistas enter or leave. Only
        // upload the active prefix so detail-only updates cost one layer.
        let has_horizon = horizon.dx > 0.;
        let mut data = vec![NO_BLOCKER; if has_horizon { 2 * AREA } else { AREA }];
        let (near, far) = data.split_at_mut(AREA);
        let mut covered = vec![false; far.len()];
        for (pos, &i) in indices.iter().enumerate() {
            let tile = &self.tiles[i];
            let anchor = self.geometry[&tile.entity].anchor;
            let caster = Caster::new(tile, anchor, base_y);
            let bounds = footprints[pos].bounds;
            if pos < split {
                caster.visit(detail, bounds, |idx, height| {
                    near[idx] = near[idx].max(height.unwrap_or(DETAIL_HOLE));
                });
                if !has_horizon {
                    continue;
                }
                if detail == horizon {
                    if pos + 1 == split {
                        for (idx, &h) in near.iter().enumerate() {
                            covered[idx] = h != NO_BLOCKER;
                            if h > DETAIL_HOLE {
                                far[idx] = h;
                            }
                        }
                    }
                    continue;
                }
            }
            caster.visit(horizon, bounds, |idx, height| {
                if pos < split {
                    covered[idx] = true;
                } else if covered[idx] {
                    return;
                }
                if let Some(h) = height {
                    far[idx] = far[idx].max(h);
                }
            });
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
        let preserve_crests = (rx > 0.5 || rz > 0.5)
            && m.y_axis.y > 0.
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
            // Test the entire destination texel, not just the cell at its center.
            let touches_opening = || {
                let cells = |p: f64, r: f64, n: usize| {
                    (p - r).floor() as usize..((p + r).ceil() as usize).min(n)
                };
                self.cutouts.iter().any(|rect| {
                    x + grid.dx * 0.5 > rect.min_x
                        && x - grid.dx * 0.5 < rect.max_x
                        && z + grid.dz * 0.5 > rect.min_z
                        && z - grid.dz * 0.5 < rect.max_z
                }) || (self.holes.is_some()
                    && cells(pz, rz, nz)
                        .any(|j| cells(px, rx, nx).any(|i| self.carved(j * nx + i))))
            };
            if preserve_crests && !touches_opening() {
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
                        if (rx > 0.5 && i > 0 && i < nx && peak(1))
                            || (rz > 0.5 && j > 0 && j < nz && peak(field.columns()))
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
                    if det.abs() <= 1e-18 {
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
                        const EPS: f64 = -1e-9;
                        if u >= EPS
                            && v >= EPS
                            && u + v <= 1. - EPS
                            && !self.cutouts.iter().any(|rect| rect.contains([x, z]))
                        {
                            let u = u.clamp(0., 1.);
                            let v = v.clamp(0., 1. - u);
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
            excluded_layers: OnceLock::new(),
        };
        let mut indices = Vec::new();
        let signature = scene.collect(layers, &mut indices);
        let (domain, samples) = scene.raster(&indices);
        assert_eq!(
            samples.len(),
            if domain.horizon.dx > 0. {
                2 * AREA
            } else {
                AREA
            }
        );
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
        assert!(d.overlaps[&tiles[0].entity].detail);
        assert!(d.overlaps[&tiles[1].entity].stacked.is_some());
        assert!(d.detail.dx < d.horizon.dx);
        assert_eq!(at(d.detail, &data, 0., 0.), DETAIL_HOLE);
        assert_eq!(at(d.horizon, &data[AREA..], 0., 0.), NO_BLOCKER);
        for (grid, layer) in [(d.detail, &data[..AREA]), (d.horizon, &data[AREA..])] {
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
            let (_, d, data) = render(&world, &tiles, RenderLayers::layer(layer as u8), [0.; 3]);
            assert_eq!(d.footprints.len(), 1);
            assert!(d.overlaps.is_empty());
            let grid = if layer == 0 { d.detail } else { d.horizon };
            assert_eq!(at(grid, &data[layer * AREA..], 0., 0.), expected);
            assert_eq!(
                d.uniform([0.; 3], Overlap::default()).params[3],
                (1 << layer) as f32
            );
            if layer == 1 {
                assert!(data[..AREA].iter().all(|&v| v == NO_BLOCKER));
            } else {
                assert_eq!(data.len(), AREA);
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
        let u = d.uniform(offset, Overlap::default());
        assert_eq!(u.params[0], 0.);
        assert!((u.detail[0] + 32. + u.params[1]).abs() < 1e-5);
        assert_eq!(u.params[3], 1.);
        assert_eq!(data.len(), AREA);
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
    fn minified_crests_only_skip_texels_touching_openings() {
        let mut world = World::new();
        let mut t = tile(&mut world, 0., 8., 0.);
        let terrain = Arc::make_mut(&mut t.component);
        terrain.heightfield =
            Arc::new(
                Heightfield3dAsset::from_fn(9, 9, Vec2::splat(8.), 1., |x, _| {
                    if x == 0. { 8. } else { 0. }
                })
                .unwrap(),
            );
        terrain.settings.is_vista = true;
        terrain.settings.vista_cutout_rect = Some(Rect {
            min_x: -0.4,
            max_x: -0.1,
            min_z: -3.,
            max_z: -2.,
        });
        terrain.settings.holes = vec![0; 8];
        terrain.settings.holes[5] = 1 << 3;
        // The first column samples x=0.25 (height 6), with a footprint spanning
        // [-0.5, 1). The peak at x=0 is safe only on the middle row.
        let grid = Grid {
            x: -0.5,
            z: -3.,
            dx: 1.5,
            dz: 1.,
        };
        let mut column = [0.; 7];
        Caster::new(&t, [0.; 3], 0.).visit(grid, footprint(&t, [0.; 3]).bounds, |idx, h| {
            if idx % SIDE == 0 {
                column[idx / SIDE] = h.unwrap();
            }
        });
        assert_eq!(column[0], 6.);
        assert_eq!(column[2], 8.);
        assert_eq!(column[4], 6.);
    }

    #[test]
    fn invalid_grid_pitches_disable_sampling() {
        for width in [f64::INFINITY, 1e-40, 1e60, 0.] {
            let f = Footprint {
                bounds: Rect {
                    min_x: 0.,
                    min_z: 0.,
                    max_x: width,
                    max_z: 1.,
                },
                min_cell: 1.,
                vista: false,
            };
            assert_eq!(Grid::enclosing(&[f]).relative([0.; 3]), [0.; 4]);
        }
    }

    #[test]
    fn only_excluded_casters_in_the_requested_layers_partition_the_cache() {
        use nara_render_data_3d::CameraEntityExclusions3d;
        let mut world = World::new();
        let mut tiles = [tile(&mut world, 0., 8., 3.), tile(&mut world, 0., 8., 1.)];
        Arc::make_mut(&mut tiles[0].component)
            .settings
            .render_layers = RenderLayers::layer(1);
        Arc::make_mut(&mut tiles[1].component).settings.cast_shadows = false;
        let unrelated = world.spawn_empty().id();
        let camera = world
            .spawn(CameraEntityExclusions3d(
                [tiles[0].entity, tiles[1].entity, unrelated]
                    .into_iter()
                    .collect(),
            ))
            .id();
        let scene = Scene {
            tiles: &tiles,
            geometry: &HashMap::new(),
            snapshots: &HashMap::new(),
            visibility: &ViewVisibility::with_layers(&world, camera, RenderLayers::ALL),
            view: RenderViewId::try_acquire().unwrap(),
            excluded_layers: OnceLock::new(),
        };
        assert_eq!(scene.restricted_view(RenderLayers::DEFAULT), None);
        assert_eq!(
            scene.restricted_view(RenderLayers::layer(1)),
            Some(scene.view)
        );
    }

    #[test]
    fn signed_zero_does_not_invalidate_the_field() {
        let mut world = World::new();
        let mut tiles = [tile(&mut world, 0., 8., 3.)];
        Arc::make_mut(&mut tiles[0].component)
            .settings
            .vista_cutout_rect = Some(Rect {
            min_x: -0.,
            max_x: 1.,
            min_z: -1.,
            max_z: 1.,
        });
        let (before, _, _) = render(&world, &tiles, RenderLayers::DEFAULT, [0.; 3]);
        Arc::make_mut(&mut tiles[0].component)
            .settings
            .vista_cutout_rect
            .as_mut()
            .unwrap()
            .min_x = 0.;
        tiles[0].world_from_local.matrix3.x_axis.z = -0.;
        let (after, _, _) = render(&world, &tiles, RenderLayers::DEFAULT, [0.; 3]);
        assert_eq!(before, after);
    }

    // Scalar reference for the shader's four taps, including ownership and fallback.
    fn bilinear(taps: [f32; 4], x: f32, z: f32) -> f32 {
        let weights = [(1. - x) * (1. - z), x * (1. - z), (1. - x) * z, x * z];
        let (mut sum, mut solid, mut owned) = (0., 0., 0.);
        for (h, w) in taps.into_iter().zip(weights) {
            if h > -1.0e27 {
                owned += w;
            }
            if h > -1.0e20 {
                solid += w;
                sum += h * w;
            }
        }
        if solid >= 0.5 {
            sum / solid
        } else if owned >= 0.5 {
            DETAIL_HOLE
        } else {
            NO_BLOCKER
        }
    }

    fn elevation_at(u: Uniform, samples: &[f32], x: f32, z: f32, flags: u32) -> f32 {
        let layer = |bounds: [f32; 4], offset| {
            let [x0, z0, sx, sz] = bounds;
            let col = (x - x0) * sx * SIDE as f32 - 0.5;
            let row = (z - z0) * sz * SIDE as f32 - 0.5;
            let range = 0.0..(SIDE - 1) as f32;
            if !range.contains(&col) || !range.contains(&row) {
                return NO_BLOCKER;
            }
            let i = offset + row as usize * SIDE + col as usize;
            bilinear(
                [i, i + 1, i + SIDE, i + SIDE + 1].map(|j| samples[j]),
                col.fract(),
                row.fract(),
            )
        };
        if flags & 1 != 0 {
            let height = layer(u.detail, 0);
            if height > -1.0e20 {
                return height;
            }
            if height > -1.0e27 {
                return NO_BLOCKER;
            }
        }
        if flags & 2 != 0 {
            layer(u.horizon, AREA)
        } else {
            NO_BLOCKER
        }
    }

    fn interior_layers(u: Uniform, x: f32, z: f32) -> u32 {
        let flags = u.params[3] as u32;
        let [x0, z0, x1, z1] = u.stacked_bounds;
        if flags & 8 != 0 && (x0..x1).contains(&x) && (z0..z1).contains(&z) {
            flags
        } else if flags & 4 != 0 {
            flags & 1
        } else {
            0
        }
    }

    #[test]
    fn bilinear_edges_renormalize_only_majority_coverage() {
        let taps = [NO_BLOCKER, 2., 6., NO_BLOCKER];
        assert_eq!(bilinear(taps, 0.5, 0.5), 4.);
        assert_eq!(bilinear([NO_BLOCKER; 4], 0.5, 0.5), NO_BLOCKER);
        assert_eq!(bilinear(taps, 0., 0.), NO_BLOCKER);
        assert_eq!(bilinear(taps, 0., 0.5), 6.);
        for empty in [NO_BLOCKER, DETAIL_HOLE] {
            let taps = [8., empty, 8., empty];
            assert_eq!(bilinear(taps, 0.5, 0.5), 8.);
            for x in [0.75, 0.95] {
                assert_eq!(bilinear(taps, x, 0.5), empty);
            }
        }
        assert_eq!(
            bilinear([8., DETAIL_HOLE, NO_BLOCKER, NO_BLOCKER], 0.5, 0.5),
            DETAIL_HOLE
        );
    }

    #[test]
    fn four_metre_carved_hole_blocks_fallback_to_four_kilometre_vista() {
        let mut world = World::new();
        let mut tiles = [
            tile(&mut world, 0., 8., 3.),
            tile(&mut world, 0., 4000., 30.),
        ];
        Arc::make_mut(&mut tiles[0].component).settings.holes = vec![0x60, 0x06];
        Arc::make_mut(&mut tiles[1].component).settings.is_vista = true;
        let (_, d, data) = render(&world, &tiles, RenderLayers::DEFAULT, [0.; 3]);
        assert!(d.horizon.dx > 4.);
        let u = d.uniform([0.; 3], Overlap::default());
        assert_eq!(elevation_at(u, &data, 0., 0., 2), 30.);
        for x in [-1.9, 0., 1.9] {
            assert_eq!(elevation_at(u, &data, x, 0., 3), NO_BLOCKER);
        }
        assert_eq!(elevation_at(u, &data, 3., 0., 3), 3.);
        assert_eq!(elevation_at(u, &data, 5., 0., 3), 30.);
    }

    #[test]
    fn solo_carved_tile_skips_even_a_coarse_solid_rim() {
        let mut world = World::new();
        let mut t = tile(&mut world, 0., 8., 3.);
        Arc::make_mut(&mut t.component).settings.holes = vec![0x60, 0x06];
        let (_, d, data) = render(&world, &[t], RenderLayers::DEFAULT, [0.; 3]);
        assert!(d.overlaps.is_empty());
        let u = d.uniform([0.; 3], Overlap::default());
        assert_eq!(u.params[3], 1.);
        assert_eq!(elevation_at(u, &data, 0., 0., 1), NO_BLOCKER);
        assert_eq!(interior_layers(u, 1.999, 0.), 0);
    }

    #[test]
    fn vista_only_queries_detail_inside_its_sunlit_slope() {
        let mut world = World::new();
        let mut tiles = [
            tile(&mut world, 0., 8., 7.),
            tile(&mut world, 0., 4000., 0.),
        ];
        let vista = Arc::make_mut(&mut tiles[1].component);
        vista.settings.is_vista = true;
        vista.heightfield = Arc::new(
            Heightfield3dAsset::from_fn(5, 5, Vec2::splat(4000.), 1., |x, _| x * 0.1).unwrap(),
        );
        let (_, d, data) = render(&world, &tiles, RenderLayers::DEFAULT, [0.; 3]);
        assert!(!d.overlaps.contains_key(&tiles[0].entity));
        let u = d.uniform([0.; 3], d.overlaps[&tiles[1].entity]);
        assert_eq!(u.params[3], 7.);
        assert_eq!(
            elevation_at(u, &data, 0., 0., interior_layers(u, 0., 0.)),
            7.
        );
        assert!(elevation_at(u, &data, 1000., 0., 2) > 99.);
        assert_eq!(
            elevation_at(u, &data, 1000., 0., interior_layers(u, 1000., 0.)),
            NO_BLOCKER
        );
    }

    #[test]
    fn stacked_detail_is_local_to_the_roof_and_preserves_its_opening() {
        let mut world = World::new();
        let mut tiles = [tile(&mut world, 0., 20., 0.), tile(&mut world, 0., 8., 3.)];
        Arc::make_mut(&mut tiles[1].component).settings.holes = vec![0x60, 0x06];
        let (_, d, data) = render(&world, &tiles, RenderLayers::DEFAULT, [0.; 3]);
        let u = d.uniform([0.; 3], d.overlaps[&tiles[0].entity]);
        assert_eq!(u.params[3], 9.);
        assert_eq!(interior_layers(u, 6., 0.), 0);
        for (x, h) in [(0., 0.), (3., 3.)] {
            assert_eq!(elevation_at(u, &data, x, 0., interior_layers(u, x, 0.)), h);
        }
    }

    #[test]
    fn non_binary_scale_stitched_edges_are_not_overlaps() {
        let mut world = World::new();
        let tiles = [0., 15.].map(|x| {
            let t = tile(&mut world, x, 50., 0.);
            let pose = Affine3A::from_scale_rotation_translation(
                Vec3::splat(0.3),
                nara_core::Quat::IDENTITY,
                Vec3::X * x,
            );
            Tile::new(t.entity, t.component, pose).unwrap()
        });
        let (_, d, _) = render(&world, &tiles, RenderLayers::DEFAULT, [0.; 3]);
        assert!(d.footprints[0].bounds.max_x > d.footprints[1].bounds.min_x);
        assert!(d.overlaps.is_empty());
    }
}

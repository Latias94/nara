use crate::{
    BlackScreenClassification as Black, DiagnosticCameraSpec as Camera,
    DiagnosticProjection as Projection, FrozenCaptureSnapshot, WhyInvisibleReason as Reason,
    WhyInvisibleReport, snapshot::Draw,
};
use nara_core::{Mat4, Vec2, Vec3, Vec4};
use std::collections::{BTreeMap, BTreeSet};

pub fn classify_black_screen(
    color_rgba: &[u8],
    clear_color_srgb: [u8; 4],
    submitted_draws: u32,
    camera_enclosed: bool,
) -> Black {
    if color_rgba.is_empty() || !color_rgba.len().is_multiple_of(4) {
        return Black::InvalidBuffer;
    }
    let pixels = color_rgba.as_chunks::<4>().0.iter();
    let clear = pixels.clone().all(|p| *p == clear_color_srgb);
    if !clear
        && pixels
            .clone()
            .any(|p| p[3] > 0 && p[..3].iter().any(|&c| c > 2))
    {
        return Black::NotBlack;
    }
    if submitted_draws == 0 {
        Black::NoDrawsSubmitted
    } else if pixels.clone().all(|p| p[3] == 0) {
        Black::AllZeroAlpha
    } else if camera_enclosed {
        Black::CameraInsideGeometry
    } else if clear {
        Black::ClearColorOnly
    } else {
        Black::UnlitOrZeroExposure
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Lens {
    pub clip: Mat4,
    pub flat: bool,
    size: Vec2,
    pub mask: u64,
    perspective: bool,
    eye: Vec3,
    forward: Vec3,
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum WinnerPhase {
    Solid,
    Transparent,
    Mixed,
}
struct Occupancy<'a> {
    ids: &'a [u32],
    depth: Option<&'a [f32]>,
    tiles: Vec<bool>,
    columns: usize,
    width: usize,
    height: usize,
    phases: BTreeMap<u32, WinnerPhase>,
    empty: bool,
}
const TILE: usize = 16;
impl Lens {
    pub fn new(camera: &Camera) -> Option<Self> {
        let size = Vec2::new(camera.width as f32, camera.height as f32);
        if size.min_element() <= 0. {
            return None;
        }
        let aspect = size.x / size.y;
        let eye = Vec3::from_array(camera.position);
        let forward = (Vec3::from_array(camera.target) - eye).normalize_or_zero();
        let up = Vec3::from_array(camera.up);
        let flat = matches!(camera.projection, Projection::Flat2d { .. });
        if !flat && forward.cross(up).normalize_or_zero() == Vec3::ZERO {
            return None;
        }
        // The view basis has positive depth in front of the camera.
        let right = forward.cross(up).normalize_or_zero();
        let vertical = right.cross(forward);
        let row = |axis: Vec3| axis.extend(-axis.dot(eye));
        let view = Mat4::from_rows(row(right), row(vertical), row(forward), Vec4::W);
        let clip = match camera.projection {
            Projection::Flat2d {
                center: [x, y],
                half_extents: [w, h],
            } if w > 0. && h > 0. => Mat4::from_cols(
                Vec4::X / w,
                Vec4::Y / h,
                Vec4::ZERO,
                Vec4::new(-x / w, -y / h, 0.5, 1.),
            ),
            Projection::Perspective3d {
                fov_y_degrees,
                near,
                far,
            } if near > 0. && far > near && fov_y_degrees > 0. && fov_y_degrees < 180. => {
                let f = 1. / (0.5 * fov_y_degrees.to_radians()).tan();
                let scale = far / (far - near);
                Mat4::from_cols(
                    Vec4::X * (f / aspect),
                    Vec4::Y * f,
                    Vec4::new(0., 0., scale, 1.),
                    Vec4::Z * (-near * scale),
                ) * view
            }
            Projection::Orthographic3d {
                half_height: h,
                near,
                far,
            } if h > 0. && far > near => {
                Mat4::from_cols(
                    Vec4::X / (aspect * h),
                    Vec4::Y / h,
                    Vec4::Z / (far - near),
                    Vec4::new(0., 0., -near / (far - near), 1.),
                ) * view
            }
            _ => return None,
        };
        clip.is_finite().then_some(Self {
            clip,
            flat,
            size,
            mask: camera.layer_mask.unwrap_or(u64::MAX),
            perspective: matches!(camera.projection, Projection::Perspective3d { .. }),
            eye,
            forward,
        })
    }
    pub fn project(&self, draw: &Draw) -> Result<[f32; 4], Reason> {
        if self.flat != draw.flat() {
            return Err(Reason::NotSubmitted);
        }
        let [lo, hi] = draw.bounds;
        let corners: [Vec3; 8] = std::array::from_fn(|i| {
            Vec3::new(
                if i & 1 == 0 { lo.x } else { hi.x },
                if i & 2 == 0 { lo.y } else { hi.y },
                if i & 4 == 0 { lo.z } else { hi.z },
            )
        });
        if self.perspective
            && corners
                .iter()
                .all(|&p| (p - self.eye).dot(self.forward) <= 0.)
        {
            return Err(Reason::BehindCamera);
        }
        let points = corners.map(|p| self.clip * p.extend(1.));
        if points.iter().all(|p| p.z < 0.) || points.iter().all(|p| p.z > p.w) {
            return Err(Reason::NearFarClipped);
        }
        let mut min = Vec2::splat(f32::INFINITY);
        let mut max = Vec2::splat(f32::NEG_INFINITY);
        let mut add = |p: Vec4| {
            if p.w > 0. {
                let xy = (p.truncate().truncate() / p.w * Vec2::new(0.5, -0.5) + Vec2::splat(0.5))
                    * self.size;
                min = min.min(xy);
                max = max.max(xy);
            }
        };
        // Include intersections with both depth planes for boxes crossing the eye.
        for (i, &p) in points.iter().enumerate() {
            if p.z >= 0. && p.z <= p.w {
                add(p)
            }
            for bit in [1, 2, 4] {
                if i & bit == 0 {
                    let q = points[i | bit];
                    for (a, b) in [(p.z, q.z), (p.w - p.z, q.w - q.z)] {
                        if (a < 0.) != (b < 0.) {
                            add(p.lerp(q, a / (a - b)))
                        }
                    }
                }
            }
        }
        if min.x > self.size.x || min.y > self.size.y || max.x < 0. || max.y < 0. {
            return Err(Reason::OutsideFrustum);
        }
        min = min.max(Vec2::ZERO);
        max = max.min(self.size);
        Ok([min.x, min.y, max.x - min.x, max.y - min.y])
    }
    pub fn depth(&self, d: &Draw) -> f32 {
        ((d.bounds[0] + d.bounds[1]) * 0.5 - self.eye).dot(self.forward)
    }
    pub fn submitted(&self, d: &Draw) -> bool {
        d.visible && d.layers & self.mask != 0 && self.project(d).is_ok()
    }
    fn reason(
        &self,
        d: &Draw,
        rect: Result<[f32; 4], Reason>,
        ids: Option<&Occupancy<'_>>,
    ) -> Reason {
        if !d.visible {
            return Reason::HiddenVisibility;
        }
        if d.layers & self.mask == 0 {
            return Reason::LayerMismatch;
        }
        let [_, _, w, h] = match rect {
            Ok(r) => r,
            Err(r) => return r,
        };
        if w * h < 1. {
            return Reason::ZeroAreaOrSubpixel;
        }
        if !d.mapped() {
            return Reason::NotSubmitted;
        }
        // An oblique depth plane can cut the bounds while missing every triangle.
        let mut survived = false;
        let mut front = false;
        let mut tint = 0.0_f32;
        for tri in d.geometry.triangles() {
            let (poly, len) = clip_triangle_depth(tri.map(|v| self.clip * v.point.extend(1.)));
            if len < 3 {
                continue;
            }
            survived = true;
            front |= !d.surface.cull || Self::is_front_facing(&poly[..len]);
            for vertex in tri {
                tint = tint.max(vertex.tint.w);
            }
        }
        if !survived {
            return Reason::NearFarClipped;
        }
        let threshold = d.surface.threshold();
        if tint <= 0. && d.surface.alpha.is_blended() {
            return Reason::MaterialCulledOrTransparent;
        }
        if d.max_alpha() * tint < threshold {
            return Reason::AlphaCutoutDiscarded;
        }
        if !front {
            return Reason::MaterialCulledOrTransparent;
        }
        let Some(ids) = ids else {
            return Reason::Visible;
        };
        // A foreign pixel in a bounding box is insufficient evidence. Require
        // a covered sample inside a front-facing triangle. For textured masks
        // the ID buffer alone cannot prove the target survived its alpha test.
        if ids.empty {
            return Reason::NotSubmitted;
        }
        if threshold >= 0. && d.surface.image.is_some() {
            return Reason::InsufficientEvidence;
        }
        self.overlap_reason(d, ids)
            .unwrap_or(Reason::InsufficientEvidence)
    }

    fn is_front_facing(poly: &[Vec4]) -> bool {
        let mut ndc = [[0.0_f64; 2]; 5];
        for (slot, p) in ndc.iter_mut().zip(poly) {
            let w = f64::from(p.w);
            *slot = [f64::from(p.x) / w, f64::from(p.y) / w];
        }
        let mut twice_area = 0.0_f64;
        for i in 1..poly.len() - 1 {
            let ab = [ndc[i][0] - ndc[0][0], ndc[i][1] - ndc[0][1]];
            let ac = [ndc[i + 1][0] - ndc[0][0], ndc[i + 1][1] - ndc[0][1]];
            twice_area += ab[0] * ac[1] - ab[1] * ac[0];
        }
        twice_area > 0.0
    }
    fn overlap_reason(&self, d: &Draw, grid: &Occupancy<'_>) -> Option<Reason> {
        let mut evidence = Reason::NotSubmitted;
        let mut work = 4_194_304usize;
        for tri in d.geometry.triangles() {
            let clip = tri.map(|v| self.clip * v.point.extend(1.));
            let (poly, len) = clip_triangle_depth(clip);
            if len < 3 {
                continue;
            }
            let mut ndc = [Vec3::ZERO; 5];
            for (slot, p) in ndc.iter_mut().zip(&poly[..len]) {
                *slot = p.truncate() / p.w;
            }
            for i in 1..len - 1 {
                let tri_ndc = [ndc[0], ndc[i], ndc[i + 1]];
                let [a, b, c] = tri_ndc
                    .map(|p| (p.truncate() * Vec2::new(0.5, -0.5) + Vec2::splat(0.5)) * self.size);
                let area = (b - a).perp_dot(c - a);
                if area == 0. || (d.surface.cull && area > 0.) {
                    continue;
                }
                let lo = a.min(b).min(c).max(Vec2::ZERO);
                let hi = a.max(b).max(c).min(self.size).ceil();
                let right = (hi.x as usize).min(grid.width);
                let bottom = (hi.y as usize).min(grid.height);
                for ty in lo.y as usize / TILE..bottom.div_ceil(TILE) {
                    for tx in lo.x as usize / TILE..right.div_ceil(TILE) {
                        work = work.checked_sub(1)?;
                        if !grid.tiles[ty * grid.columns + tx] {
                            continue;
                        }
                        for y in (lo.y as usize).max(ty * TILE)..bottom.min((ty + 1) * TILE) {
                            for x in (lo.x as usize).max(tx * TILE)..right.min((tx + 1) * TILE) {
                                work = work.checked_sub(1)?;
                                let index = y * grid.width + x;
                                let id = grid.ids[index];
                                if id == 0 || id == d.id {
                                    continue;
                                }
                                let p = Vec2::new(x as f32 + 0.5, y as f32 + 0.5);
                                let u = (b - p).perp_dot(c - p) / area;
                                let v = (c - p).perp_dot(a - p) / area;
                                // The earlier fan triangle owns its shared diagonal (c, a).
                                // Evaluate each edge directly to keep exact zeroes on that line.
                                let w = (a - p).perp_dot(b - p) / area;
                                if u > 0.
                                    && w > 0.
                                    && (v > 0. || (v == 0. && i + 2 < len))
                                    && (0.0..=1.0).contains(
                                        &(u * tri_ndc[0].z + v * tri_ndc[1].z + w * tri_ndc[2].z),
                                    )
                                {
                                    if evidence == Reason::NotSubmitted {
                                        evidence = Reason::InsufficientEvidence;
                                    }
                                    let z = u * tri_ndc[0].z + v * tri_ndc[1].z + w * tri_ndc[2].z;
                                    if !self.flat
                                        && grid.depth.is_some_and(|depth| {
                                            depth[index] >= 0. && depth[index] < z
                                        })
                                    {
                                        return Some(Reason::OccludedByDepth);
                                    }
                                    match grid.phases.get(&id) {
                                        Some(WinnerPhase::Transparent) => {
                                            evidence = Reason::TransparentOverlay
                                        }
                                        Some(WinnerPhase::Mixed) => (),
                                        _ if self.flat => return Some(Reason::DrawOrderOverlay),
                                        _ => (),
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        Some(evidence)
    }
}

fn clip_triangle_depth(tri: [Vec4; 3]) -> ([Vec4; 5], usize) {
    let mut poly = [Vec4::ZERO; 5];
    poly[..3].copy_from_slice(&tri);
    let mut len = 3;
    for near in [true, false] {
        let distance = |p: Vec4| if near { p.z } else { p.w - p.z };
        let input = poly;
        let count = len;
        len = 0;
        for i in 0..count {
            let a = input[i];
            let b = input[(i + 1) % count];
            let (da, db) = (distance(a), distance(b));
            if da >= 0. && a.w > 0. {
                poly[len] = a;
                len += 1;
            }
            if (da < 0. && db > 0.) || (da > 0. && db < 0.) {
                let t = f64::from(da) / (f64::from(da) - f64::from(db));
                let mut hit = a.as_dvec4().lerp(b.as_dvec4(), t).as_vec4();
                hit.z = if near { 0. } else { hit.w };
                if hit.w > 0. && hit.is_finite() {
                    poly[len] = hit;
                    len += 1;
                }
            }
        }
        if len < 3 {
            break;
        }
    }
    (poly, len)
}

fn max_texel_alpha(
    bytes: &[u8],
    extent: nara_asset::image::ImageExtent,
    lo: Vec2,
    hi: Vec2,
) -> f32 {
    if extent.width == 0
        || extent.height == 0
        || !lo.is_finite()
        || !hi.is_finite()
        || lo.cmpgt(hi).any()
    {
        return 0.0;
    }
    let expected = (extent.width as usize)
        .checked_mul(extent.height as usize)
        .and_then(|pixels| pixels.checked_mul(4));
    if expected.is_none_or(|len| bytes.len() < len) {
        return 0.0;
    }
    // A point on a texel boundary still samples a texel, including at UV 1.
    let span = |lo: f32, hi: f32, size: u32| {
        let start = ((lo * size as f32).floor() as usize).min(size as usize - 1);
        let end = ((hi * size as f32).ceil() as usize).clamp(start + 1, size as usize);
        start..end
    };
    let columns = span(lo.x, hi.x, extent.width);
    let mut alpha = 0;
    for y in span(lo.y, hi.y, extent.height) {
        let offset = y * extent.width as usize;
        let row = &bytes[4 * (offset + columns.start)..4 * (offset + columns.end)];
        for pixel in row.as_chunks::<4>().0 {
            alpha = alpha.max(pixel[3]);
        }
    }
    f32::from(alpha) / 255.
}

#[test]
fn opaque_point_and_edge_uvs_are_not_discarded_at_texel_boundaries() {
    let extent = nara_asset::image::ImageExtent::new(2, 2);
    for (lo, hi) in [
        (Vec2::ZERO, Vec2::ZERO),
        (Vec2::ONE, Vec2::ONE),
        (Vec2::splat(0.5), Vec2::splat(0.5)),
        (Vec2::X, Vec2::ONE),
        (Vec2::Y, Vec2::ONE),
    ] {
        assert_eq!(max_texel_alpha(&[255; 16], extent, lo, hi), 1.0);
    }
    let mut pixels = [0; 16];
    pixels[15] = 255;
    assert_eq!(
        max_texel_alpha(&pixels, extent, Vec2::splat(0.5), Vec2::splat(0.5)),
        1.0
    );
    assert_eq!(
        max_texel_alpha(&pixels, extent, Vec2::ZERO, Vec2::ZERO),
        0.0
    );
}

impl Draw {
    fn max_alpha(&self) -> f32 {
        let Some(image) = self.surface.image.as_ref().filter(|_| {
            matches!(
                self.kind,
                crate::SomDrawKind::Sprite2d | crate::SomDrawKind::Tilemap2d
            )
        }) else {
            return self.surface.max_alpha;
        };
        let mut lo = Vec2::ONE;
        let mut hi = Vec2::ZERO;
        for v in self.geometry.triangles().flatten() {
            if !v.uv.is_finite() {
                return self.surface.max_alpha;
            }
            lo = lo.min(v.uv);
            hi = hi.max(v.uv);
        }
        if lo.cmpgt(hi).any()
            || lo.min_element() < 0.
            || hi.max_element() > 1.
            || (lo == Vec2::ZERO && hi == Vec2::ONE)
        {
            return self.surface.max_alpha;
        }
        if image.format() != nara_asset::image::ImageFormat::Rgba8 {
            return self.surface.max_alpha;
        }
        let mip = image.resident_base_mip();
        let extent = mip.extent;
        max_texel_alpha(mip.bytes, extent, lo, hi)
    }

    fn encloses(&self, eye: Vec3) -> bool {
        if !eye.cmpgt(self.bounds[0]).all() || !eye.cmplt(self.bounds[1]).all() {
            return false;
        }
        // Oriented solid angle is +/- 4 pi inside a closed, consistently wound shell.
        let angle: f64 = self
            .geometry
            .triangles()
            .map(|tri| {
                let [a, b, c] = tri.map(|v| (v.point - eye).as_dvec3().normalize_or_zero());
                2. * a.dot(b.cross(c)).atan2(1. + a.dot(b) + b.dot(c) + c.dot(a))
            })
            .sum();
        (angle.abs() - 4. * std::f64::consts::PI).abs() < 1e-5
    }
}

/// Reports are grouped by requested UUID across all instances. With no ID buffer,
/// Visible denotes geometric eligibility only and the observed pixel count stays zero.
/// Supply the captured depth plane for 3D occlusion. Mixed public IDs alone
/// cannot identify the winning material and yield insufficient evidence.
pub fn diagnose_why_invisible(
    snapshot: &FrozenCaptureSnapshot,
    camera: &Camera,
    som_ids: Option<&[u32]>,
    depth: Option<&[f32]>,
    color_rgba: Option<&[u8]>,
    target_uuids: &[String],
) -> Vec<WhyInvisibleReport> {
    let lens = Lens::new(camera);
    let area = (camera.width as usize)
        .checked_mul(camera.height as usize)
        .filter(|&n| n != 0);
    let invalid_ids = camera.width.max(camera.height) > (1 << 24)
        || depth.is_some_and(|d| Some(d.len()) != area)
        || som_ids.is_some_and(|ids| Some(ids.len()) != area);
    let som_ids = som_ids.filter(|_| !invalid_ids);
    let mut counts = BTreeMap::<u32, u64>::new();
    let grid = som_ids.map(|ids| {
        let width = camera.width as usize;
        let columns = width.div_ceil(TILE);
        let mut tiles = vec![false; columns * (camera.height as usize).div_ceil(TILE)];
        for (i, &id) in ids.iter().enumerate() {
            if id != 0 {
                *counts.entry(id).or_default() += 1;
                tiles[i / width / TILE * columns + i % width / TILE] = true;
            }
        }
        let mut phases = BTreeMap::new();
        for d in snapshot
            .draws
            .iter()
            .filter(|d| counts.contains_key(&d.id) && lens.is_some_and(|l| l.submitted(d)))
        {
            let transparent = d.surface.alpha.is_blended()
                && (!d.flat()
                    || d.surface.image.is_some()
                    || d.geometry.triangles().flatten().any(|v| v.tint.w < 1.));
            let phase = if transparent {
                WinnerPhase::Transparent
            } else {
                WinnerPhase::Solid
            };
            phases
                .entry(d.id)
                .and_modify(|prior| {
                    if *prior != phase {
                        *prior = WinnerPhase::Mixed
                    }
                })
                .or_insert(phase);
        }
        Occupancy {
            width,
            height: camera.height as usize,
            phases,
            ids,
            depth,
            tiles,
            columns,
            empty: counts.is_empty(),
        }
    });
    let black_screen = color_rgba.map(|color| {
        if area.and_then(|n| n.checked_mul(4)) != Some(color.len()) {
            return Black::InvalidBuffer;
        }
        let mut submitted = 0;
        let mut inside = false;
        if let Some(l) = lens {
            for d in &snapshot.draws {
                if l.submitted(d) {
                    submitted += 1;
                    inside = inside || (!l.flat && d.encloses(l.eye));
                }
            }
        }
        classify_black_screen(color, [0; 4], submitted, inside)
    });
    target_uuids
        .iter()
        .map(|uuid| {
            let mut name = None;
            let mut bounds: Option<[Vec3; 2]> = None;
            let mut screen_rect: Option<[f32; 4]> = None;
            let mut reasons = BTreeSet::new();
            let mut seen = BTreeSet::new();
            let mut visible_pixels = 0;
            for d in snapshot.draws.iter().filter(|d| {
                d.key
                    .as_ref()
                    .is_some_and(|k| k.address.entity_uuid == *uuid)
            }) {
                name = name.or_else(|| d.name.clone());
                let [min, max] = bounds.get_or_insert(d.bounds);
                *min = min.min(d.bounds[0]);
                *max = max.max(d.bounds[1]);
                let Some(l) = lens else { continue };
                let rect = l.project(d);
                if let Ok([x, y, w, h]) = rect {
                    let [a, b, c, e] = screen_rect.unwrap_or([x, y, w, h]);
                    screen_rect = Some([
                        x.min(a),
                        y.min(b),
                        (x + w).max(a + c) - x.min(a),
                        (y + h).max(b + e) - y.min(b),
                    ]);
                }
                if seen.insert(d.id) {
                    visible_pixels += counts.get(&d.id).copied().unwrap_or_default()
                }
                if visible_pixels == 0 {
                    reasons.insert(l.reason(d, rect, grid.as_ref()));
                }
            }
            let reasons = if lens.is_none() {
                vec![Reason::NoActiveCamera]
            } else if invalid_ids {
                vec![Reason::InvalidBuffer]
            } else if visible_pixels > 0 || reasons.contains(&Reason::Visible) {
                vec![Reason::Visible]
            } else if reasons.is_empty() {
                vec![Reason::NotSubmitted]
            } else {
                reasons.into_iter().collect()
            };
            WhyInvisibleReport {
                camera_name: camera.name.clone(),
                entity_uuid: uuid.clone(),
                name,
                world_bounds_min: bounds.map(|b| b[0].to_array()),
                world_bounds_max: bounds.map(|b| b[1].to_array()),
                screen_rect,
                visible_pixels,
                visible_pct: 100. * visible_pixels as f32 / area.unwrap_or(1) as f32,
                reasons,
                black_screen,
            }
        })
        .collect()
}

#[cfg(all(test, feature = "3d"))]
#[test]
fn mixed_primitive_identity_is_not_transparency_evidence() {
    use nara_render_data_3d::Mesh3d;
    use nara_scene::{EntityIdentity, spatial::GlobalTransform};
    let mut world = nara_ecs::World::new();
    for i in 1..=3 {
        world.spawn((
            EntityIdentity(format!("00000000-0000-4000-8000-{i:012}").parse().unwrap()),
            GlobalTransform::default(),
            Mesh3d::from_mesh(nara_render_3d::geometry::cuboid(Vec3::ONE).unwrap()),
        ));
    }
    let mut snapshot = FrozenCaptureSnapshot::extract(&world, 1);
    let target = snapshot.draws[0]
        .key
        .as_ref()
        .unwrap()
        .address
        .entity_uuid
        .clone();
    let winner = snapshot.draws[1].id;
    snapshot.draws[2].id = winner;
    snapshot.draws[2].surface.alpha = nara_asset::AlphaMode::Blend(nara_asset::BlendMode::Straight);
    let camera = Camera {
        name: "mixed".into(),
        width: 64,
        height: 64,
        projection: Projection::Perspective3d {
            fov_y_degrees: 90.,
            near: 1.,
            far: 10.,
        },
        position: [0., 0., 4.],
        target: [0.; 3],
        up: [0., 1., 0.],
        layer_mask: None,
    };
    let report = diagnose_why_invisible(
        &snapshot,
        &camera,
        Some(&[winner; 4096]),
        None,
        None,
        &[target],
    );
    assert_eq!(report[0].reasons, [Reason::InsufficientEvidence]);
}

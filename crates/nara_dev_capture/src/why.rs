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
    camera_inside_any_aabb: bool,
) -> Black {
    let pixels = color_rgba.as_chunks::<4>().0.iter();
    if pixels.clone().all(|p| p[3] == 0) {
        return Black::AllZeroAlpha;
    }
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
    } else if camera_inside_any_aabb {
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
    mask: u64,
    eye: Vec3,
    forward: Vec3,
}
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
            mask: camera.layer_mask.map_or(u64::MAX, u64::from),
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
        if !self.flat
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
    pub fn submitted(&self, d: &Draw) -> bool {
        d.visible && d.layers & self.mask != 0 && self.project(d).is_ok()
    }
    fn reason(&self, d: &Draw, rect: Result<[f32; 4], Reason>, ids: Option<&[u32]>) -> Reason {
        if !d.visible {
            return Reason::HiddenVisibility;
        }
        if d.layers & self.mask == 0 {
            return Reason::LayerMismatch;
        }
        let [x, y, w, h] = match rect {
            Ok(r) => r,
            Err(r) => return r,
        };
        if w * h < 1. {
            return Reason::ZeroAreaOrSubpixel;
        }
        if !d.mapped() {
            return Reason::NotSubmitted;
        }
        let tint = d.vertices.iter().map(|v| v.tint.w).fold(0., f32::max);
        let threshold = d.surface.threshold();
        if tint <= 0. && d.surface.alpha.is_blended() {
            return Reason::MaterialCulledOrTransparent;
        }
        if d.surface.max_alpha * tint < threshold {
            return Reason::AlphaCutoutDiscarded;
        }
        if d.surface.cull
            && d.vertices.as_chunks::<3>().0.iter().all(|t| {
                let p = |i: usize| self.clip.project_point3(t[i].point).truncate();
                (p(1) - p(0)).perp_dot(p(2) - p(0)) <= 0.
            })
        {
            return Reason::MaterialCulledOrTransparent;
        }
        let Some(ids) = ids else {
            return Reason::Visible;
        };
        let width = self.size.x as usize;
        for row in y as usize..(y + h).ceil() as usize {
            let span = row * width + x as usize..row * width + (x + w).ceil() as usize;
            if ids
                .get(span)
                .is_some_and(|s| s.iter().any(|&id| id != 0 && id != d.id))
            {
                return Reason::OccludedByDepth;
            }
        }
        if threshold >= 0. && d.surface.image.is_some() {
            Reason::AlphaCutoutDiscarded
        } else {
            Reason::NotSubmitted
        }
    }
}

/// Reports are grouped by requested UUID across all instances. With no ID buffer,
/// Visible denotes geometric eligibility only and the observed pixel count stays zero.
pub fn diagnose_why_invisible(
    snapshot: &FrozenCaptureSnapshot,
    camera: &Camera,
    som_ids: Option<&[u32]>,
    color_rgba: Option<&[u8]>,
    target_uuids: &[String],
) -> Vec<WhyInvisibleReport> {
    let lens = Lens::new(camera);
    let area = u64::from(camera.width) * u64::from(camera.height);
    let mut counts = BTreeMap::<u32, u64>::new();
    for &id in som_ids.unwrap_or_default() {
        if id != 0 {
            *counts.entry(id).or_default() += 1
        }
    }
    let black_screen = color_rgba.map(|color| {
        let mut submitted = 0;
        let mut inside = false;
        if let Some(l) = lens {
            for d in &snapshot.draws {
                if l.submitted(d) {
                    submitted += 1;
                    inside |=
                        !l.flat && l.eye.cmpge(d.bounds[0]).all() && l.eye.cmple(d.bounds[1]).all();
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
                    reasons.insert(l.reason(d, rect, som_ids));
                }
            }
            let reasons = if lens.is_none() {
                vec![Reason::NoActiveCamera]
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
                visible_pct: 100. * visible_pixels as f32 / area.max(1) as f32,
                reasons,
                black_screen,
            }
        })
        .collect()
}

use std::{collections::HashMap, sync::Arc};

use nara_asset::image::{ImageAsset, ImageFormat, ImageMip, f16_to_f32};
use nara_core::{Ray3d, Vec2, Vec3};
use nara_ecs::{Entity, Resource};
use nara_render_frame::{RenderTarget, RenderViewId};

use nara_render_data::RenderLayers;

/// GPU-free committed world-space quad for one rendered `Sprite3d` instance.
///
/// Local quad UV `(u, v)` in `[0, 1]^2` maps to:
/// `center + (2.0 * u - 1.0) * right_half + (1.0 - 2.0 * v) * up_half`.
///
/// Alpha-test picking reads uncompressed `Rgba8` and `Rgba16Float` pixel data directly and
/// matches GPU atlas half-texel clamping and optional pixel outlines. GPU-compressed formats
/// (`BC*`, `ETC2`, `ASTC`) do not perform CPU block decoding and fall back to quad-bounds
/// intersection.
#[derive(Clone, Debug, PartialEq)]
pub struct Sprite3dPickQuad {
    pub entity: Entity,
    pub render_layers: RenderLayers,
    pub center: Vec3,
    pub right_half: Vec3,
    pub up_half: Vec3,
    pub uv_min: Vec2,
    pub uv_max: Vec2,
    pub flip_x: bool,
    pub flip_y: bool,
    pub alpha_cutoff: f32,
    pub double_sided: bool,
    /// Mirrors GPU `sharp_bilinear` sampling: `true` uses nearest texel centers, `false` uses
    /// bilinear alpha interpolation clamped inside `[uv_min, uv_max]`.
    pub sharp_bilinear: bool,
    /// Outline opacity (`<= 0.0` disables outline coverage in CPU picking).
    pub outline_alpha: f32,
    /// Outline sample offset in texture texels (`<= 0.0` disables outline coverage).
    pub outline_width_texels: f32,
    /// Deterministic tie-breaker for equal-depth overlapping sprites (larger wins in front).
    pub sort_key: f32,
    pub image: Option<Arc<ImageAsset>>,
}

/// Result of intersecting a 3D ray against a committed [`Sprite3dPickQuad`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Sprite3dPickHit {
    pub entity: Entity,
    pub distance: f32,
    pub point: Vec3,
    pub normal: Vec3,
    pub uv: Vec2,
    pub sort_key: f32,
}

impl Sprite3dPickQuad {
    /// Intersects `ray` against this sprite quad, solving the exact 2x2 Gram system for
    /// sheared/non-orthogonal axes and honoring `Rgba8` alpha-test + outline coverage when
    /// `image` is present and `alpha_cutoff > 0.0`.
    #[must_use]
    pub fn intersect_ray(&self, ray: Ray3d, max_distance: f32) -> Option<Sprite3dPickHit> {
        self.intersect_relative(ray, max_distance, self.center, Vec3::ZERO)
            .map(|(hit, _)| hit)
    }
    /// Intersect without rounding a local offset into a large world position.
    pub fn intersect_split(
        &self,
        ray: Ray3d,
        limit: f32,
        anchor: Vec3,
        offset: Vec3,
    ) -> Option<Sprite3dPickHit> {
        self.intersect_split_precise(ray, limit, anchor, offset)
            .map(|(hit, _)| hit)
    }
    /// Intersect in `f64` without truncating large world coordinates, returning both the
    /// [`Sprite3dPickHit`] and the exact `f64` hit distance along `ray`.
    pub fn intersect_split_precise(
        &self,
        ray: Ray3d,
        limit: f32,
        anchor: Vec3,
        offset: Vec3,
    ) -> Option<(Sprite3dPickHit, f64)> {
        self.intersect_relative(ray, limit, anchor, offset)
    }
    fn intersect_relative(
        &self,
        ray: Ray3d,
        max_distance: f32,
        anchor: Vec3,
        offset: Vec3,
    ) -> Option<(Sprite3dPickHit, f64)> {
        let relative = (anchor.as_dvec3() - ray.origin().as_dvec3()) + offset.as_dvec3();
        if !max_distance.is_finite() || max_distance < 0.0 || !relative.is_finite() {
            return None;
        }
        let right_d = self.right_half.as_dvec3();
        let up_d = self.up_half.as_dvec3();
        let a = right_d.dot(right_d);
        let b = right_d.dot(up_d);
        let c = up_d.dot(up_d);
        let gram_det = a * c - b * b;
        if !a.is_finite()
            || !b.is_finite()
            || !c.is_finite()
            || !gram_det.is_finite()
            || a <= 1e-12
            || c <= 1e-12
            || gram_det <= 1e-16
            || gram_det <= 1e-12 * a * c
        {
            return None;
        }
        let raw_normal = right_d.cross(up_d);
        let normal_len = raw_normal.length();
        if !normal_len.is_finite() || normal_len <= 1e-12 {
            return None;
        }
        let normal_d = raw_normal / normal_len;
        let dir_d = ray.direction().as_dvec3();
        let denom = dir_d.dot(normal_d);
        if !denom.is_finite() || denom.abs() <= 1e-6 {
            return None;
        }
        if !self.double_sided && denom > 0.0 {
            return None;
        }
        let distance_d = relative.dot(normal_d) / denom;
        if !distance_d.is_finite() || distance_d < 0.0 || distance_d > f64::from(max_distance) {
            return None;
        }
        let distance_d = if distance_d == 0.0 { 0.0 } else { distance_d };
        let distance = (distance_d as f32).abs();
        if !distance.is_finite() || distance > max_distance {
            return None;
        }
        let mut normal = normal_d.as_vec3();
        if denom > 0.0 {
            normal = -normal;
        }
        let point = (ray.origin().as_dvec3() + dir_d * distance_d).as_vec3();
        let offset = dir_d * distance_d - relative;
        let rhs_x = offset.dot(right_d);
        let rhs_y = offset.dot(up_d);
        let local_x = ((c * rhs_x - b * rhs_y) / gram_det) as f32;
        let local_y = ((a * rhs_y - b * rhs_x) / gram_det) as f32;
        if !(-1.0..=1.0).contains(&local_x) || !(-1.0..=1.0).contains(&local_y) {
            return None;
        }
        let mut u = 0.5 * (local_x + 1.0);
        let mut v = 0.5 * (1.0 - local_y);
        if self.flip_x {
            u = 1.0 - u;
        }
        if self.flip_y {
            v = 1.0 - v;
        }
        let uv = self.uv_min + (self.uv_max - self.uv_min) * Vec2::new(u, v);
        if !uv.is_finite() || !self.uv_min.cmple(self.uv_max).all() {
            return None;
        }
        if self.alpha_cutoff.is_finite() && self.alpha_cutoff > 0.0 {
            if let Some(image) = self.image.as_deref() {
                if !self.sample_coverage_passes(image, uv) {
                    return None;
                }
            } else if self.alpha_cutoff > 1.0 {
                // Without an image the GPU samples a 1.0-alpha white fallback texture.
                return None;
            }
        }
        Some((
            Sprite3dPickHit {
                entity: self.entity,
                distance,
                point,
                normal,
                uv,
                sort_key: if self.sort_key.is_finite() {
                    self.sort_key
                } else {
                    0.0
                },
            },
            distance_d,
        ))
    }

    fn sample_coverage_passes(&self, image: &ImageAsset, uv: Vec2) -> bool {
        if !image.format().is_uncompressed() {
            return true;
        }
        let logical_extent = image.extent();
        if logical_extent.width == 0 || logical_extent.height == 0 {
            return false;
        }
        let mip = image.resident_base_mip();
        if mip.extent.width == 0 || mip.extent.height == 0 {
            return false;
        }
        let format = image.format();
        let cutoff = self.alpha_cutoff;
        let raw_clamped = clamp_uv_inside_region(uv, self.uv_min, self.uv_max, mip.extent);
        // Match GPU `pixel_uv`: sharp bilinear snaps to texel centers before both base and outline taps.
        let center = if self.sharp_bilinear {
            let extent = Vec2::new(mip.extent.width as f32, mip.extent.height as f32);
            let snapped = ((raw_clamped * extent).floor() + Vec2::splat(0.5)) / extent;
            clamp_uv_inside_region(snapped, self.uv_min, self.uv_max, mip.extent)
        } else {
            raw_clamped
        };
        let alpha = sample_uncompressed_alpha(format, mip, center, self.sharp_bilinear);
        if alpha >= cutoff {
            return true;
        }
        if self.outline_alpha.is_finite()
            && self.outline_alpha > 0.0
            && self.outline_width_texels.is_finite()
            && self.outline_width_texels > 0.0
        {
            let dx = self.outline_width_texels / logical_extent.width as f32;
            let dy = self.outline_width_texels / logical_extent.height as f32;
            for offset in [
                Vec2::new(dx, 0.0),
                Vec2::new(-dx, 0.0),
                Vec2::new(0.0, dy),
                Vec2::new(0.0, -dy),
            ] {
                let candidate = center + offset;
                if candidate.x < self.uv_min.x
                    || candidate.y < self.uv_min.y
                    || candidate.x >= self.uv_max.x
                    || candidate.y >= self.uv_max.y
                {
                    continue;
                }
                let sample_uv =
                    clamp_uv_inside_region(candidate, self.uv_min, self.uv_max, mip.extent);
                if sample_uncompressed_alpha(format, mip, sample_uv, false) >= cutoff {
                    return true;
                }
            }
        }
        false
    }
}

fn clamp_uv_inside_region(
    uv: Vec2,
    uv_min: Vec2,
    uv_max: Vec2,
    extent: nara_asset::image::ImageExtent,
) -> Vec2 {
    let half = Vec2::new(0.5 / extent.width as f32, 0.5 / extent.height as f32);
    let min_x = uv_min.x.min(uv_max.x);
    let max_x = uv_min.x.max(uv_max.x);
    let min_y = uv_min.y.min(uv_max.y);
    let max_y = uv_min.y.max(uv_max.y);
    let x = if max_x - min_x <= 2.0 * half.x {
        0.5 * (min_x + max_x)
    } else {
        uv.x.clamp(min_x + half.x, max_x - half.x)
    };
    let y = if max_y - min_y <= 2.0 * half.y {
        0.5 * (min_y + max_y)
    } else {
        uv.y.clamp(min_y + half.y, max_y - half.y)
    };
    Vec2::new(x, y)
}

fn uncompressed_texel_alpha(format: ImageFormat, mip: ImageMip<'_>, x: u32, y: u32) -> f32 {
    let extent = mip.extent;
    let cx = x.min(extent.width - 1);
    let cy = y.min(extent.height - 1);
    let texel = cy as usize * extent.width as usize + cx as usize;
    match format {
        ImageFormat::Rgba8 => mip
            .bytes
            .get(texel * 4 + 3)
            .map_or(1.0, |&alpha_u8| f32::from(alpha_u8) / 255.0),
        ImageFormat::Rgba16Float => {
            let offset = texel * 8 + 6;
            mip.bytes.get(offset..offset + 2).map_or(1.0, |pair| {
                let value = f16_to_f32(u16::from_le_bytes([pair[0], pair[1]]));
                if value.is_finite() {
                    value.clamp(0.0, 1.0)
                } else {
                    0.0
                }
            })
        }
        _ => 1.0,
    }
}

fn sample_uncompressed_alpha(
    format: ImageFormat,
    mip: ImageMip<'_>,
    uv: Vec2,
    nearest: bool,
) -> f32 {
    let extent = mip.extent;
    let u = uv.x.clamp(0.0, 1.0);
    let v = uv.y.clamp(0.0, 1.0);
    if nearest {
        let x = ((u * extent.width as f32).floor() as u32).min(extent.width - 1);
        let y = ((v * extent.height as f32).floor() as u32).min(extent.height - 1);
        return uncompressed_texel_alpha(format, mip, x, y);
    }
    let fx = (u * extent.width as f32 - 0.5).clamp(0.0, (extent.width - 1) as f32);
    let fy = (v * extent.height as f32 - 0.5).clamp(0.0, (extent.height - 1) as f32);
    let x0 = fx.floor() as u32;
    let y0 = fy.floor() as u32;
    let x1 = (x0 + 1).min(extent.width - 1);
    let y1 = (y0 + 1).min(extent.height - 1);
    let tx = fx - x0 as f32;
    let ty = fy - y0 as f32;
    let a00 = uncompressed_texel_alpha(format, mip, x0, y0);
    let a10 = uncompressed_texel_alpha(format, mip, x1, y0);
    let a01 = uncompressed_texel_alpha(format, mip, x0, y1);
    let a11 = uncompressed_texel_alpha(format, mip, x1, y1);
    let top = a00 + (a10 - a00) * tx;
    let bottom = a01 + (a11 - a01) * tx;
    top + (bottom - top) * ty
}

/// Quad geometry and optional split centers in matching draw order.
#[derive(Clone, Debug, Default)]
pub struct Sprite3dPickBatch {
    quads: Vec<Sprite3dPickQuad>,
    centers: Vec<(Vec3, Vec3)>,
}
impl Sprite3dPickBatch {
    pub fn push(&mut self, quad: Sprite3dPickQuad, anchor: Vec3, offset: Vec3) {
        self.quads.push(quad);
        self.centers.push((anchor, offset));
    }
    pub fn quads(&self) -> &[Sprite3dPickQuad] {
        &self.quads
    }
    pub fn intersect(&self, index: usize, ray: Ray3d, limit: f32) -> Option<Sprite3dPickHit> {
        self.intersect_precise(index, ray, limit)
            .map(|(hit, _)| hit)
    }
    /// Intersect quad `index` in `f64`, returning both the hit and the unrounded `f64` distance.
    pub fn intersect_precise(
        &self,
        index: usize,
        ray: Ray3d,
        limit: f32,
    ) -> Option<(Sprite3dPickHit, f64)> {
        let quad = self.quads.get(index)?;
        let (anchor, offset) = self
            .centers
            .get(index)
            .copied()
            .unwrap_or((quad.center, Vec3::ZERO));
        quad.intersect_split_precise(ray, limit, anchor, offset)
    }
}

/// The producer supplies the stamp type so headless data users need no frame runtime.
type Batches = HashMap<RenderViewId, Arc<Sprite3dPickBatch>>;
struct Submission<S> {
    stamp: S,
    visible: Vec<RenderViewId>,
    views: Batches,
    displayed: bool,
    sequence: u64,
}
struct TargetQueue<S> {
    targets: HashMap<RenderTarget, Vec<Submission<S>>>,
    next_sequence: u64,
}
impl<S> Default for TargetQueue<S> {
    fn default() -> Self {
        Self {
            targets: HashMap::new(),
            next_sequence: 0,
        }
    }
}
impl<S> TargetQueue<S> {
    fn alloc_sequence(&mut self) -> u64 {
        self.next_sequence = self.next_sequence.wrapping_add(1);
        self.next_sequence
    }
}
#[derive(Clone, Resource)]
pub struct PresentedSpriteQuads<S: Send + Sync + 'static>(Arc<std::sync::RwLock<TargetQueue<S>>>);
impl<S: Send + Sync + 'static> Default for PresentedSpriteQuads<S> {
    fn default() -> Self {
        Self(Default::default())
    }
}
impl<S: Send + Sync + Copy + Eq + 'static> PresentedSpriteQuads<S> {
    /// Replace an already confirmed presentation supplied by a host.
    pub fn publish(&self, target: RenderTarget, stamp: S, views: Batches) {
        let removed = {
            let mut queue = self
                .0
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let sequence = queue.alloc_sequence();
            let entry = Submission {
                stamp,
                visible: views.keys().copied().collect(),
                views,
                displayed: true,
                sequence,
            };
            if entry.views.is_empty() {
                queue.targets.remove(&target)
            } else {
                queue.targets.insert(target, vec![entry])
            }
        };
        drop(removed);
    }
    /// The first pipeline freezes the final composited view set for all contributors.
    pub fn stage(&self, target: RenderTarget, stamp: S, visible: &[RenderViewId], views: Batches) {
        self.stage_with(target, stamp, || visible.to_vec(), views);
    }

    /// Compute compositing once for the target, outside the lock. Submission hooks
    /// for one packet run in order, and each contributes only its own views.
    pub fn stage_with(
        &self,
        target: RenderTarget,
        stamp: S,
        composited: impl FnOnce() -> Vec<RenderViewId>,
        mut views: Batches,
    ) {
        const MAX_PENDING: usize = 8;
        let existing = self
            .0
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .targets
            .get(&target)
            .is_some_and(|frames| frames.iter().any(|f| f.stamp == stamp));
        let visible = (!existing).then(composited);
        let mut removed = Vec::new();
        let mut evicted = None;
        {
            let mut queue = self
                .0
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let frames = if existing {
                let Some(frames) = queue.targets.get_mut(&target) else {
                    return;
                };
                frames
            } else {
                queue.targets.entry(target).or_default()
            };
            let i = match frames.iter().position(|f| f.stamp == stamp) {
                Some(i) => i,
                None => {
                    // Retirement between lookup and merge wins over a late contributor.
                    let Some(visible) = visible else { return };
                    if frames.iter().filter(|f| !f.displayed).count() >= MAX_PENDING
                        && let Some(index) = frames.iter().position(|f| !f.displayed)
                    {
                        evicted = Some(frames.remove(index));
                    }
                    frames.push(Submission {
                        stamp,
                        visible,
                        views: Default::default(),
                        displayed: false,
                        sequence: 0,
                    });
                    frames.len() - 1
                }
            };
            let frame = &mut frames[i];
            for id in &frame.visible {
                if let Some(batch) = views.remove(id) {
                    removed.extend(frame.views.insert(*id, batch));
                }
            }
        }
        drop((removed, evicted));
    }
    /// Keep other outstanding submissions for out-of-order presentation.
    pub fn confirm(&self, target: RenderTarget, stamp: S) {
        let old = {
            let mut queue = self
                .0
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let sequence = queue.alloc_sequence();
            let Some(frames) = queue.targets.get_mut(&target) else {
                return;
            };
            let Some(f) = frames.iter_mut().find(|f| f.stamp == stamp) else {
                return;
            };
            f.displayed = true;
            f.sequence = sequence;
            frames
                .iter()
                .position(|f| f.displayed && f.stamp != stamp)
                .map(|i| frames.remove(i))
        };
        drop(old);
    }
    pub fn stamps(&self) -> Vec<(RenderTarget, S)> {
        self.entries(false)
    }
    pub fn presentations(&self) -> Vec<(RenderTarget, S)> {
        self.entries(true)
    }
    fn entries(&self, displayed_only: bool) -> Vec<(RenderTarget, S)> {
        self.0
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .targets
            .iter()
            .flat_map(|(&target, t)| {
                t.iter()
                    .filter(move |f| !displayed_only || f.displayed)
                    .map(move |f| (target, f.stamp))
            })
            .collect()
    }
    pub fn discard(&self, target: RenderTarget, stamp: S) {
        self.remove(target, stamp, None);
    }
    pub fn retire(&self, target: RenderTarget, stamp: S, view: RenderViewId) {
        self.remove(target, stamp, Some(view));
    }
    fn remove(&self, target: RenderTarget, stamp: S, view: Option<RenderViewId>) {
        let mut batch = None;
        let mut removed = None;
        let mut empty = None;
        {
            let mut queue = self
                .0
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(t) = queue.targets.get_mut(&target) else {
                return;
            };
            let Some(i) = t.iter().position(|f| f.stamp == stamp) else {
                return;
            };
            if let Some(view) = view {
                batch = t[i].views.remove(&view);
            }
            if view.is_none() || t[i].views.is_empty() {
                removed = Some(t.remove(i));
            }
            if t.is_empty() {
                empty = queue.targets.remove(&target);
            }
        }
        drop((batch, removed, empty));
    }
    pub fn snapshot(
        &self,
        target: RenderTarget,
        view: RenderViewId,
        stamp: S,
    ) -> Option<Arc<Sprite3dPickBatch>> {
        let queue = self
            .0
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        queue
            .targets
            .get(&target)?
            .iter()
            .find(|f| f.displayed && f.stamp == stamp)?
            .views
            .get(&view)
            .cloned()
    }
    pub fn sync_views(&self, snapshot: &mut Sprite3dPickSnapshot) {
        let mut best: HashMap<RenderViewId, (u64, Arc<Sprite3dPickBatch>)> = HashMap::new();
        {
            let queue = self
                .0
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for frame in queue.targets.values().flatten().filter(|f| f.displayed) {
                for (&id, batch) in &frame.views {
                    match best.entry(id) {
                        std::collections::hash_map::Entry::Vacant(slot) => {
                            slot.insert((frame.sequence, batch.clone()));
                        }
                        std::collections::hash_map::Entry::Occupied(mut slot)
                            if frame.sequence >= slot.get().0 =>
                        {
                            slot.insert((frame.sequence, batch.clone()));
                        }
                        std::collections::hash_map::Entry::Occupied(_) => {}
                    }
                }
            }
        }
        snapshot.views.clear();
        snapshot
            .views
            .extend(best.into_iter().map(|(id, (_, batch))| (id, batch)));
    }
}

/// GPU-free per-view snapshot of committed `Sprite3d` quads for 3D ray picking and editor selection.
///
/// Explicitly committed empty views remain present as empty slices so picking against a view
/// that excluded or culled all sprites does not silently fall back to the live fallback list.
/// Call [`Self::retire_view`] or [`Self::retain_views`] when a view target is retired.
#[derive(Clone, Debug, Default, Resource)]
pub struct Sprite3dPickSnapshot {
    views: HashMap<RenderViewId, Arc<Sprite3dPickBatch>>,
    fallback: Sprite3dPickBatch,
}

impl Sprite3dPickSnapshot {
    pub fn clear(&mut self) {
        self.views.clear();
        self.begin_simulation();
    }

    /// Publishes the exact committed quad set for `view`, preserving empty committed views.
    pub fn set_view_quads(&mut self, view: RenderViewId, quads: Vec<Sprite3dPickQuad>) {
        self.views.insert(
            view,
            Arc::new(Sprite3dPickBatch {
                quads,
                ..Default::default()
            }),
        );
    }

    /// Removes `view`'s committed snapshot when that view or render target is retired.
    pub fn retire_view(&mut self, view: RenderViewId) {
        self.views.remove(&view);
    }

    /// Retains only committed views for which `keep` returns `true`.
    pub fn retain_views(&mut self, mut keep: impl FnMut(RenderViewId) -> bool) {
        self.views.retain(|&id, _| keep(id));
    }

    #[must_use]
    pub fn has_committed_view(&self, view: RenderViewId) -> bool {
        self.views.contains_key(&view)
    }

    pub fn set_fallback_quads(&mut self, quads: Vec<Sprite3dPickQuad>) {
        self.fallback = Sprite3dPickBatch {
            quads,
            ..Default::default()
        };
    }
    pub fn begin_simulation(&mut self) -> &mut Sprite3dPickBatch {
        self.fallback.quads.clear();
        self.fallback.centers.clear();
        &mut self.fallback
    }
    pub fn batch(&self, view: Option<RenderViewId>) -> Option<&Sprite3dPickBatch> {
        match view {
            None => Some(&self.fallback),
            Some(id) => self.views.get(&id).map(Arc::as_ref),
        }
    }

    /// Passing `None` explicitly selects simulation. A missing or retired view is empty.
    #[must_use]
    pub fn quads_for_view(&self, view: Option<RenderViewId>) -> &[Sprite3dPickQuad] {
        self.batch(view).map_or(&[], Sprite3dPickBatch::quads)
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.fallback.quads.is_empty() && self.views.is_empty()
    }
}

#[cfg(test)]
mod hdr_pick_tests {
    use super::*;
    use nara_asset::image::{ImageColorSpace, ImageExtent, f32_to_f16};

    #[test]
    fn sprite3d_pick_samples_rgba16f_alpha_instead_of_always_passing() {
        // Left texel alpha = 0.0 (transparent), right texel alpha = 1.0 (opaque), bright HDR RGB.
        let mut pixels = Vec::with_capacity(2 * 8);
        for px in [[12.0_f32, 4.0, 1.0, 0.0], [12.0, 4.0, 1.0, 1.0]] {
            for lane in px {
                pixels.extend_from_slice(&f32_to_f16(lane).to_le_bytes());
            }
        }
        let image = Arc::new(
            ImageAsset::new(
                ImageExtent::new(2, 1),
                ImageFormat::Rgba16Float,
                ImageColorSpace::Linear,
                pixels,
            )
            .unwrap(),
        );
        let quad = Sprite3dPickQuad {
            entity: Entity::PLACEHOLDER,
            render_layers: RenderLayers::DEFAULT,
            center: Vec3::ZERO,
            right_half: Vec3::X,
            up_half: Vec3::Y,
            uv_min: Vec2::ZERO,
            uv_max: Vec2::ONE,
            flip_x: false,
            flip_y: false,
            alpha_cutoff: 0.5,
            double_sided: true,
            sharp_bilinear: true,
            outline_alpha: 0.0,
            outline_width_texels: 0.0,
            sort_key: 0.0,
            image: Some(image),
        };
        let left_ray = Ray3d::new(Vec3::new(-0.5, 0.0, 2.0), Vec3::NEG_Z).unwrap();
        let right_ray = Ray3d::new(Vec3::new(0.5, 0.0, 2.0), Vec3::NEG_Z).unwrap();
        assert!(quad.intersect_ray(left_ray, 10.0).is_none());
        assert!(quad.intersect_ray(right_ray, 10.0).is_some());
        for uv_min in [Vec2::NAN, Vec2::splat(2.0)] {
            let invalid = Sprite3dPickQuad {
                uv_min,
                ..quad.clone()
            };
            assert!(invalid.intersect_ray(right_ray, 10.0).is_none());
        }
    }

    #[test]
    fn sprite3d_pick_samples_streamable_tail_quadrants_with_zero_provider_calls() {
        use nara_asset::image::{
            ImageContentHash, ImageFlags, ImageMipLoadError, ImageMipProvider,
            StreamableImageDescriptor,
        };
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingProvider(AtomicUsize, PresentedSpriteQuads<u64>, Arc<AtomicUsize>);
        impl Drop for CountingProvider {
            fn drop(&mut self) {
                assert!(self.1.presentations().is_empty());
                self.2.fetch_add(1, Ordering::Relaxed);
            }
        }
        let table = PresentedSpriteQuads::default();
        let drops = Arc::new(AtomicUsize::new(0));
        impl ImageMipProvider for CountingProvider {
            fn load_mip(&self, level: u32) -> Result<Vec<u8>, ImageMipLoadError> {
                self.0.fetch_add(1, Ordering::Relaxed);
                Err(ImageMipLoadError::Io(std::io::Error::other(format!(
                    "unexpected mip {level}"
                ))))
            }
        }

        // Logical 256x256 image with 64x64 resident tail (tail_base_mip = 2).
        // Top-left (x < half, y < half) and bottom-right (x >= half, y >= half) are opaque;
        // top-right and bottom-left are transparent.
        let extent = ImageExtent::new(256, 256);
        let mip_count = extent.mip_level_count();
        let tail_base_mip = 2;
        let mut tail = Vec::new();
        for level in tail_base_mip..mip_count {
            let ext = extent.mip_extent(level).unwrap();
            for y in 0..ext.height {
                for x in 0..ext.width {
                    let opaque = (x < ext.width / 2) == (y < ext.height / 2);
                    tail.extend_from_slice(&[255, 255, 255, if opaque { 255 } else { 0 }]);
                }
            }
        }
        let provider = Arc::new(CountingProvider(
            AtomicUsize::new(0),
            table.clone(),
            drops.clone(),
        ));
        let image = Arc::new(ImageAsset::from_streamable(
            StreamableImageDescriptor::new(
                extent,
                ImageFormat::Rgba8,
                ImageColorSpace::Srgb,
                ImageFlags::empty(),
                mip_count,
                tail_base_mip,
                ImageContentHash::for_streamable(
                    extent,
                    ImageFormat::Rgba8,
                    ImageColorSpace::Srgb,
                    ImageFlags::empty(),
                    mip_count,
                    [17; 32],
                    b"sprite3d",
                ),
                tail,
                Arc::clone(&provider) as Arc<dyn ImageMipProvider>,
            )
            .unwrap(),
        ));

        for sharp_bilinear in [true, false] {
            let quad = Sprite3dPickQuad {
                entity: Entity::PLACEHOLDER,
                render_layers: RenderLayers::DEFAULT,
                center: Vec3::ZERO,
                right_half: Vec3::X,
                up_half: Vec3::Y,
                uv_min: Vec2::ZERO,
                uv_max: Vec2::ONE,
                flip_x: false,
                flip_y: false,
                alpha_cutoff: 0.5,
                double_sided: true,
                sharp_bilinear,
                outline_alpha: 0.0,
                outline_width_texels: 0.0,
                sort_key: 0.0,
                image: Some(Arc::clone(&image)),
            };
            let mut batch = Sprite3dPickBatch::default();
            batch.push(quad.clone(), Vec3::ZERO, Vec3::ZERO);
            table.publish(
                RenderTarget::PrimaryWindow,
                1,
                [(RenderViewId::try_acquire().unwrap(), Arc::new(batch))].into(),
            );
            // Quad world mapping: (-x, +y) => top-left UV (u=0.25, v=0.25) => opaque
            let tl = Ray3d::new(Vec3::new(-0.5, 0.5, 2.0), Vec3::NEG_Z).unwrap();
            // (+x, +y) => top-right UV (u=0.75, v=0.25) => transparent
            let tr = Ray3d::new(Vec3::new(0.5, 0.5, 2.0), Vec3::NEG_Z).unwrap();
            // (-x, -y) => bottom-left UV (u=0.25, v=0.75) => transparent
            let bl = Ray3d::new(Vec3::new(-0.5, -0.5, 2.0), Vec3::NEG_Z).unwrap();
            // (+x, -y) => bottom-right UV (u=0.75, v=0.75) => opaque
            let br = Ray3d::new(Vec3::new(0.5, -0.5, 2.0), Vec3::NEG_Z).unwrap();

            assert!(
                quad.intersect_ray(tl, 10.0).is_some(),
                "top-left should hit"
            );
            assert!(
                quad.intersect_ray(tr, 10.0).is_none(),
                "top-right should miss"
            );
            assert!(
                quad.intersect_ray(bl, 10.0).is_none(),
                "bottom-left should miss"
            );
            assert!(
                quad.intersect_ray(br, 10.0).is_some(),
                "bottom-right should hit"
            );
        }
        assert_eq!(provider.0.load(Ordering::Relaxed), 0);
        drop((provider, image));
        table.discard(RenderTarget::PrimaryWindow, 1);
        assert_eq!(drops.load(Ordering::Relaxed), 1);
    }
}

#[test]
fn pipelines_merge_and_window_receipts_select_only_the_displayed_submission() {
    let table = PresentedSpriteQuads::default();
    let target = RenderTarget::PrimaryWindow;
    let [a, b, hidden] = std::array::from_fn(|_| RenderViewId::try_acquire().unwrap());
    let stage = |stamp, id| table.stage(target, stamp, &[a, b], [(id, Arc::default())].into());
    stage(1, a);
    stage(1, b);
    stage(1, hidden);
    table.stage_with(
        target,
        1,
        || panic!("compositing repeated"),
        Default::default(),
    );
    table.confirm(target, 1);
    stage(2, a);
    assert!(table.snapshot(target, a, 1).is_some());
    assert!(table.snapshot(target, b, 1).is_some());
    assert!(table.snapshot(target, hidden, 1).is_none());
    assert!(table.snapshot(target, a, 2).is_none());
    table.discard(target, 2);
    table.confirm(target, 2);
    assert!(table.snapshot(target, a, 1).is_some());
    stage(3, a);
    stage(4, b);
    table.confirm(target, 4);
    assert!(table.snapshot(target, b, 4).is_some());
    table.confirm(target, 3);
    assert!(table.snapshot(target, a, 3).is_some());
    assert!(table.snapshot(target, b, 4).is_none());
    for i in 5..100 {
        stage(i, b);
    }
    assert_eq!(table.stamps().len(), 9);
    assert!(table.snapshot(target, a, 3).is_some());
}

#[test]
fn pick_hardening_covers_gram_f64_fallback_alpha_sharp_outline_and_retained_sync() {
    // P2-09: nearly parallel axes admitted in f64 solve consistently in ray picking.
    let mut quad = Sprite3dPickQuad {
        entity: Entity::from_bits(11),
        render_layers: RenderLayers::DEFAULT,
        center: Vec3::ZERO,
        right_half: Vec3::new(3.0, 3.0, 0.0),
        up_half: Vec3::new(3.0, 3.0012, 0.0),
        uv_min: Vec2::ZERO,
        uv_max: Vec2::ONE,
        flip_x: false,
        flip_y: false,
        double_sided: true,
        alpha_cutoff: 0.5,
        sharp_bilinear: false,
        outline_width_texels: 0.0,
        outline_alpha: 0.0,
        sort_key: 0.0,
        image: None,
    };
    let ray = Ray3d::new(Vec3::new(0.0, 0.0, 2.0), Vec3::NEG_Z).unwrap();
    assert!(quad.intersect_ray(ray, 10.0).is_some());

    // P2-10: missing image uses 1.0-alpha white fallback; cutoff > 1.0 must discard.
    quad.alpha_cutoff = 2.0;
    assert!(quad.intersect_ray(ray, 10.0).is_none());

    // P2-12: sharp bilinear snaps both base and outline neighbor center to texel centers.
    let mut bytes = Vec::with_capacity(256 * 2 * 4);
    for _y in 0..2 {
        for x in 0..256 {
            bytes.extend_from_slice(&[255, 255, 255, if x < 128 { 255 } else { 0 }]);
        }
    }
    let image = Arc::new(
        nara_asset::image::ImageAsset::new(
            nara_asset::image::ImageExtent::new(256, 2),
            ImageFormat::Rgba8,
            nara_asset::image::ImageColorSpace::Linear,
            bytes,
        )
        .expect("rgba8"),
    );
    let sharp = Sprite3dPickQuad {
        entity: Entity::from_bits(12),
        render_layers: RenderLayers::DEFAULT,
        center: Vec3::ZERO,
        right_half: Vec3::new(1.0, 0.0, 0.0),
        up_half: Vec3::new(0.0, 1.0, 0.0),
        uv_min: Vec2::ZERO,
        uv_max: Vec2::ONE,
        flip_x: false,
        flip_y: false,
        double_sided: true,
        alpha_cutoff: 0.75,
        sharp_bilinear: true,
        outline_width_texels: 1.0,
        outline_alpha: 1.0,
        sort_key: 0.0,
        image: Some(image),
    };
    // u = 128.9 / 256 => local_x = 2*u - 1. Snaps to 128.5, left neighbor 127.5 is opaque.
    let u = 128.9_f32 / 256.0;
    let x = 2.0 * u - 1.0;
    let outline_ray = Ray3d::new(Vec3::new(x, 0.0, 2.0), Vec3::NEG_Z).unwrap();
    assert!(sharp.intersect_ray(outline_ray, 10.0).is_some());

    // P1-03: same RenderViewId retained on Image A and redirected to Image B keeps both
    // target snapshots and deterministically selects the newer confirmation in sync_views.
    let table = PresentedSpriteQuads::default();
    let view = RenderViewId::try_acquire().unwrap();
    let img_a = RenderTarget::Image(nara_render_data::RenderImage2d::allocate_handle().unwrap());
    let img_b = RenderTarget::Image(nara_render_data::RenderImage2d::allocate_handle().unwrap());
    let mut batch_a = Sprite3dPickBatch::default();
    batch_a.push(sharp.clone(), Vec3::ZERO, Vec3::ZERO);
    let mut batch_b = Sprite3dPickBatch::default();
    let mut quad_b = sharp;
    quad_b.entity = Entity::from_bits(99);
    batch_b.push(quad_b, Vec3::ZERO, Vec3::ZERO);
    table.publish(img_a, 1u64, [(view, Arc::new(batch_a))].into());
    table.publish(img_b, 2u64, [(view, Arc::new(batch_b))].into());
    assert_eq!(
        table.snapshot(img_a, view, 1).unwrap().quads()[0].entity,
        Entity::from_bits(12)
    );
    assert_eq!(
        table.snapshot(img_b, view, 2).unwrap().quads()[0].entity,
        Entity::from_bits(99)
    );
    let mut snap = Sprite3dPickSnapshot::default();
    table.sync_views(&mut snap);
    assert_eq!(snap.views[&view].quads()[0].entity, Entity::from_bits(99));
}

#[test]
fn sprite_pick_preserves_f64_precision_and_positive_zero_at_large_coordinates() {
    // Non-power-of-2 distance at 2^26 where f32 relative truncation introduces a 1m error.
    let base = 67_108_864.0_f32;
    let quad = Sprite3dPickQuad {
        entity: Entity::from_bits(7),
        render_layers: RenderLayers::DEFAULT,
        center: Vec3::new(0.0, 0.0, base),
        right_half: Vec3::new(2.0, 0.0, 0.0),
        up_half: Vec3::new(0.0, 2.0, 0.5),
        uv_min: Vec2::ZERO,
        uv_max: Vec2::ONE,
        flip_x: false,
        flip_y: false,
        double_sided: true,
        alpha_cutoff: 0.0,
        sharp_bilinear: false,
        outline_width_texels: 0.0,
        outline_alpha: 0.0,
        sort_key: 0.0,
        image: None,
    };
    let ray = Ray3d::new(Vec3::new(0.0, 0.0, 1.0), Vec3::Z).unwrap();
    let (hit, dist_f64) = quad
        .intersect_split_precise(ray, base, Vec3::new(0.0, 0.0, base), Vec3::ZERO)
        .expect("large-world hit");
    assert_eq!(dist_f64, f64::from(base) - 1.0);
    assert!((hit.uv.x - 0.5).abs() < 1e-6);
    assert!((hit.uv.y - 0.5).abs() < 1e-6);

    // Front-facing ray originating on the quad plane must produce +0.0 (never -0.0).
    let on_plane = Sprite3dPickQuad {
        center: Vec3::ZERO,
        right_half: Vec3::X,
        up_half: Vec3::Y,
        ..quad
    };
    let plane_ray = Ray3d::new(Vec3::ZERO, Vec3::NEG_Z).unwrap();
    let (zero_hit, zero_f64) = on_plane
        .intersect_split_precise(plane_ray, 10.0, Vec3::ZERO, Vec3::ZERO)
        .expect("on-plane hit");
    assert_eq!(zero_hit.distance.to_bits(), 0.0_f32.to_bits());
    assert_eq!(zero_f64.to_bits(), 0.0_f64.to_bits());
}

use super::*;
use crate::gpu::GpuResult;
use crate::gpu::{batch::ViewBatches, clusters::ClusterSpan, lightmap::decal_images};
use nara_render_data_3d::{DecalCoverage3d, LitDecalItem3d, clusters::CELLS};

const RECORD: usize = 44;
const MAX_DECALS: usize = 2048;
const _: () = assert!(std::mem::size_of::<[u32; RECORD]>() == 176);
const CAPACITY: WgpuRenderError = WgpuRenderError::Capacity("3D decal frame budget");
#[derive(Default)]
pub(in crate::gpu) struct DecalScratch {
    pub(super) planned: Vec<usize>,
    pub(super) selected: Vec<(usize, ClusterSpan)>,
    pub(super) prefix: Vec<u32>,
    pub(super) origin: Vec3,
    records: Vec<u32>,
}

fn inverse_rows(world: Affine3A, extents: Vec3) -> Option<[f32; 16]> {
    if !world.is_finite() || !extents.is_finite() || extents.min_element() <= 0. {
        return None;
    }
    let axes = nara_core::Mat3::from_cols(
        Vec3::from(world.matrix3.x_axis) * extents.x,
        Vec3::from(world.matrix3.y_axis) * extents.y,
        Vec3::from(world.matrix3.z_axis) * extents.z,
    );
    let inverse = crate::ObbInverseAxes::new(axes)?.0;
    Some(Mat4::from_mat3(inverse).transpose().to_cols_array())
}

impl DecalScratch {
    pub(in crate::gpu) fn reset(&mut self) {
        self.planned.clear();
        self.selected.clear();
        self.prefix.clear();
    }
    pub(super) fn prepare(
        &mut self,
        items: &[LitDecalItem3d],
        grid: &RelativeGrid,
        origin: Vec3,
        words: &[u32],
    ) {
        self.selected.clear();
        self.selected.extend(self.planned.iter().filter_map(|&i| {
            let bounds = items.get(i)?.bounds;
            Some((i, grid.sphere(bounds.center(), bounds.radius())?))
        }));
        self.origin = origin;
        self.prefix.clear();
        if !self.selected.is_empty() {
            self.prefix.extend_from_slice(words);
        }
    }

    pub(in crate::gpu) fn plan(
        &mut self,
        batches: &ViewBatches,
        view: &nara_render_core::ExtractedView,
        items: &[LitDecalItem3d],
        limit: u64,
        mut request: impl FnMut(&LitDecalItem3d),
    ) {
        self.reset();
        if items.is_empty()
            || batches.shading != crate::CameraShading3d::Lit
            || !batches.lit_decal_receiver
        {
            return;
        }
        let grid = RelativeGrid::new(
            batches.camera,
            batches.cull.origin,
            view.viewport,
            Default::default(),
        );
        self.selected
            .extend(items.iter().enumerate().filter_map(|(i, item)| {
                let bounds = item.bounds;
                if !batches.visibility.sees(item.entity, item.layers)
                    || !batches.cull.intersects_sphere(bounds)
                {
                    return None;
                }
                inverse_rows(item.world, item.half_extents)?;
                Some((i, grid.sphere(bounds.center(), bounds.radius())?))
            }));
        self.selected
            .sort_unstable_by_key(|&(i, _)| (items[i].order, items[i].entity, i));
        self.selected.truncate(MAX_DECALS);
        let mut available = (limit / 4).saturating_sub((CELLS + 1) as u64);

        for (index, span) in &self.selected {
            let Some(rest) = available.checked_sub((RECORD + span.cells().count()) as u64) else {
                break;
            };
            available = rest;
            self.planned.push(*index);
            request(&items[*index]);
        }
        self.selected.clear();
    }
}

pub(super) fn target_budget(
    bytes: usize,
    alignment: usize,
    max: u64,
    mut prefixes: impl Iterator<Item = usize>,
) -> GpuResult<u64> {
    let padding = alignment.checked_sub(1).ok_or(CAPACITY)?;
    let reserved = prefixes
        .try_fold(bytes, |sum, len| {
            sum.checked_add(padding)?.checked_add(len.checked_mul(4)?)
        })
        .ok_or(CAPACITY)?;
    Ok(max.min(u64::from(u32::MAX)).saturating_sub(reserved as u64))
}

pub(super) fn append_table(
    lists: &mut ClusterLists,
    scratch: &mut DecalScratch,
    items: &[LitDecalItem3d],
    atlas: &LightmapCache,
    limit: u64,
    budget: &mut u64,
) -> Result<[u32; 4], WgpuRenderError> {
    let DecalScratch {
        prefix,
        selected,
        origin,
        records,
        ..
    } = scratch;
    let start = u32::try_from(prefix.len()).map_err(|_| CAPACITY)?;
    let available = limit.saturating_sub(u64::from(start) * 4).min(*budget);
    let mut words = CELLS + 1;
    records.clear();
    for (index, span) in selected.iter() {
        let next = words
            .checked_add(RECORD + span.cells().count())
            .ok_or(CAPACITY)?;
        if next as u64 > available / 4 {
            break;
        }
        records.extend(record(&items[*index], *origin, atlas));
        words = next;
    }
    let count = records.len() / RECORD;
    if count == 0 {
        return Ok([0; 4]);
    }
    selected.truncate(count);
    let table = lists.pack_decals(
        selected
            .drain(..)
            .enumerate()
            .map(|(i, (_, span))| (i as u32, span)),
        records,
        available,
    )?;
    debug_assert_eq!(words, table.len());
    *budget -= std::mem::size_of_val(table) as u64;
    prefix.try_reserve(words).map_err(|_| CAPACITY)?;
    prefix.extend_from_slice(table);
    Ok([
        start + 1,
        count as u32,
        start + (words - records.len()) as u32,
        0,
    ])
}

// Three inverse linear rows, camera-relative center/feather, tint, UV frame, fades,
// three physical atlas rectangles and four packed layer, mask and factor words.
fn record(item: &LitDecalItem3d, origin: Vec3, atlas: &LightmapCache) -> [u32; RECORD] {
    let center = (Vec3::from(item.world.translation).as_dvec3() - origin.as_dvec3()).as_vec3();
    let rows = inverse_rows(item.world, item.half_extents).expect("validated decal snapshot");
    let mut out = [0u32; RECORD];
    out[..12].copy_from_slice(&rows.map(f32::to_bits)[..12]);
    let (ellipse, feather) = match item.coverage {
        DecalCoverage3d::Box { feather } => (false, feather),
        DecalCoverage3d::Ellipse { feather } => (true, feather),
    };
    out[12..16].copy_from_slice(
        &center
            .extend(finite_clamp(feather, 0., 1., 0.))
            .to_array()
            .map(f32::to_bits),
    );
    let c = item.color;
    let rgb = |v| finite_clamp(v, 0., 65504., 1.);
    out[16..20].copy_from_slice(
        &[rgb(c.r), rgb(c.g), rgb(c.b), finite_clamp(c.a, 0., 1., 1.)].map(f32::to_bits),
    );
    out[20..24].copy_from_slice(
        &item
            .uv_rect
            .to_array()
            .map(|v| finite_clamp(v, -65504., 65504., 0.).to_bits()),
    );
    let angle = item
        .angle_fade
        .filter(|f| f.start_radians.is_finite() && f.end_radians.is_finite())
        .map_or([0.; 2], |f| {
            let cosine = |v| finite_clamp(v, 0., std::f32::consts::PI, 0.).cos();
            [cosine(f.end_radians), cosine(f.start_radians)]
        });
    let distance = item
        .distance_fade
        .filter(|f| f.start.is_finite() && f.end.is_finite())
        .map_or([0.; 2], |f| {
            [
                finite_clamp(f.start, 0., f32::MAX, 0.),
                finite_clamp(f.end, 0., f32::MAX, 0.),
            ]
        });
    out[24..28].copy_from_slice(&[angle[0], angle[1], distance[0], distance[1]].map(f32::to_bits));
    let mut layers = [0xffff; 3];
    for (i, image) in decal_images(item).into_iter().enumerate() {
        if let Some((rect, layer)) = image.and_then(|(key, _, _)| atlas.decal_region(key)) {
            out[28 + i * 4..32 + i * 4].copy_from_slice(&rect.map(f32::to_bits));
            layers[i] = layer;
        }
    }
    let m = item.affect_mask;
    let mut flags = u32::from(ellipse);
    for (i, enabled) in [
        m.albedo,
        m.normal,
        m.roughness,
        m.metallic,
        m.emissive,
        m.occlusion,
    ]
    .into_iter()
    .enumerate()
    {
        flags |= u32::from(enabled) << (2 + i);
    }
    out[40] = layers[0] | (layers[1] << 16);
    out[41] = layers[2] | (flags << 16);
    out[42] = factor_pair(item.roughness, item.metallic);
    out[43] = factor_pair(item.normal_strength, item.emissive_strength);
    out
}

fn finite_clamp(value: f32, low: f32, high: f32, fallback: f32) -> f32 {
    if value.is_finite() {
        value.clamp(low, high)
    } else {
        fallback
    }
}

fn factor_pair(x: f32, y: f32) -> u32 {
    let half = |x: f32, default: f32| {
        let finite = if x.is_finite() { x } else { default };
        u32::from(nara_asset::image::f32_to_f16(if finite <= 0. {
            0.
        } else {
            finite.min(65504.)
        }))
    };
    half(x, 1.) | (half(y, 0.) << 16)
}

#[test]
fn finite_positive_decal_factors_and_checked_scaled_transforms() {
    for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        assert_eq!(factor_pair(bad, bad), 0x3c00);
        assert_eq!(finite_clamp(bad, 0., 1., 0.5), 0.5);
    }
    assert_eq!(factor_pair(-0., -0.), 0);
    for bad in [0., f32::from_bits(1), f32::MAX, f32::NAN] {
        assert!(inverse_rows(Affine3A::IDENTITY, Vec3::splat(bad)).is_none());
    }
    assert!(inverse_rows(Affine3A::IDENTITY, Vec3::ONE).is_some());
    assert!(inverse_rows(Affine3A::IDENTITY, Vec3::new(1e15, 1e15, 1e10)).is_some());
    assert!(inverse_rows(Affine3A::IDENTITY, Vec3::splat(1e-15)).is_some());
}

#[test]
fn reserve_all_view_prefixes_before_spending_on_decals() {
    let reserve = |total, limit| target_budget(total, 256, limit, [1024, 2048].into_iter());
    let required = 128 + 2 * 255 + 4 * (1024 + 2048);
    assert_eq!(reserve(128, required + 32).unwrap(), 32);
    assert_eq!(reserve(128, required - 1).unwrap(), 0);
    assert!(reserve(usize::MAX, u64::MAX).is_err());
    assert!(target_budget(0, 256, u64::MAX, [usize::MAX].into_iter()).is_err());
}

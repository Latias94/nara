use super::*;
use crate::gpu::{batch::ViewBatches, clusters::ClusterSpan, lightmap::decal_images};
use nara_render_data_3d::{DecalCoverage3d, LitDecalItem3d, clusters::CELLS};

const RECORD: usize = 44;
const MAX_DECALS: usize = 2048;
const _: () = assert!(std::mem::size_of::<[u32; RECORD]>() == 176);
const CAPACITY: WgpuRenderError = WgpuRenderError::Capacity("3D decal frame budget");
type Selected<'a> = Vec<(&'a LitDecalItem3d, ClusterSpan)>;

pub(super) fn visible<'a>(
    batches: &ViewBatches,
    grid: &ClusterGrid,
    items: &'a [LitDecalItem3d],
) -> Selected<'a> {
    let mut visible: Vec<_> = items
        .iter()
        .filter_map(|item| {
            let bounds = item.bounds;
            if !batches.visibility.sees_sphere(
                item.entity,
                item.layers,
                Some((&batches.frustum, bounds)),
            ) || !item.world.is_finite()
                || item.world.matrix3.determinant() == 0.0
                || !item.half_extents.is_finite()
                || item.half_extents.min_element() <= 0.0
            {
                return None;
            }
            Some((item, grid.sphere(bounds.center(), bounds.radius())?))
        })
        .collect();
    visible.sort_unstable_by_key(|(item, _)| (item.order, item.entity));
    visible.truncate(MAX_DECALS);
    visible
}

pub(super) fn target_budget(
    bytes: usize,
    alignment: usize,
    max: u64,
    mut prefixes: impl Iterator<Item = usize>,
) -> Result<u64, WgpuRenderError> {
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
    prefix: &mut Vec<u32>,
    mut selected: Selected<'_>,
    origin: Vec3,
    atlas: &LightmapCache,
    limit: u64,
    budget: &mut u64,
) -> Result<[u32; 4], WgpuRenderError> {
    let start = u32::try_from(prefix.len()).map_err(|_| CAPACITY)?;
    let available = limit.saturating_sub(u64::from(start) * 4).min(*budget);
    let mut words = CELLS + 1;
    let mut records = Vec::new();
    for (item, span) in &selected {
        let next = words
            .checked_add(RECORD + span.cells().count())
            .ok_or(CAPACITY)?;
        if next as u64 > available / 4 {
            break;
        }
        records.extend(record(item, origin, atlas));
        words = next;
    }
    let count = records.len() / RECORD;
    if count == 0 {
        return Ok([0; 4]);
    }
    selected.truncate(count);
    let table = lists.pack_decals(
        selected
            .into_iter()
            .enumerate()
            .map(|(i, (_, span))| (i as u32, span)),
        &records,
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
    let mut pose = item.world;
    let center = Vec3::from(pose.translation) - origin;
    pose.translation = Default::default();
    let rows = Mat4::from((pose * Affine3A::from_scale(item.half_extents)).inverse())
        .transpose()
        .to_cols_array();
    let mut out = [0u32; RECORD];
    out[..12].copy_from_slice(&rows.map(f32::to_bits)[..12]);
    let (ellipse, feather) = match item.coverage {
        DecalCoverage3d::Box { feather } => (false, feather),
        DecalCoverage3d::Ellipse { feather } => (true, feather),
    };
    out[12..16].copy_from_slice(
        &center
            .extend(feather.clamp(0., 1.))
            .to_array()
            .map(f32::to_bits),
    );
    let c = item.color;
    out[16..20].copy_from_slice(&[c.r, c.g, c.b, c.a].map(f32::to_bits));
    out[20..24].copy_from_slice(&item.uv_rect.to_array().map(f32::to_bits));
    let angle = item
        .angle_fade
        .map_or([0.; 2], |f| [f.end_radians.cos(), f.start_radians.cos()]);
    let distance = item.distance_fade.map_or([0.; 2], |f| [f.start, f.end]);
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
    let pair = |x: f32, y: f32| {
        let half = |x: f32| u32::from(nara_asset::image::f32_to_f16(x.clamp(0., 65504.)));
        half(x) | (half(y) << 16)
    };
    out[40] = layers[0] | (layers[1] << 16);
    out[41] = layers[2] | (flags << 16);
    out[42] = pair(item.roughness, item.metallic);
    out[43] = pair(item.normal_strength, item.emissive_strength);
    out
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

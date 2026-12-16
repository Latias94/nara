//! Ordered LOD thresholds, hysteresis and transition intervals.
use crate::LodGroup3d;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Selection {
    Authored,
    Culled,
    Level(usize),
}

#[derive(Clone, Copy)]
pub struct Band {
    pub index: usize,
    pub limit: f32,
}

/// Captures valid, distinct cutoffs in order of distance. The first entry wins equal cutoffs.
pub fn capture_bands(bands: &mut Vec<Band>, group: &LodGroup3d) {
    bands.clear();
    bands.extend(
        group
            .levels
            .iter()
            .enumerate()
            .filter_map(|(index, level)| {
                let limit = level.max_distance.unwrap_or(f32::INFINITY);
                (level.max_distance.is_none() || (limit.is_finite() && limit >= 0.0))
                    .then_some(Band { index, limit })
            }),
    );
    bands.sort_unstable_by(|a, b| {
        a.limit
            .partial_cmp(&b.limit)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.index.cmp(&b.index))
    });
    bands.dedup_by(|a, b| a.limit == b.limit);
}

pub fn select(
    bands: &[Band],
    distance: f32,
    previous: Option<Selection>,
    margin: f32,
) -> Selection {
    if bands.is_empty() || !distance.is_finite() {
        return Selection::Authored;
    }
    let previous_limit = match previous {
        Some(Selection::Level(index)) => bands
            .iter()
            .find(|band| band.index == index)
            .map(|band| band.limit),
        Some(Selection::Culled) => Some(f32::INFINITY),
        _ => None,
    };
    bands
        .iter()
        .find_map(|band| {
            let threshold = match previous_limit {
                // An unbounded level accepts every finite distance, including on return from culling.
                Some(last) if band.limit < last || previous == Some(Selection::Culled) => {
                    (band.limit - margin).max(0.0)
                }
                Some(_) => band.limit + margin,
                None => band.limit,
            };
            (distance <= threshold).then_some(Selection::Level(band.index))
        })
        .unwrap_or(Selection::Culled)
}

pub fn transition(
    bands: &[Band],
    distance: f32,
    width: f32,
) -> Option<(usize, Option<usize>, f32)> {
    if width <= 0.0 || !width.is_finite() || !distance.is_finite() {
        return None;
    }
    bands.iter().enumerate().find_map(|(i, band)| {
        let previous_limit = i
            .checked_sub(1)
            .map_or(0.0, |previous| bands[previous].limit);
        let next = bands.get(i + 1);
        let left = (width * 0.5).min((band.limit - previous_limit) * 0.5);
        let right =
            (width * 0.5).min(next.map_or(f32::INFINITY, |next| (next.limit - band.limit) * 0.5));
        let start = band.limit - left;
        let end = band.limit + right;
        (start < distance && distance < end).then(|| {
            (
                band.index,
                next.map(|next| next.index),
                (distance - start) / (end - start),
            )
        })
    })
}

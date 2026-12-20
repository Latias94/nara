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

/// Falls back by distance-band order. Ties retain the previous draw, then prefer detail.
pub fn nearest_resident(
    bands: &[Band],
    desired: usize,
    previous: Option<usize>,
    resident: impl Fn(usize) -> bool,
) -> Selection {
    let Some(pos) = bands.iter().position(|b| b.index == desired) else {
        return Selection::Authored;
    };
    bands
        .iter()
        .enumerate()
        .filter(|(_, b)| resident(b.index))
        .min_by_key(|(i, b)| (i.abs_diff(pos), Some(b.index) != previous))
        .map_or(Selection::Authored, |(_, b)| Selection::Level(b.index))
}

#[cfg(test)]
mod tests {
    use super::*;
    use Selection::Level;
    #[test]
    fn unbounded_bands_hold_across_jitter_and_missing_products() {
        let bands = [0, 1, 2].map(|index| Band {
            index,
            limit: [10., 20., f32::INFINITY][index],
        });
        assert_eq!(
            [0., 15., f32::MAX].map(|distance| select(&bands, distance, None, 1.)),
            [Level(0), Level(1), Level(2)]
        );
        assert_eq!(nearest_resident(&bands, 2, None, |i| i < 2), Level(1));
        assert_eq!(nearest_resident(&bands, 2, None, |i| i == 0), Level(0));
        assert_eq!(nearest_resident(&bands, 1, Some(2), |i| i != 1), Level(2));
        let mut last = Level(0);
        let mut switches = 0;
        for distance in [9.8, 10.4, 9.9, 11.2, 10.2, 9.6, 8.8] {
            let next = select(&bands, distance, Some(last), 1.);
            switches += usize::from(next != last);
            last = next;
        }
        assert_eq!(switches, 2);
    }
}

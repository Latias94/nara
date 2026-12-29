use super::*;
use hodox::identity::{BaseFaceRef, TileProductKey, TileVariantId};

// Closed triangle/box SAT on the authored product. A query over visible
// surfaces would miss masked parents and holes cut by a temporary obstacle.
fn overlaps(triangle: [DVec3; 3], lo: DVec3, hi: DVec3) -> bool {
    let [a, b, c] = triangle;
    let min = a.min(b).min(c);
    let max = a.max(b).max(c);
    if min.max(hi) != hi || max.min(lo) != lo {
        return false;
    }
    let center = (lo + hi) * 0.5;
    let half = (hi - lo) * 0.5;
    let separated = |axis: DVec3| {
        let [a, b, c] = triangle.map(|v| (v - center).dot(axis));
        let radius = half.dot(axis.abs());
        a.min(b).min(c) > radius || a.max(b).max(c) < -radius
    };
    !separated((b - a).cross(c - a))
        && ![b - a, c - b, a - c].into_iter().any(|edge| {
            [DVec3::X, DVec3::Y, DVec3::Z]
                .into_iter()
                .any(|axis| separated(edge.cross(axis)))
        })
}
impl<V: SurfacePoint> Runtime<V> {
    pub(crate) fn edit_areas(
        &mut self,
        edit: Option<([V; 2], crate::NavAreaId)>,
    ) -> Result<usize, NavQueryError> {
        let edit = edit
            .map(|([lo, hi], area)| {
                let (lo, hi) = (lo.xyz(), hi.xyz());
                if !lo.is_finite() || !hi.is_finite() || lo.min(hi) != lo {
                    return Err(NavQueryError::InvalidBounds);
                }
                Ok((
                    lo,
                    hi,
                    hodox::filter::NavAreaId::new(area.0)
                        .ok_or(NavQueryError::InvalidArea(area))?,
                ))
            })
            .transpose()?;
        let view = self.world.view();
        if view.tiles().is_empty() {
            return Err(NavQueryError::NoMesh);
        }
        let mut tx = self.tx();
        let mut count = 0;
        for (&key @ (island, coord), _) in view.tiles().iter() {
            let package = view.tile_package(key).ok_or(NavQueryError::NoMesh)?;
            let pose = view.island(island).ok_or(NavQueryError::NoMesh)?.pose;
            for (variant, tile) in std::iter::once((TileVariantId(0), &package.base))
                .chain(package.variants.iter().map(|(&id, tile)| (id, tile)))
            {
                if edit.is_some() && Some(variant) != view.tile_variant_on_island(island, coord) {
                    continue;
                }
                let product = TileProductKey {
                    island,
                    coord,
                    variant,
                };
                for (i, triangle) in tile.triangles().iter().enumerate() {
                    let base = BaseFaceRef {
                        product,
                        face: i as u32,
                    };
                    if let Some((lo, hi, area)) = edit {
                        if view.base_face_area(base) == Some(area)
                            || !overlaps(
                                triangle.map(|v| {
                                    pose.local_to_world(tile.vertices()[v as usize]).xyz()
                                }),
                                lo,
                                hi,
                            )
                        {
                            continue;
                        }
                        tx.set_face_area(base, area);
                    } else {
                        if view.base_face_area(base) == Some(tile.areas()[i]) {
                            continue;
                        }
                        tx.clear_face_area(base);
                    }
                    count += 1;
                }
            }
        }
        if count > 0 {
            self.commit(tx).map_err(NavQueryError::AreaEdit)?;
        }
        Ok(count)
    }
}

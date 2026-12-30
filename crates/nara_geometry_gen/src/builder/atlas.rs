use std::collections::HashMap;

use nara_core::Vec2;

use super::{Components, GeometryGenError, MeshBuilder3d, edges};

#[derive(Clone, Copy)]
struct Chart {
    min: Vec2,
    max: Vec2,
}

impl Chart {
    fn extent(self) -> [f64; 2] {
        (self.max.as_dvec2() - self.min.as_dvec2()).to_array()
    }
}

impl MeshBuilder3d {
    /// Shelf-packs the UV0 islands of each material into a square UV1 atlas, preserving UV0.
    /// Charts must already be unwrapped; this does not cut or unwrap a connected surface.
    /// `padding` is a texel gutter on each side of each chart at the specified resolution.
    pub fn pack_uv_atlas(
        &mut self,
        side: u32,
        padding: u32,
    ) -> Result<&mut Self, GeometryGenError> {
        self.validate_faces()?;
        if !(1..=16_384).contains(&side) || padding > (side - 1) / 2 {
            return Err(GeometryGenError::InvalidParameter(
                "invalid UV atlas size or padding",
            ));
        }
        let mut islands = Components::new(self.face_groups.len())?;
        let mut first_face = HashMap::new();
        for (index, face) in self.indices.as_chunks::<3>().0.iter().enumerate() {
            for (first, second) in edges(*face) {
                let edge = (self.face_groups[index], face[first], face[second]);
                first_face.try_reserve(1)?;
                islands.join(*first_face.entry(edge).or_insert(index), index);
            }
        }
        let mut slots = HashMap::new();
        let mut charts = Vec::new();
        let mut chart_ids = Vec::new();
        chart_ids.try_reserve_exact(self.face_groups.len())?;
        for (index, face) in self.indices.as_chunks::<3>().0.iter().enumerate() {
            slots.try_reserve(1)?;
            charts.try_reserve(1)?;
            let slot = *slots.entry(islands.root(index)).or_insert_with(|| {
                let slot = charts.len();
                charts.push(Chart {
                    min: Vec2::splat(f32::INFINITY),
                    max: Vec2::splat(f32::NEG_INFINITY),
                });
                slot
            });
            chart_ids.push(slot);
            for &vertex in face {
                let uv = self.vertices[vertex as usize].uv;
                charts[slot].min = charts[slot].min.min(uv);
                charts[slot].max = charts[slot].max.max(uv);
            }
        }
        let placed = pack(&charts, side, padding)?.ok_or(GeometryGenError::InvalidParameter(
            "UV atlas is too small for the chart gutters",
        ))?;
        let mut uv1 = Vec::new();
        uv1.try_reserve_exact(self.indices.len().min(super::MAX_VERTICES))?;
        let keys = self.split_by_component(chart_ids.into_iter().flat_map(|id| [id; 3]))?;

        for (vertex, chart_id) in self.vertices.iter().zip(keys) {
            let chart = charts[chart_id];
            let (origin, extent) = placed[chart_id];
            let uv = (vertex.uv.as_dvec2() - chart.min.as_dvec2()).to_array();
            let source_extent = chart.extent();
            uv1.push(Some(Vec2::from_array(std::array::from_fn(|axis| {
                let fraction = if source_extent[axis] > 0.0 {
                    uv[axis] / source_extent[axis]
                } else {
                    0.5
                };
                ((f64::from(origin[axis] + padding) + fraction * f64::from(extent[axis]))
                    / f64::from(side)) as f32
            }))));
        }
        self.uv1 = Some(uv1);
        Ok(self)
    }
}

type Placement = ([u32; 2], [u32; 2]);

fn pack(
    charts: &[Chart],
    side: u32,
    padding: u32,
) -> Result<Option<Vec<Placement>>, GeometryGenError> {
    let mut extents = Vec::new();
    extents.try_reserve_exact(charts.len())?;
    extents.extend(charts.iter().map(|chart| chart.extent()));
    let largest = extents.iter().flatten().copied().fold(0.0f64, f64::max);
    let mut order = Vec::new();
    order.try_reserve_exact(charts.len())?;
    order.extend(0..charts.len());
    order.sort_unstable_by(|&left, &right| {
        extents[right][1]
            .total_cmp(&extents[left][1])
            .then(extents[right][0].total_cmp(&extents[left][0]))
            .then(left.cmp(&right))
    });
    let gutter = padding * 2;
    let attempt = |scale: f64, placements: &mut [Placement]| {
        let (mut column, mut row, mut height) = (0, 0, 0);
        for &slot in &order {
            let extent = extents[slot].map(|dimension| ((dimension * scale).ceil() as u32).max(1));
            let [width, rows] = extent.map(|dimension| dimension + gutter);
            if width > side || rows > side {
                return false;
            }
            if column + width > side {
                column = 0;
                row += height;
                height = 0;
            }
            if row + rows > side {
                return false;
            }
            placements[slot] = ([column, row], extent);
            column += width;
            height = height.max(rows);
        }
        true
    };
    let mut best = Vec::new();
    best.try_reserve_exact(charts.len())?;
    best.resize(charts.len(), ([0; 2], [0; 2]));
    if !attempt(0.0, &mut best) {
        return Ok(None);
    }
    if largest > 0.0 {
        let mut placements = super::try_copy(&best)?;
        let (mut low, mut high) = (0.0, f64::from(side - gutter) / largest);
        for _ in 0..24 {
            let scale = f64::midpoint(low, high);
            if attempt(scale, &mut placements) {
                low = scale;
                std::mem::swap(&mut best, &mut placements);
            } else {
                high = scale;
            }
        }
    }
    Ok(Some(best))
}
